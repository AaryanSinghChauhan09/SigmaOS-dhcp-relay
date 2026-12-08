#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-dhcp-relay: DHCP relay management via dnsmasq.
//!
//! Generates dnsmasq `dhcp-relay=<local-addr>,<server>` configuration from a
//! persistent store (modeled on Debian's dnsmasq relay setup and dnsmasq's
//! own `--dhcp-relay` option, dnsmasq >= 2.86), validates relay specs
//! (interface names, IPv4 addresses), writes the conf atomically, and
//! manages the dnsmasq process lifecycle (spawn/status/stop via pidfile).

use std::fmt;
use std::fs;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A single DHCP relay instance: listen on `interfaces` (or all when
/// empty), forwarding to `servers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaySpec {
    pub name: String,
    /// Interface names to bind; empty = dnsmasq's `except-interface`
    /// semantics are not used — we emit explicit `interface=` lines when
    /// non-empty, otherwise relay on all interfaces dnsmasq sees.
    pub interfaces: Vec<String>,
    /// Upstream DHCP servers (IPv4 addresses).
    pub servers: Vec<Ipv4Addr>,
}

#[derive(Debug)]
pub enum RelayError {
    InvalidName(String),
    InvalidInterface(String),
    NoServers,
    InvalidServer(String),
    Duplicate(String),
    Io(io::Error),
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(n) => write!(f, "invalid relay name {n:?}"),
            Self::InvalidInterface(i) => write!(f, "invalid interface name {i:?}"),
            Self::NoServers => write!(f, "relay requires at least one upstream server"),
            Self::InvalidServer(s) => write!(f, "invalid server address {s:?}"),
            Self::Duplicate(n) => write!(f, "relay {n:?} already exists"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RelayError {}

impl From<io::Error> for RelayError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// dnsmasq binary path; overridable for tests.
pub fn dnsmasq_bin() -> PathBuf {
    std::env::var("SIGMAOS_DNSMASQ")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/usr/sbin/dnsmasq"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn valid_iface(iface: &str) -> bool {
    !iface.is_empty()
        && iface.len() <= 15
        && iface
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

impl RelaySpec {
    /// Validate a spec; returns the first problem found.
    pub fn validate(&self) -> Result<(), RelayError> {
        if !valid_name(&self.name) {
            return Err(RelayError::InvalidName(self.name.clone()));
        }
        for i in &self.interfaces {
            if !valid_iface(i) {
                return Err(RelayError::InvalidInterface(i.clone()));
            }
        }
        if self.servers.is_empty() {
            return Err(RelayError::NoServers);
        }
        for s in &self.servers {
            if s.is_unspecified() || s.is_multicast() || s.is_broadcast() {
                return Err(RelayError::InvalidServer(s.to_string()));
            }
        }
        Ok(())
    }

    /// Render one dnsmasq `dhcp-relay=` directive.
    ///
    /// dnsmasq semantics: `dhcp-relay=<local-addr>,<server>[,<iface>]`.
    /// `<local-addr>` may be an interface name or IP; when interfaces are
    /// given we emit one line per (iface, server) pair so each interface
    /// gets explicit local addressing. With no interfaces we use `0.0.0.0`
    /// so dnsmasq relays on all bound interfaces.
    pub fn render(&self) -> Vec<String> {
        let mut out = Vec::new();
        let ifaces: Vec<&str> = if self.interfaces.is_empty() {
            vec!["0.0.0.0"]
        } else {
            self.interfaces.iter().map(String::as_str).collect()
        };
        for iface in ifaces {
            for server in &self.servers {
                out.push(format!("dhcp-relay={iface},{server}"));
            }
        }
        out
    }
}

/// Parse a dnsmasq conf file's `dhcp-relay=` lines into specs grouped by
/// relay name derived from a `# relay: <name>` marker comment we emit.
pub fn parse_conf(text: &str) -> Vec<RelaySpec> {
    let mut specs: Vec<RelaySpec> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current: Option<RelaySpec> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            if let Some(rest) = line.strip_prefix("# relay: ") {
                current_name = Some(rest.trim().to_string());
                if let Some(spec) = current.take() {
                    specs.push(spec);
                }
                current = None;
            }
            continue;
        }
        let Some(rest) = line.strip_prefix("dhcp-relay=") else {
            continue;
        };
        let mut parts = rest.split(',');
        let local = parts.next().unwrap_or("");
        let Some(server) = parts.next() else {
            continue;
        };
        let Ok(addr) = server.parse::<Ipv4Addr>() else {
            continue;
        };
        // Group by (name-or-local): each marker starts a new spec block.
        match (&current_name, &mut current) {
            (Some(name), Some(spec)) if spec.name == *name => {
                if local != "0.0.0.0" && !spec.interfaces.iter().any(|i| i == local) {
                    spec.interfaces.push(local.to_string());
                }
                if !spec.servers.contains(&addr) {
                    spec.servers.push(addr);
                }
            }
            (Some(name), _) => {
                if let Some(spec) = current.take() {
                    specs.push(spec);
                }
                let mut spec = RelaySpec {
                    name: name.clone(),
                    interfaces: Vec::new(),
                    servers: Vec::new(),
                };
                if local != "0.0.0.0" {
                    spec.interfaces.push(local.to_string());
                }
                spec.servers.push(addr);
                current = Some(spec);
            }
            (None, _) => {
                // No marker: synthesize a name from the local address.
                let name = format!("relay-{local}");
                match &mut current {
                    Some(spec) if spec.name == name => {
                        if !spec.servers.contains(&addr) {
                            spec.servers.push(addr);
                        }
                    }
                    _ => {
                        if let Some(spec) = current.take() {
                            specs.push(spec);
                        }
                        let spec = RelaySpec {
                            name,
                            interfaces: if local == "0.0.0.0" {
                                Vec::new()
                            } else {
                                vec![local.to_string()]
                            },
                            servers: vec![addr],
                        };
                        current = Some(spec);
                    }
                }
            }
        }
    }
    if let Some(spec) = current.take() {
        specs.push(spec);
    }
    specs
}

/// Render the full dnsmasq conf file content for a set of relays.
pub fn render_conf(relays: &[RelaySpec]) -> String {
    let mut out = String::new();
    out.push_str("# SigmaOS DHCP relay configuration (dnsmasq)\n");
    out.push_str("# Managed by sigmaos-dhcp-relay; do not edit by hand.\n");
    for relay in relays {
        out.push_str(&format!("# relay: {}\n", relay.name));
        for iface in &relay.interfaces {
            out.push_str(&format!("interface={iface}\n"));
        }
        for line in relay.render() {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

/// Persistent store: one dnsmasq conf file holding all relays.
pub struct RelayStore {
    conf_path: PathBuf,
}

impl RelayStore {
    pub fn new(conf_path: impl Into<PathBuf>) -> Self {
        Self {
            conf_path: conf_path.into(),
        }
    }

    /// Default system path (env-overridable).
    pub fn system() -> Self {
        let path = std::env::var("SIGMAOS_DHCP_RELAY_CONF")
            .unwrap_or_else(|_| "/etc/dnsmasq-relay.conf".into());
        Self::new(path)
    }

    pub fn conf_path(&self) -> &Path {
        &self.conf_path
    }

    fn read_conf(&self) -> io::Result<String> {
        match fs::read_to_string(&self.conf_path) {
            Ok(s) => Ok(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(e),
        }
    }

    pub fn list(&self) -> io::Result<Vec<RelaySpec>> {
        Ok(parse_conf(&self.read_conf()?))
    }

    /// Add or replace a relay spec, then persist atomically.
    pub fn upsert(&self, spec: &RelaySpec) -> Result<(), RelayError> {
        spec.validate()?;
        let mut relays = self.list()?;
        if let Some(existing) = relays.iter_mut().find(|r| r.name == spec.name) {
            *existing = spec.clone();
        } else {
            relays.push(spec.clone());
        }
        self.write_conf(&relays)
    }

    pub fn remove(&self, name: &str) -> Result<bool, RelayError> {
        let mut relays = self.list()?;
        let before = relays.len();
        relays.retain(|r| r.name != name);
        if relays.len() == before {
            return Ok(false);
        }
        self.write_conf(&relays)?;
        Ok(true)
    }

    fn write_conf(&self, relays: &[RelaySpec]) -> Result<(), RelayError> {
        if let Some(parent) = self.conf_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.conf_path.with_extension("conf.tmp");
        fs::write(&tmp, render_conf(relays))?;
        fs::rename(&tmp, &self.conf_path)?;
        Ok(())
    }
}

/// dnsmasq `--test` config validation.
pub fn test_config(conf_path: &Path) -> Result<(), String> {
    let out = Command::new(dnsmasq_bin())
        .arg("--test")
        .arg(format!("--conf-file={}", conf_path.display()))
        .output()
        .map_err(|e| format!("cannot run dnsmasq: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// dnsmasq pidfile location for the relay instance.
pub fn pidfile_path() -> PathBuf {
    std::env::var("SIGMAOS_DHCP_RELAY_PIDFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/run/dnsmasq-relay.pid"))
}

/// Start dnsmasq in daemon mode with our conf. Returns pid when the
/// pidfile appears.
pub fn start(conf_path: &Path) -> Result<u32, String> {
    let pidfile = pidfile_path();
    if let Some(pid) = read_pid(&pidfile) {
        if pid_alive(pid) {
            return Err(format!("dnsmasq already running (pid {pid})"));
        }
        let _ = fs::remove_file(&pidfile);
    }
    let mut cmd = Command::new(dnsmasq_bin());
    cmd.arg(format!("--conf-file={}", conf_path.display()));
    cmd.arg(format!("--pid-file={}", pidfile.display()));
    cmd.arg("--dhcp-authoritative");
    // Keep lease/db state out of the way of the host dnsmasq if any.
    cmd.arg("--port=0"); // relay only: no DNS service
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("cannot spawn dnsmasq: {e}"))?;
    let spawned = child.id();
    // dnsmasq daemonizes by default; wait briefly for the pidfile.
    for _ in 0..50 {
        if let Some(pid) = read_pid(&pidfile) {
            return Ok(pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = spawned;
    Err("dnsmasq did not write pidfile (check config with `test`)".into())
}

/// Stop the relay via its pidfile.
pub fn stop() -> Result<(), String> {
    let pidfile = pidfile_path();
    let pid = read_pid(&pidfile).ok_or("not running (no pidfile)")?;
    if !pid_alive(pid) {
        let _ = fs::remove_file(&pidfile);
        return Err(format!("stale pidfile (pid {pid} not running)"));
    }
    // SIGTERM = dnsmasq clean shutdown.
    libc_kill(pid, 15);
    for _ in 0..30 {
        if !pid_alive(pid) {
            let _ = fs::remove_file(&pidfile);
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err(format!("pid {pid} did not exit"))
}

/// Is the relay currently running?
pub fn status() -> Option<u32> {
    let pid = read_pid(&pidfile_path())?;
    pid_alive(pid).then_some(pid)
}

fn read_pid(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn pid_alive(pid: u32) -> bool {
    // /proc/<pid> exists => alive (Linux). Fall back to kill(pid,0) via
    // libc-free check: try reading /proc.
    Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(unix)]
fn libc_kill(pid: u32, sig: i32) {
    // Minimal signal via /bin/kill to avoid libc dep.
    let _ = Command::new("/bin/kill")
        .args([sig.to_string(), pid.to_string()])
        .status();
}

#[cfg(not(unix))]
fn libc_kill(_pid: u32, _sig: i32) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str) -> RelaySpec {
        RelaySpec {
            name: name.into(),
            interfaces: vec!["eth1".into()],
            servers: vec!["192.168.1.1".parse().unwrap()],
        }
    }

    #[test]
    fn render_single_relay() {
        let lines = spec("lan-relay").render();
        assert_eq!(lines, vec!["dhcp-relay=eth1,192.168.1.1"]);
    }

    #[test]
    fn render_multi_iface_server() {
        let mut s = spec("multi");
        s.interfaces.push("eth2".into());
        s.servers.push("10.0.0.1".parse().unwrap());
        let lines = s.render();
        assert_eq!(lines.len(), 4); // 2 ifaces x 2 servers
        assert!(lines.contains(&"dhcp-relay=eth2,10.0.0.1".to_string()));
    }

    #[test]
    fn render_no_iface_uses_wildcard() {
        let mut s = spec("all");
        s.interfaces.clear();
        assert_eq!(s.render(), vec!["dhcp-relay=0.0.0.0,192.168.1.1"]);
    }

    #[test]
    fn validate_rejects_bad_inputs() {
        assert!(spec("ok").validate().is_ok());
        let mut bad = spec("bad name!");
        assert!(matches!(bad.validate(), Err(RelayError::InvalidName(_))));
        bad = spec("ok");
        bad.interfaces = vec!["eth/1".into()];
        assert!(matches!(
            bad.validate(),
            Err(RelayError::InvalidInterface(_))
        ));
        bad = spec("ok");
        bad.servers.clear();
        assert!(matches!(bad.validate(), Err(RelayError::NoServers)));
        bad = spec("ok");
        bad.servers = vec!["0.0.0.0".parse().unwrap()];
        assert!(matches!(bad.validate(), Err(RelayError::InvalidServer(_))));
    }

    #[test]
    fn conf_roundtrip() {
        let relays = vec![spec("a"), {
            let mut s = spec("b");
            s.interfaces = vec![];
            s.servers = vec!["10.1.1.1".parse().unwrap()];
            s
        }];
        let conf = render_conf(&relays);
        let parsed = parse_conf(&conf);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "a");
        assert_eq!(parsed[0].interfaces, vec!["eth1"]);
        assert_eq!(
            parsed[0].servers,
            vec!["192.168.1.1".parse::<Ipv4Addr>().unwrap()]
        );
        assert_eq!(parsed[1].name, "b");
        assert!(parsed[1].interfaces.is_empty());
    }

    #[test]
    fn parse_unmarked_lines_synthesize_names() {
        let conf = "dhcp-relay=eth0,192.168.0.1\ndhcp-relay=eth1,192.168.0.2\n";
        let parsed = parse_conf(conf);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "relay-eth0");
        assert_eq!(parsed[1].name, "relay-eth1");
    }

    #[test]
    fn store_upsert_remove() {
        let dir = std::env::temp_dir().join(format!("sdhr-{}", std::process::id()));
        let conf = dir.join("relay.conf");
        let store = RelayStore::new(&conf);
        store.upsert(&spec("one")).unwrap();
        store.upsert(&spec("two")).unwrap();
        assert_eq!(store.list().unwrap().len(), 2);
        // Replace.
        let mut s = spec("one");
        s.servers = vec!["10.9.9.9".parse().unwrap()];
        store.upsert(&s).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0].servers,
            vec!["10.9.9.9".parse::<Ipv4Addr>().unwrap()]
        );
        // Remove.
        assert!(store.remove("two").unwrap());
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(!store.remove("missing").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_rejects_invalid() {
        let dir = std::env::temp_dir().join(format!("sdhr-bad-{}", std::process::id()));
        let store = RelayStore::new(dir.join("c.conf"));
        let mut bad = spec("x");
        bad.servers.clear();
        assert!(matches!(store.upsert(&bad), Err(RelayError::NoServers)));
        let _ = fs::remove_dir_all(&dir);
    }
}
