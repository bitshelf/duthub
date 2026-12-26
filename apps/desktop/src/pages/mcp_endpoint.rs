//! Shared popup MCP endpoint/transport selector for single-DUT and Domain MCP panels.
//!
//! Supports four simultaneous access targets:
//! - Direct local-IPC `stdio` (`duthub mcp-stdio --dut|--domain`), no plaintext token or TCP port.
//! - Local loopback HTTP (`http://127.0.0.1:<port>/mcp`) with Bearer token.
//! - Live-enumerated LAN IPv4 addresses (`NetworkKind::Lan`).
//! - Live-enumerated Overlay / Mesh VPN IPv4 addresses (`NetworkKind::Overlay`) and other host networks.
//!
//! Selecting an item only updates which `.mcp.json` snippet is displayed and copied; it never
//! stops other network listeners or marks connection edit forms dirty.

use duthub_core::domain::ROOT_DOMAIN_ID;
use duthub_core::net::{HostNetworkInterface, NetworkKind};
use duthub_proto::dto::{
    mcp_client_config, mcp_http_url_for_host, mcp_server_name, mcp_stdio_args, mcp_stdio_config,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, deferred, div, px,
};

use crate::components::{icon_btn, pill, subtle};
use crate::i18n;
use crate::icons::icon;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::detected_lan_ip;

/// Selected MCP display/export target inside a DUT or Domain popup picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpDisplayTarget {
    /// Direct local-IPC `stdio` (`duthub mcp-stdio`).
    Stdio,
    /// Loopback HTTP (`http://127.0.0.1:<port>/mcp`) with Bearer token.
    LoopbackHttp,
    /// Specific live host IPv4 address (LAN, Overlay/VPN, or Other).
    NetworkIp(String),
}

