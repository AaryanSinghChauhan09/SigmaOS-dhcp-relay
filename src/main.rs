#![forbid(unsafe_code)]
//! SigmaOS-dhcp-relay CLI.
//!
//!   sdh-relay list                     Show configured relays
//!   sdh-relay add NAME IFACE... -s SRV [SRV...]   Add/replace a relay
//!   sdh-relay remove NAME              Delete a relay
//!   sdh-relay test                     Validate conf with dnsmasq --test
//!   sdh-relay start                    Start dnsmasq relay daemon
//!   sdh-relay stop                     Stop the relay
//!   sdh-relay status                   Show running pid
//!   sdh-relay conf                     Print the generated conf
//!
//! Env: SIGMAOS_DHCP_RELAY_CONF, SIGMAOS_DHCP_RELAY_PIDFILE, SIGMAOS_DNSMASQ.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::ExitCode;

use dhcp_relay::{pidfile_path, start, status, stop, test_config, RelaySpec, RelayStore};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-dhcp-relay: {msg}");
    ExitCode::FAILURE
}

const USAGE: &str = "usage: sigmaos-dhcp-relay <command>\n\
         \n\
         commands:\n\
         \x20 list\n\
         \x20 add NAME IFACE... -s SRV [SRV...]\n\
         \x20 remove NAME\n\
         \x20 test\n\
         \x20 start\n\
         \x20 stop\n\
         \x20 status\n\
         \x20 conf";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn store() -> RelayStore {
    RelayStore::system()
}

fn print_relay(r: &RelaySpec) {
    let ifaces = if r.interfaces.is_empty() {
        "*".to_string()
    } else {
        r.interfaces.join(",")
    };
    let servers: Vec<String> = r.servers.iter().map(|s| s.to_string()).collect();
    println!("{}\t{}\t{}", r.name, ifaces, servers.join(","));
}

fn parse_servers(args: &[String]) -> Result<Vec<Ipv4Addr>, String> {
    args.iter()
        .map(|s| {
            s.parse::<Ipv4Addr>()
                .map_err(|_| format!("invalid server address {s:?}"))
        })
        .collect()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        help();
    }
    let store = store();
    match args[0].as_str() {
        "list" => match store.list() {
            Ok(relays) => {
                if relays.is_empty() {
                    println!("(no relays configured)");
                }
                for r in &relays {
                    print_relay(r);
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "conf" => match std::fs::read_to_string(store.conf_path()) {
            Ok(c) => {
                print!("{c}");
                ExitCode::SUCCESS
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                println!("# (no relays configured)");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "add" => {
            // add NAME IFACE... -s SRV [SRV...]
            if args.len() < 4 {
                return fail("usage: add NAME IFACE... -s SRV [SRV...]");
            }
            let name = args[1].clone();
            let s_pos = args.iter().position(|a| a == "-s" || a == "--server");
            let Some(sp) = s_pos else {
                return fail("missing -s/--server");
            };
            if sp <= 2 || sp + 1 >= args.len() {
                return fail("need at least one interface and one server");
            }
            let interfaces: Vec<String> = args[2..sp].to_vec();
            let servers = match parse_servers(&args[sp + 1..]) {
                Ok(v) => v,
                Err(e) => return fail(e),
            };
            let spec = RelaySpec {
                name,
                interfaces,
                servers,
            };
            match spec.validate() {
                Ok(()) => {}
                Err(e) => return fail(e),
            }
            match store.upsert(&spec) {
                Ok(()) => {
                    println!("relay {} configured", spec.name);
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "remove" => {
            let Some(name) = args.get(1) else {
                return fail("usage: remove NAME");
            };
            match store.remove(name) {
                Ok(true) => {
                    println!("relay {name} removed");
                    ExitCode::SUCCESS
                }
                Ok(false) => fail(format!("relay {name:?} not found")),
                Err(e) => fail(e),
            }
        }
        "test" => match test_config(Path::new(store.conf_path())) {
            Ok(()) => {
                println!("configuration OK");
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("dnsmasq --test failed: {e}")),
        },
        "start" => match start(Path::new(store.conf_path())) {
            Ok(pid) => {
                println!("dnsmasq relay started (pid {pid})");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "stop" => match stop() {
            Ok(()) => {
                println!("dnsmasq relay stopped");
                ExitCode::SUCCESS
            }
            Err(e) => fail(e),
        },
        "status" => match status() {
            Some(pid) => {
                println!("running (pid {pid}), pidfile {}", pidfile_path().display());
                ExitCode::SUCCESS
            }
            None => {
                println!("not running");
                ExitCode::FAILURE
            }
        },
        _ => usage(),
    }
}
