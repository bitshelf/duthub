//! Cross-platform live host IPv4 network interface enumeration.
//!
//! Windows delegates to `win32::net::enumerate_ipv4_interfaces` (`GetAdaptersAddresses`).
//! Non-Windows implementations remain strictly safe Rust.

use duthub_core::net::{HostNetworkInterface, NetworkInterfaceProvider};
#[cfg(any(unix, test))]
use duthub_core::net::{
    classify_ipv4_interface, is_proxy_fake_tun_adapter, is_usable_host_ipv4,
    normalize_and_sort_interfaces,
};
#[cfg(any(unix, test))]
use std::net::Ipv4Addr;

/// OS-native live host network interface provider.
#[derive(Debug, Default)]
pub struct NativeNetworkInterfaceProvider;

impl NetworkInterfaceProvider for NativeNetworkInterfaceProvider {
    fn list_interfaces(&self) -> Vec<HostNetworkInterface> {
        #[cfg(windows)]
        {
            crate::win32::net::enumerate_ipv4_interfaces()
        }
        #[cfg(target_os = "linux")]
        {
            enumerate_linux_interfaces()
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            enumerate_unix_ifconfig_interfaces()
        }
        #[cfg(not(any(windows, unix)))]
        {
            Vec::new()
        }
    }
}

