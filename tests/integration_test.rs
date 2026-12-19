// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use dhcp_relay::{parse_conf, render_conf};

#[test]
fn relay_conf_parse_and_render_roundtrip() {
    // Arrange
    let text = "dhcp-relay=192.0.2.1,192.0.2.2,eth0\n";

    // Act
    let specs = parse_conf(text);
    let rendered = render_conf(&specs);

    // Assert
    assert_eq!(specs.len(), 1);
    assert!(rendered.contains("192.0.2.1"));
}
