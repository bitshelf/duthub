//! MCP endpoint display rules shared by Connection Management panels.

use duthub_desktop::pages::mcp_endpoint_display;

#[test]
fn lan_address_used_by_default_when_detected() {
    let (label, url) = mcp_endpoint_display(8798, Some("192.168.1.175"), false, true);
    assert_eq!(label, "mcpLanAddress");
    assert_eq!(url, "http://192.168.1.175:8798/mcp");
}

#[test]
fn loopback_only_switch_forces_127() {
    let (label, url) = mcp_endpoint_display(8798, Some("192.168.1.175"), true, true);
    assert_eq!(label, "mcpLocalAddress");
    assert_eq!(url, "http://127.0.0.1:8798/mcp");
}

#[test]
fn master_switch_off_forces_127() {
    let (label, url) = mcp_endpoint_display(8798, Some("192.168.1.175"), false, false);
    assert_eq!(label, "mcpLocalAddress");
    assert_eq!(url, "http://127.0.0.1:8798/mcp");
}

#[test]
fn missing_lan_ip_falls_back_to_loopback() {
    let (label, url) = mcp_endpoint_display(8798, None, false, true);
    assert_eq!(label, "mcpLocalAddress");
    assert_eq!(url, "http://127.0.0.1:8798/mcp");
}