#[cfg(target_os = "linux")]
fn enumerate_linux_interfaces() -> Vec<HostNetworkInterface> {
    if let Ok(output) = std::process::Command::new("ip")
        .args(["-j", "-4", "addr", "show", "up"])
        .output()
        && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
    {
        let parsed = parse_ip_addr_json(text);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Ok(trie) = std::fs::read_to_string("/proc/net/fib_trie") {
        let mut found = Vec::new();
        for ip in parse_proc_fib_trie(&trie) {
            if is_usable_host_ipv4(ip) {
                let (kind, provider) = classify_ipv4_interface("", "", ip, false);
                found.push(HostNetworkInterface {
                    ip: ip.to_string(),
                    name: String::new(),
                    description: String::new(),
                    kind,
                    provider: provider.map(str::to_owned),
                });
            }
        }
        return normalize_and_sort_interfaces(found);
    }
    Vec::new()
}

#[cfg(all(unix, not(target_os = "linux")))]
fn enumerate_unix_ifconfig_interfaces() -> Vec<HostNetworkInterface> {
    if let Ok(output) = std::process::Command::new("ifconfig").output()
        && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
    {
        return parse_ifconfig_ipv4(text);
    }
    Vec::new()
}

/// Parse `ip -j -4 addr show up` JSON output into classified host interfaces.
#[cfg(target_os = "linux")]
pub(crate) fn parse_ip_addr_json(raw: &str) -> Vec<HostNetworkInterface> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for iface in items {
        let name = iface
            .get("ifname")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let flags = iface
            .get("flags")
            .and_then(serde_json::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let is_up = flags.iter().any(|f| f.as_str().is_some_and(|s| s == "UP"));
        let is_loopback = flags
            .iter()
            .any(|f| f.as_str().is_some_and(|s| s == "LOOPBACK"));
        if !is_up || is_loopback || is_proxy_fake_tun_adapter(name, "") {
            continue;
        }
        let is_tunnel = iface
            .get("link_type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| t == "none" || t == "tunnel")
            || flags
                .iter()
                .any(|f| f.as_str().is_some_and(|s| s == "POINTOPOINT"));
        let Some(addr_info) = iface.get("addr_info").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for addr in addr_info {
            if addr.get("family").and_then(serde_json::Value::as_str) != Some("inet") {
                continue;
            }
            let Some(local) = addr.get("local").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Ok(ip) = local.parse::<Ipv4Addr>() else {
                continue;
            };
            if !is_usable_host_ipv4(ip) {
                continue;
            }
            let (kind, provider) = classify_ipv4_interface(name, "", ip, is_tunnel);
            found.push(HostNetworkInterface {
                ip: ip.to_string(),
                name: name.to_owned(),
                description: String::new(),
                kind,
                provider: provider.map(str::to_owned),
            });
        }
    }
    normalize_and_sort_interfaces(found)
}

/// Parse `/proc/net/fib_trie` local host IPv4 entries as a Linux fallback.
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub(crate) fn parse_proc_fib_trie(raw: &str) -> Vec<Ipv4Addr> {
    let mut ips = Vec::new();
    let mut prev_ip: Option<Ipv4Addr> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("|--") {
            prev_ip = rest.trim().parse::<Ipv4Addr>().ok();
        } else if trimmed.starts_with("/32 host LOCAL")
            && let Some(ip) = prev_ip.take()
            && is_usable_host_ipv4(ip)
            && !ips.contains(&ip)
        {
            ips.push(ip);
        }
    }
    ips
}

/// Parse BSD/macOS `ifconfig` output for UP non-loopback IPv4 addresses.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
#[must_use]
pub(crate) fn parse_ifconfig_ipv4(raw: &str) -> Vec<HostNetworkInterface> {
    let mut found = Vec::new();
    let mut cur_name = String::new();
    let mut cur_up = false;
    let mut cur_loopback = false;
    let mut cur_tunnel = false;

    for line in raw.lines() {
        if !line.starts_with(|c: char| c.is_ascii_whitespace())
            && let Some((name, rest)) = line.split_once(':')
        {
            name.trim().clone_into(&mut cur_name);
            cur_up = rest.contains("<UP") || rest.contains(",UP,") || rest.contains(",UP>");
            cur_loopback = rest.contains("LOOPBACK");
            cur_tunnel = rest.contains("POINTOPOINT");
            continue;
        }
        if !cur_up || cur_loopback || is_proxy_fake_tun_adapter(&cur_name, "") {
            continue;
        }
        let trimmed = line.trim();
        if let Some(after_inet) = trimmed.strip_prefix("inet ")
            && let Some(ip_str) = after_inet.split_whitespace().next()
            && let Ok(ip) = ip_str.parse::<Ipv4Addr>()
            && is_usable_host_ipv4(ip)
        {
            let (kind, provider) = classify_ipv4_interface(&cur_name, "", ip, cur_tunnel);
            found.push(HostNetworkInterface {
                ip: ip.to_string(),
                name: cur_name.clone(),
                description: String::new(),
                kind,
                provider: provider.map(str::to_owned),
            });
        }
    }
    normalize_and_sort_interfaces(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use duthub_core::net::NetworkKind;

    #[test]
    fn parses_proc_fib_trie_local_host_entries() {
        let sample = "\
Main:
  +-- 127.0.0.0/8
     |-- 127.0.0.1
        /32 host LOCAL
  +-- 192.168.1.0/24
     |-- 192.168.1.105
        /32 host LOCAL
  +-- 100.92.14.0/24
     |-- 100.92.14.8
        /32 host LOCAL
";
        assert_eq!(
            parse_proc_fib_trie(sample),
            vec![
                Ipv4Addr::new(192, 168, 1, 105),
                Ipv4Addr::new(100, 92, 14, 8),
            ]
        );
    }

    #[test]
    fn parses_ifconfig_lan_and_overlay_interfaces() {
        let sample = "\
lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST> mtu 16384
\tinet 127.0.0.1 netmask 0xff000000
en0: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500
\tinet 192.168.1.105 netmask 0xffffff00 broadcast 192.168.1.255
utun4: flags=8051<UP,POINTOPOINT,RUNNING,MULTICAST> mtu 1280
\tinet 100.92.14.8 --> 100.92.14.8 netmask 0xffffffff
";
        let items = parse_ifconfig_ipv4(sample);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].ip, "192.168.1.105");
        assert_eq!(items[0].kind, NetworkKind::Lan);
        assert_eq!(items[1].ip, "100.92.14.8");
        assert_eq!(items[1].kind, NetworkKind::Overlay);
    }

    #[test]
    fn native_provider_returns_deduplicated_usable_ipv4s() {
        let provider = NativeNetworkInterfaceProvider;
        let items = provider.list_interfaces();
        let mut seen = std::collections::HashSet::new();
        for item in &items {
            let ip: Ipv4Addr = item.ip.parse().expect("valid IPv4");
            assert!(is_usable_host_ipv4(ip), "must filter unusable IP {ip}");
            assert!(seen.insert(ip), "duplicate IP {ip}");
        }
    }
}