/// Scope identifying whether a popup picker configures a single DUT or a domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpPickerScope<'a> {
    Dut(&'a str),
    Domain(&'a str),
}

/// Collect live host IPv4 interfaces from `mcp_status`, synthesizing a fallback
/// LAN entry when connected to an older daemon that only populates `lan_ip`.
#[must_use]
pub fn available_interfaces(w: &Workbench) -> Vec<HostNetworkInterface> {
    if let Some(status) = w.mcp_status.as_ref()
        && !status.network_interfaces.is_empty()
    {
        return status.network_interfaces.clone();
    }
    if let Some(ip) = detected_lan_ip(w) {
        return vec![HostNetworkInterface {
            ip,
            name: i18n::label("mcpBadgeLan").to_owned(),
            description: String::new(),
            kind: NetworkKind::Lan,
            provider: None,
        }];
    }
    Vec::new()
}

/// Resolve the effective displayed target honoring user choice and network mode.
///
/// When network access is enabled and no explicit choice is saved, defaults to the
/// preferred LAN IP (or the matching remote SSH host IP on remote targets), falling
/// back to Overlay/Other IPs and then `Stdio` / `LoopbackHttp`.
#[must_use]
pub fn resolve_effective_target(
    selected: Option<&McpDisplayTarget>,
    network_enabled: bool,
    is_remote: bool,
    remote_host: Option<&str>,
    interfaces: &[HostNetworkInterface],
) -> McpDisplayTarget {
    if let Some(choice) = selected {
        match choice {
            McpDisplayTarget::Stdio => return McpDisplayTarget::Stdio,
            McpDisplayTarget::LoopbackHttp => return McpDisplayTarget::LoopbackHttp,
            McpDisplayTarget::NetworkIp(ip) if network_enabled => {
                let live = interfaces.iter().any(|iface| iface.ip == *ip);
                let matches_remote = remote_host
                    .map(str::trim)
                    .is_some_and(|h| !h.is_empty() && h == ip.as_str());
                if live || matches_remote {
                    return McpDisplayTarget::NetworkIp(ip.clone());
                }
            }
            McpDisplayTarget::NetworkIp(_) => {}
        }
    }

    if network_enabled {
        if is_remote
            && let Some(host) = remote_host
                .map(str::trim)
                .filter(|h| !h.is_empty() && *h != "127.0.0.1" && *h != "localhost")
        {
            return McpDisplayTarget::NetworkIp(host.to_owned());
        }
        for kind in [NetworkKind::Lan, NetworkKind::Overlay, NetworkKind::Other] {
            if let Some(iface) = interfaces.iter().find(|iface| iface.kind == kind) {
                return McpDisplayTarget::NetworkIp(iface.ip.clone());
            }
        }
        return if is_remote {
            McpDisplayTarget::LoopbackHttp
        } else {
            McpDisplayTarget::Stdio
        };
    }

    if is_remote {
        McpDisplayTarget::LoopbackHttp
    } else {
        McpDisplayTarget::Stdio
    }
}

/// Build the `.mcp.json` snippet for the given scope and selected target.
#[must_use]
pub fn build_mcp_client_snippet(
    scope: McpPickerScope<'_>,
    target: &McpDisplayTarget,
    port: u16,
    token: &str,
    stdio_command: &str,
    stdio_config_dir: Option<&str>,
) -> String {
    let (server_name, dut_id, domain_id) = match scope {
        McpPickerScope::Dut(id) => (mcp_server_name(id), Some(id), None),
        McpPickerScope::Domain(ROOT_DOMAIN_ID) => ("duthub".to_owned(), None, Some(ROOT_DOMAIN_ID)),
        McpPickerScope::Domain(id) => (mcp_server_name(&format!("domain-{id}")), None, Some(id)),
    };
    match target {
        McpDisplayTarget::Stdio => {
            let args = mcp_stdio_args(dut_id, domain_id, stdio_config_dir);
            mcp_stdio_config(&server_name, stdio_command, &args)
        }
        McpDisplayTarget::LoopbackHttp => {
            let url = format!("http://127.0.0.1:{port}/mcp");
            mcp_client_config(&server_name, &url, token)
        }
        McpDisplayTarget::NetworkIp(ip) => {
            let url = mcp_http_url_for_host(port, ip);
            mcp_client_config(&server_name, &url, token)
        }
    }
}

/// Build the compact trigger icon, badge text, and monospace value for the picker button.
#[must_use]
pub fn trigger_summary(
    target: &McpDisplayTarget,
    port: u16,
    interfaces: &[HostNetworkInterface],
    is_remote: bool,
) -> (&'static str, String, String) {
    match target {
        McpDisplayTarget::Stdio => (
            "terminal",
            "stdio".to_owned(),
            if is_remote {
                i18n::label("mcpStdioRemoteTitle").to_owned()
            } else {
                "duthub mcp-stdio".to_owned()
            },
        ),
        McpDisplayTarget::LoopbackHttp => (
            "laptop",
            "127.0.0.1".to_owned(),
            format!("http://127.0.0.1:{port}/mcp"),
        ),
        McpDisplayTarget::NetworkIp(ip) => {
            let matched = interfaces.iter().find(|iface| iface.ip == *ip);
            let badge = match matched {
                Some(iface) if iface.kind == NetworkKind::Lan => {
                    i18n::label("mcpBadgeLan").to_owned()
                }
                Some(iface) if iface.kind == NetworkKind::Overlay => {
                    let base = i18n::label("mcpBadgeOverlay");
                    match iface.provider.as_deref() {
                        Some(prov) => format!("{base} · {prov}"),
                        None => base.to_owned(),
                    }
                }
                Some(_) => i18n::label("mcpBadgeOther").to_owned(),
                None => i18n::label("mcpBadgeLan").to_owned(),
            };
            ("globe", badge, format!("http://{ip}:{port}/mcp"))
        }
    }
}

fn interface_badge(iface: &HostNetworkInterface) -> String {
    if let Some(prov) = iface.provider.as_deref().filter(|s| !s.is_empty()) {
        if !iface.name.is_empty() && !iface.name.eq_ignore_ascii_case(prov) {
            return format!("{prov} · {}", iface.name);
        }
        return prov.to_owned();
    }
    if !iface.name.is_empty() {
        return iface.name.clone();
    }
    match iface.kind {
        NetworkKind::Lan => i18n::label("mcpBadgeLan").to_owned(),
        NetworkKind::Overlay => i18n::label("mcpBadgeOverlay").to_owned(),
        NetworkKind::Other => i18n::label("mcpBadgeOther").to_owned(),
    }
}

fn set_picker_target(w: &mut Workbench, is_dut: bool, target_id: &str, choice: McpDisplayTarget) {
    if is_dut {
        w.conn.dut_mcp_targets.insert(target_id.to_owned(), choice);
    } else {
        w.settings_ui
            .domain_mcp_targets
            .insert(target_id.to_owned(), choice);
    }
}

fn render_group_header(label: &str, p: &'static Palette) -> Div {
    div()
        .px(px(8.))
        .pt(px(8.))
        .pb(px(3.))
        .text_size(px(10.5))
        .font_weight(FontWeight(600.0))
        .text_color(p.faint)
        .child(SharedString::from(label.to_owned()))
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared popup picker renders trigger, grouped Local/LAN/Overlay/Other options, and refresh action"
)]
pub fn render_mcp_target_picker(
    w: &Workbench,
    picker_id: &str,
    scope: McpPickerScope<'_>,
    selected: &McpDisplayTarget,
    port: u16,
    network_enabled: bool,
    interfaces: &[HostNetworkInterface],
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let key: SharedString = picker_id.to_owned().into();
    let open = w.form.open_dd.as_deref() == Some(picker_id);
    let is_remote = w.core.target().address.is_some();
    let (is_dut, scope_id) = match scope {
        McpPickerScope::Dut(id) => (true, id.to_owned()),
        McpPickerScope::Domain(id) => (false, id.to_owned()),
    };
    let (trig_icon, trig_badge, trig_value) =
        trigger_summary(selected, port, interfaces, is_remote);

    let toggle_key = key.clone();
    let mut container = div().relative().min_w_0();
    let trigger_row = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .min_w_0()
        .child(
            div()
                .id(SharedString::from(format!("{picker_id}-btn")))
                .test_support()
                .flex_1()
                .min_w_0()
                .min_h(px(32.))
                .px(px(10.))
                .py(px(5.))
                .rounded(px(7.))
                .bg(p.bg)
                .border_1()
                .border_color(if open { p.accent } else { p.border })
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .flex()
                .items_center()
                .gap(px(7.))
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    let was_open = this.form.open_dd.as_deref() == Some(toggle_key.as_ref());
                    this.form.open_dd = (!was_open).then(|| toggle_key.to_string());
                    if !was_open {
                        this.spawn_refresh_mcp_status(cx);
                    }
                    cx.notify();
                }))
                .child(icon(trig_icon).size(px(13.)).text_color(p.accent))
                .child(pill(&trig_badge, p))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(MONO_FONT)
                        .text_size(px(11.5))
                        .text_color(p.text)
                        .child(SharedString::from(trig_value)),
                )
                .child(
                    icon(if open { "chevron-down" } else { "chevron" })
                        .size(px(13.))
                        .text_color(p.muted),
                ),
        )
        .child(
            icon_btn(format!("{picker_id}-refresh"), "refresh", p)
                .w(px(28.))
                .h(px(28.))
                .tooltip(i18n::label("mcpRefreshNetworks"))
                .on_click(cx.listener(|this, _ev, _win, cx| {
                    this.spawn_refresh_mcp_status(cx);
                    cx.notify();
                })),
        );
    container = container.child(trigger_row);

    if open {
        let mut list = div()
            .id(SharedString::from(format!("{picker_id}-list")))
            .test_support()
            .absolute()
            .top_full()
            .left_0()
            .mt(px(4.))
            .w_full()
            .min_w(px(300.))
            .max_h(px(340.))
            .overflow_y_scroll()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .rounded(px(8.))
            .shadow_md()
            .p(px(5.))
            .flex()
            .flex_col()
            .gap(px(2.))
            .occlude();

        // Group 1: Local (direct stdio + 127.0.0.1 HTTP with Bearer token)
        list = list.child(render_group_header(i18n::label("mcpGroupLocal"), p));

        let stdio_active = *selected == McpDisplayTarget::Stdio;
        let stdio_scope_id = scope_id.clone();
        let stdio_title = if is_remote {
            i18n::label("mcpStdioRemoteTitle")
        } else {
            i18n::label("mcpStdioTitle")
        };
        list = list.child(
            div()
                .id(SharedString::from(format!("{picker_id}-opt-stdio")))
                .test_support()
                .px(px(8.))
                .py(px(6.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .when(stdio_active, |el| el.bg(p.accent_weak))
                .flex()
                .items_center()
                .gap(px(8.))
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    set_picker_target(this, is_dut, &stdio_scope_id, McpDisplayTarget::Stdio);
                    this.form.open_dd = None;
                    cx.notify();
                }))
                .child(icon("terminal").size(px(13.)).text_color(if stdio_active {
                    p.accent
                } else {
                    p.muted
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight(550.0))
                                        .text_color(if stdio_active { p.accent } else { p.text })
                                        .child(stdio_title),
                                )
                                .child(pill("stdio", p)),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .truncate()
                                .child(i18n::label("mcpStdioDesc")),
                        ),
                )
                .when(stdio_active, |el| {
                    el.child(icon("check").size(px(13.)).text_color(p.accent))
                }),
        );

        let loop_active = *selected == McpDisplayTarget::LoopbackHttp;
        let loop_scope_id = scope_id.clone();
        list = list.child(
            div()
                .id(SharedString::from(format!("{picker_id}-opt-loopback")))
                .test_support()
                .px(px(8.))
                .py(px(6.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .when(loop_active, |el| el.bg(p.accent_weak))
                .flex()
                .items_center()
                .gap(px(8.))
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    set_picker_target(this, is_dut, &loop_scope_id, McpDisplayTarget::LoopbackHttp);
                    this.form.open_dd = None;
                    cx.notify();
                }))
                .child(icon("laptop").size(px(13.)).text_color(if loop_active {
                    p.accent
                } else {
                    p.muted
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight(550.0))
                                        .text_color(if loop_active { p.accent } else { p.text })
                                        .child(i18n::label("mcpLoopbackHttpTitle")),
                                )
                                .child(pill("127.0.0.1", p)),
                        )
                        .child(
                            div()
                                .font_family(MONO_FONT)
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .truncate()
                                .child(format!("http://127.0.0.1:{port}/mcp")),
                        ),
                )
                .when(loop_active, |el| {
                    el.child(icon("check").size(px(13.)).text_color(p.accent))
                }),
        );

        let mut next_idx = 0usize;
        for (kind, header_key, empty_key) in [
            (NetworkKind::Lan, "mcpGroupLan", Some("mcpNoLanDetected")),
            (
                NetworkKind::Overlay,
                "mcpGroupOverlay",
                Some("mcpNoOverlayDetected"),
            ),
            (NetworkKind::Other, "mcpGroupOther", None),
        ] {
            let group: Vec<&HostNetworkInterface> =
                interfaces.iter().filter(|i| i.kind == kind).collect();
            if group.is_empty() && empty_key.is_none() {
                continue;
            }
            list = list.child(render_group_header(i18n::label(header_key), p));
            if group.is_empty() {
                if let Some(empty) = empty_key {
                    list = list.child(
                        div()
                            .px(px(10.))
                            .py(px(4.))
                            .child(subtle(i18n::label(empty), p)),
                    );
                }
                continue;
            }
            for iface in group {
                let idx = next_idx;
                next_idx += 1;
                let ip = iface.ip.clone();
                let active = network_enabled
                    && matches!(selected, McpDisplayTarget::NetworkIp(cur) if cur == &ip);
                let badge = interface_badge(iface);
                let item_id = SharedString::from(format!("{picker_id}-opt-ip-{idx}"));
                let mut row = div()
                    .id(item_id)
                    .test_support()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .when(active, |el| el.bg(p.accent_weak))
                    .when(network_enabled, |el| {
                        let pick_ip = ip.clone();
                        let pick_scope = scope_id.clone();
                        el.cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                set_picker_target(
                                    this,
                                    is_dut,
                                    &pick_scope,
                                    McpDisplayTarget::NetworkIp(pick_ip.clone()),
                                );
                                this.form.open_dd = None;
                                cx.notify();
                            }))
                    })
                    .when(!network_enabled, |el| el.opacity(0.5))
                    .child(icon("globe").size(px(13.)).text_color(if active {
                        p.accent
                    } else {
                        p.muted
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.))
                                    .text_color(if active { p.accent } else { p.text })
                                    .child(SharedString::from(format!("{ip}:{port}"))),
                            )
                            .child(pill(&badge, p)),
                    );
                if active {
                    row = row.child(icon("check").size(px(13.)).text_color(p.accent));
                }
                list = list.child(row);
            }
        }

        // Footer hint explaining simultaneous multi-network listening vs loopback-only mode.
        list = list.child(
            div()
                .mt(px(4.))
                .pt(px(6.))
                .px(px(8.))
                .pb(px(3.))
                .border_t_1()
                .border_color(p.line)
                .child(subtle(
                    i18n::label(if network_enabled {
                        "mcpMultiIpSimultaneousHint"
                    } else {
                        "mcpNetworkDisabledHint"
                    }),
                    p,
                )),
        );

        container = container.child(deferred(list).with_priority(5));
    }

    container
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_interfaces() -> Vec<HostNetworkInterface> {
        vec![
            HostNetworkInterface {
                ip: "192.168.1.105".into(),
                name: "WLAN".into(),
                description: String::new(),
                kind: NetworkKind::Lan,
                provider: None,
            },
            HostNetworkInterface {
                ip: "100.92.14.8".into(),
                name: "Tailscale".into(),
                description: String::new(),
                kind: NetworkKind::Overlay,
                provider: Some("Tailscale".into()),
            },
        ]
    }

    #[test]
    fn defaults_to_preferred_lan_ip_when_network_enabled_and_stdio_when_loopback() {
        let ifaces = sample_interfaces();
        assert_eq!(
            resolve_effective_target(None, true, false, None, &ifaces),
            McpDisplayTarget::NetworkIp("192.168.1.105".into())
        );
        assert_eq!(
            resolve_effective_target(None, false, false, None, &ifaces),
            McpDisplayTarget::Stdio
        );
        assert_eq!(
            resolve_effective_target(None, false, true, Some("10.0.0.2"), &ifaces),
            McpDisplayTarget::LoopbackHttp
        );
        assert_eq!(
            resolve_effective_target(None, true, true, Some("10.0.0.2"), &ifaces),
            McpDisplayTarget::NetworkIp("10.0.0.2".into())
        );
    }

    #[test]
    fn falls_back_when_selected_network_ip_disappears_or_network_disabled() {
        let ifaces = sample_interfaces();
        let stale = McpDisplayTarget::NetworkIp("10.99.99.99".into());
        assert_eq!(
            resolve_effective_target(Some(&stale), true, false, None, &ifaces),
            McpDisplayTarget::NetworkIp("192.168.1.105".into())
        );
        let overlay = McpDisplayTarget::NetworkIp("100.92.14.8".into());
        assert_eq!(
            resolve_effective_target(Some(&overlay), true, false, None, &ifaces),
            overlay
        );
        assert_eq!(
            resolve_effective_target(Some(&overlay), false, false, None, &ifaces),
            McpDisplayTarget::Stdio
        );
    }

    #[test]
    fn builds_stdio_loopback_and_network_snippets_for_dut_and_domain() {
        let dut_stdio = build_mcp_client_snippet(
            McpPickerScope::Dut("board-a"),
            &McpDisplayTarget::Stdio,
            8799,
            "secret-tok",
            "D:\\duthub.exe",
            Some("D:\\custom\\.duthub"),
        );
        let parsed: serde_json::Value = serde_json::from_str(&dut_stdio).unwrap();
        assert_eq!(parsed["mcpServers"]["duthub-board-a"]["type"], "stdio");
        assert_eq!(
            parsed["mcpServers"]["duthub-board-a"]["args"],
            serde_json::json!([
                "mcp-stdio",
                "--dut",
                "board-a",
                "--config-dir",
                "D:\\custom\\.duthub"
            ])
        );
        assert!(!dut_stdio.contains("secret-tok"));

        let dom_loop = build_mcp_client_snippet(
            McpPickerScope::Domain(ROOT_DOMAIN_ID),
            &McpDisplayTarget::LoopbackHttp,
            8797,
            "dom-tok",
            "duthub.exe",
            None,
        );
        assert!(dom_loop.contains("http://127.0.0.1:8797/mcp"));
        assert!(dom_loop.contains("Bearer dom-tok"));

        let overlay_http = build_mcp_client_snippet(
            McpPickerScope::Domain("dom-lab"),
            &McpDisplayTarget::NetworkIp("100.92.14.8".into()),
            9001,
            "lab-tok",
            "duthub.exe",
            None,
        );
        assert!(overlay_http.contains("http://100.92.14.8:9001/mcp"));
        assert!(overlay_http.contains("Bearer lab-tok"));
    }
}
