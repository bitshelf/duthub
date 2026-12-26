//! Host network interface classification and sorting shared across crates.
//!
//! Pure, OS-free types used by `duthub-platform` (enumeration), `duthub-mcp`
//! (dynamic `Host` header validation), `duthub-proto` (`mcp.status`), and the
//! desktop popup endpoint picker.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// Category used to group selectable MCP HTTP endpoints in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkKind {
    /// Private RFC 1918 physical or standard local-area network interface.
    Lan,
    /// Overlay, mesh, or VPN interface (Tailscale, `ZeroTier`, `WireGuard`, `EasyTier`, etc.).
    Overlay,
    /// Hypervisor/container virtual switch or other usable host IPv4 address.
    Other,
}

impl NetworkKind {
    const fn sort_rank(self) -> u8 {
        match self {
            Self::Lan => 0,
            Self::Overlay => 1,
            Self::Other => 2,
        }
    }
}

/// One active, usable IPv4 address reported on a host interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostNetworkInterface {
    /// Dotted-decimal IPv4 address.
    pub ip: String,
    /// OS adapter / interface friendly name (e.g. `WLAN`, `Tailscale`, `eth0`).
    pub name: String,
    /// Optional driver or adapter description from the OS.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Classified network category.
    pub kind: NetworkKind,
    /// Recognized overlay/VPN provider label when detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// Source of live host IPv4 network interfaces for MCP display and Host checks.
pub trait NetworkInterfaceProvider: Send + Sync + std::fmt::Debug {
    /// Return normalized, deduplicated, sorted IPv4 host interfaces currently up.
    fn list_interfaces(&self) -> Vec<HostNetworkInterface>;
}

/// Returns `true` for RFC 2544 benchmarking addresses (`198.18.0.0/15`), widely
/// used by local fake-IP TUN proxies (e.g. Clash/Mihomo) and unreachable from peers.
#[must_use]
pub fn is_virtual_proxy_tun_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 198 && (b & 0xfe) == 18
}

/// Returns `true` for usable non-loopback, non-link-local, non-proxy-fake `IPv4s`.
#[must_use]
pub fn is_usable_host_ipv4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !is_virtual_proxy_tun_ipv4(ip)
}

/// Returns `true` for RFC 6598 CGNAT addresses (`100.64.0.0/10`), commonly
/// assigned by mesh overlays such as Tailscale, `NetBird`, and Headscale.
#[must_use]
pub fn is_cgnat_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (b & 0xc0) == 64
}

/// Detect local proxy fake-IP TUN adapters without filtering legitimate VPN
/// Wintun adapters used by `WireGuard`, Tailscale, or `EasyTier`.
#[must_use]
pub fn is_proxy_fake_tun_adapter(name: &str, description: &str) -> bool {
    const TOKENS: &[&str] = &[
        "clash",
        "mihomo",
        "flclash",
        "sing-box",
        "singbox",
        "metacubex",
    ];
    let name_l = name.to_ascii_lowercase();
    let desc_l = description.to_ascii_lowercase();
    TOKENS
        .iter()
        .any(|tok| name_l.contains(tok) || desc_l.contains(tok))
}

fn match_iface_prefix(name_l: &str, prefix: &str) -> bool {
    if name_l == prefix {
        return true;
    }
    name_l.strip_prefix(prefix).is_some_and(|rest| {
        rest.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    })
}

fn is_zerotier_iface(name_l: &str) -> bool {
    name_l.starts_with("zt")
        && name_l.len() >= 4
        && name_l
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

enum OverlayMatch {
    None,
    UnknownProvider,
    Named(&'static str),
}

fn detect_overlay_provider(name: &str, name_l: &str, desc_l: &str) -> OverlayMatch {
    let has = |needle: &str| name_l.contains(needle) || desc_l.contains(needle);
    if has("tailscale") || match_iface_prefix(name_l, "ts") {
        return OverlayMatch::Named("Tailscale");
    }
    if has("zerotier") || is_zerotier_iface(name_l) {
        return OverlayMatch::Named("ZeroTier");
    }
    if has("wireguard") || match_iface_prefix(name_l, "wg") {
        return OverlayMatch::Named("WireGuard");
    }
    if has("easytier") || match_iface_prefix(name_l, "et") {
        return OverlayMatch::Named("EasyTier");
    }
    if has("netbird") || match_iface_prefix(name_l, "wt") {
        return OverlayMatch::Named("NetBird");
    }
    if has("nebula") {
        return OverlayMatch::Named("Nebula");
    }
    if has("openvpn") || has("tap-windows") {
        return OverlayMatch::Named("OpenVPN");
    }
    if has("pgyvpn") || has("pgy") || has("oray") || name.contains("蒲公英") {
        return OverlayMatch::Named("Oray PgyVPN");
    }
    if has("radmin") {
        return OverlayMatch::Named("Radmin VPN");
    }
    if has("hamachi") {
        return OverlayMatch::Named("Hamachi");
    }
    if has("softether") {
        return OverlayMatch::Named("SoftEther");
    }
    if has("headscale") {
        return OverlayMatch::Named("Headscale");
    }
    if has("n2n") || has("vnt") || has("tinc") {
        return OverlayMatch::UnknownProvider;
    }
    OverlayMatch::None
}

fn is_virtual_bridge_adapter(name_l: &str, desc_l: &str) -> bool {
    const TOKENS: &[&str] = &[
        "vethernet",
        "wsl",
        "hyper-v",
        "vmware",
        "vmnet",
        "virtualbox",
        "vboxnet",
        "docker",
        "virbr",
        "podman",
        "cni",
        "flannel",
    ];
    TOKENS
        .iter()
        .any(|tok| name_l.contains(tok) || desc_l.contains(tok))
        || name_l.starts_with("br-")
}

fn is_generic_tunnel_name(name_l: &str) -> bool {
    match_iface_prefix(name_l, "tun")
        || match_iface_prefix(name_l, "utun")
        || match_iface_prefix(name_l, "tap")
}

/// Classify a usable IPv4 interface as LAN, Overlay/VPN, or Other.
#[must_use]
pub fn classify_ipv4_interface(
    name: &str,
    description: &str,
    ip: Ipv4Addr,
    is_tunnel: bool,
) -> (NetworkKind, Option<&'static str>) {
    let name_l = name.trim().to_ascii_lowercase();
    let desc_l = description.trim().to_ascii_lowercase();

    match detect_overlay_provider(name, &name_l, &desc_l) {
        OverlayMatch::Named(provider) => return (NetworkKind::Overlay, Some(provider)),
        OverlayMatch::UnknownProvider => return (NetworkKind::Overlay, None),
        OverlayMatch::None => {}
    }
    if is_cgnat_ipv4(ip) {
        return (NetworkKind::Overlay, None);
    }
    if is_virtual_bridge_adapter(&name_l, &desc_l) {
        return (NetworkKind::Other, None);
    }
    if is_tunnel || is_generic_tunnel_name(&name_l) {
        return (NetworkKind::Overlay, None);
    }
    if ip.is_private() {
        return (NetworkKind::Lan, None);
    }
    (NetworkKind::Other, None)
}

fn lan_subnet_rank(ip: Ipv4Addr) -> u8 {
    let [a, b, ..] = ip.octets();
    match (a, b) {
        (192, 168) => 0,
        (10, _) => 1,
        (172, 16..=31) => 2,
        _ => 3,
    }
}

fn prefer_candidate(existing: &HostNetworkInterface, candidate: &HostNetworkInterface) -> bool {
    let existing_key = (
        existing.kind.sort_rank(),
        u8::from(existing.provider.is_none()),
        u8::from(existing.name.trim().is_empty()),
        u8::from(existing.description.trim().is_empty()),
    );
    let candidate_key = (
        candidate.kind.sort_rank(),
        u8::from(candidate.provider.is_none()),
        u8::from(candidate.name.trim().is_empty()),
        u8::from(candidate.description.trim().is_empty()),
    );
    candidate_key < existing_key
}

/// Filter unusable/proxy-fake entries, deduplicate by IPv4, and sort deterministically.
#[must_use]
pub fn normalize_and_sort_interfaces(raw: Vec<HostNetworkInterface>) -> Vec<HostNetworkInterface> {
    let mut by_ip: BTreeMap<Ipv4Addr, HostNetworkInterface> = BTreeMap::new();
    for mut item in raw {
        let Ok(ip) = item.ip.trim().parse::<Ipv4Addr>() else {
            continue;
        };
        if !is_usable_host_ipv4(ip) || is_proxy_fake_tun_adapter(&item.name, &item.description) {
            continue;
        }
        item.ip = ip.to_string();
        let trimmed_name = item.name.trim().to_owned();
        let trimmed_desc = item.description.trim().to_owned();
        item.name = trimmed_name;
        item.description = trimmed_desc;
        item.provider = item
            .provider
            .take()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        match by_ip.get(&ip) {
            Some(existing) if !prefer_candidate(existing, &item) => {}
            _ => {
                by_ip.insert(ip, item);
            }
        }
    }

    let mut out: Vec<(Ipv4Addr, HostNetworkInterface)> = by_ip.into_iter().collect();
    out.sort_by(|(ip_a, a), (ip_b, b)| {
        a.kind
            .sort_rank()
            .cmp(&b.kind.sort_rank())
            .then_with(|| match a.kind {
                NetworkKind::Lan => lan_subnet_rank(*ip_a)
                    .cmp(&lan_subnet_rank(*ip_b))
                    .then_with(|| ip_a.octets().cmp(&ip_b.octets()))
                    .then_with(|| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                    }),
                NetworkKind::Overlay => u8::from(a.provider.is_none())
                    .cmp(&u8::from(b.provider.is_none()))
                    .then_with(|| {
                        a.provider
                            .as_deref()
                            .unwrap_or(&a.name)
                            .to_ascii_lowercase()
                            .cmp(
                                &b.provider
                                    .as_deref()
                                    .unwrap_or(&b.name)
                                    .to_ascii_lowercase(),
                            )
                    })
                    .then_with(|| ip_a.octets().cmp(&ip_b.octets())),
                NetworkKind::Other => a
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| ip_a.octets().cmp(&ip_b.octets())),
            })
    });
    out.into_iter().map(|(_, item)| item).collect()
}

/// Select the preferred advertised host IPv4 (`Lan` -> `Overlay` -> `Other`).
#[must_use]
pub fn preferred_lan_ipv4(interfaces: &[HostNetworkInterface]) -> Option<Ipv4Addr> {
    for target in [NetworkKind::Lan, NetworkKind::Overlay, NetworkKind::Other] {
        if let Some(ip) = interfaces
            .iter()
            .filter(|iface| iface.kind == target)
            .find_map(|iface| iface.ip.trim().parse::<Ipv4Addr>().ok())
            .filter(|ip| is_usable_host_ipv4(*ip))
        {
            return Some(ip);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_lan_overlay_and_virtual_bridges() {
        assert_eq!(
            classify_ipv4_interface(
                "WLAN",
                "Intel Wi-Fi 6",
                Ipv4Addr::new(192, 168, 1, 105),
                false
            ),
            (NetworkKind::Lan, None)
        );
        assert_eq!(
            classify_ipv4_interface("eth0", "", Ipv4Addr::new(10, 0, 12, 4), false),
            (NetworkKind::Lan, None)
        );
        assert_eq!(
            classify_ipv4_interface(
                "Tailscale",
                "Tailscale Tunnel",
                Ipv4Addr::new(100, 92, 14, 8),
                true
            ),
            (NetworkKind::Overlay, Some("Tailscale"))
        );
        assert_eq!(
            classify_ipv4_interface("zt3j2k4l5m", "", Ipv4Addr::new(172, 25, 1, 2), true),
            (NetworkKind::Overlay, Some("ZeroTier"))
        );
        assert_eq!(
            classify_ipv4_interface("wg0", "WireGuard Tunnel", Ipv4Addr::new(10, 8, 0, 2), true),
            (NetworkKind::Overlay, Some("WireGuard"))
        );
        assert_eq!(
            classify_ipv4_interface(
                "et0",
                "EasyTier Wintun",
                Ipv4Addr::new(10, 126, 126, 3),
                true
            ),
            (NetworkKind::Overlay, Some("EasyTier"))
        );
        assert_eq!(
            classify_ipv4_interface(
                "OpenVPN",
                "TAP-Windows Adapter V9",
                Ipv4Addr::new(10, 9, 0, 6),
                true
            ),
            (NetworkKind::Overlay, Some("OpenVPN"))
        );
        assert_eq!(
            classify_ipv4_interface(
                "OrayBoxVPN",
                "蒲公英虚拟网卡",
                Ipv4Addr::new(172, 16, 0, 9),
                true
            ),
            (NetworkKind::Overlay, Some("Oray PgyVPN"))
        );
        assert_eq!(
            classify_ipv4_interface("mesh-vpn", "", Ipv4Addr::new(100, 100, 1, 2), false),
            (NetworkKind::Overlay, None)
        );
        assert_eq!(
            classify_ipv4_interface("tun0", "", Ipv4Addr::new(172, 31, 0, 2), true),
            (NetworkKind::Overlay, None)
        );
        assert_eq!(
            classify_ipv4_interface(
                "vEthernet (WSL)",
                "Hyper-V Virtual Ethernet Adapter",
                Ipv4Addr::new(172, 24, 144, 1),
                false
            ),
            (NetworkKind::Other, None)
        );
        assert_eq!(
            classify_ipv4_interface("docker0", "", Ipv4Addr::new(172, 17, 0, 1), false),
            (NetworkKind::Other, None)
        );
        assert_eq!(
            classify_ipv4_interface("eth1", "", Ipv4Addr::new(203, 0, 113, 10), false),
            (NetworkKind::Other, None)
        );
    }

    #[test]
    fn filters_proxy_fake_ips_and_preserves_legitimate_wintun_vpn() {
        assert!(is_virtual_proxy_tun_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(is_virtual_proxy_tun_ipv4(Ipv4Addr::new(198, 19, 255, 254)));
        assert!(!is_usable_host_ipv4(Ipv4Addr::new(198, 18, 0, 1)));
        assert!(!is_usable_host_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_host_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_usable_host_ipv4(Ipv4Addr::new(169, 254, 10, 2)));
        assert!(is_proxy_fake_tun_adapter("Meta", "Clash Mihomo TUN"));
        assert!(is_proxy_fake_tun_adapter("singbox_tun", "sing-box"));
        assert!(!is_proxy_fake_tun_adapter(
            "EasyTier",
            "Wintun Userspace Tunnel"
        ));
    }

    #[test]
    fn deduplicates_sorts_and_picks_preferred_lan_ipv4() {
        let items = normalize_and_sort_interfaces(vec![
            HostNetworkInterface {
                ip: "172.24.144.1".into(),
                name: "vEthernet (WSL)".into(),
                description: String::new(),
                kind: NetworkKind::Other,
                provider: None,
            },
            HostNetworkInterface {
                ip: "100.92.14.8".into(),
                name: "Tailscale".into(),
                description: String::new(),
                kind: NetworkKind::Overlay,
                provider: Some("Tailscale".into()),
            },
            HostNetworkInterface {
                ip: "10.0.0.5".into(),
                name: "eth0".into(),
                description: String::new(),
                kind: NetworkKind::Lan,
                provider: None,
            },
            HostNetworkInterface {
                ip: "198.18.0.1".into(),
                name: "Clash".into(),
                description: String::new(),
                kind: NetworkKind::Overlay,
                provider: None,
            },
            HostNetworkInterface {
                ip: "192.168.1.105".into(),
                name: String::new(),
                description: String::new(),
                kind: NetworkKind::Other,
                provider: None,
            },
            HostNetworkInterface {
                ip: "192.168.1.105".into(),
                name: "WLAN".into(),
                description: "Intel Wi-Fi".into(),
                kind: NetworkKind::Lan,
                provider: None,
            },
        ]);

        let ips: Vec<&str> = items.iter().map(|i| i.ip.as_str()).collect();
        assert_eq!(
            ips,
            vec!["192.168.1.105", "10.0.0.5", "100.92.14.8", "172.24.144.1"]
        );
        assert_eq!(items[0].name, "WLAN");
        assert_eq!(
            preferred_lan_ipv4(&items),
            Some(Ipv4Addr::new(192, 168, 1, 105))
        );
    }
}
