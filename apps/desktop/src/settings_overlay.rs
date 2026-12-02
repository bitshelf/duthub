//! Full-window Settings overlay matching the original Duthub Settings layout
//! plus the Herdr-style `Remote Hosts` management panel.

use duthub_core::model::DownloadProxyMode;
use duthub_remote::ConnectionState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    ClipboardItem, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    div, px,
};

use crate::i18n;
use crate::icons::icon;
use crate::remote_ui::{AuthKindChoice, HostFormDraft, HostFormField, auth_badge, shell_badge};
use crate::theme::Palette;
use crate::workbench::Workbench;

/// Navigation pages inside the Settings overlay sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    Agent,
    Flash,
    UsbDebug,
    Relay,
    Serial,
    Media,
    ToolDownloads,
    General,
    RemoteHosts,
    About,
}

const FONT_FAMILIES: &[(&str, Option<&str>)] = &[
    ("Default", None),
    ("Cascadia Mono", Some("Cascadia Mono")),
    ("JetBrains Mono", Some("JetBrains Mono")),
    ("Consolas", Some("Consolas")),
];

/// Render a pill-style toggle switch matching the original Duthub Settings UI.
fn toggle_switch(
    id: &'static str,
    on: bool,
    p: &Palette,
    on_toggle: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(38.0))
        .h(px(20.0))
        .rounded(px(10.0))
        .p(px(2.0))
        .bg(if on { p.accent } else { p.raised })
        .border_1()
        .border_color(if on { p.accent } else { p.border })
        .cursor_pointer()
        .flex()
        .items_center()
        .when(on, gpui_kit::Styled::justify_end)
        .child(div().w(px(14.0)).h(px(14.0)).rounded(px(7.0)).bg(if on {
            p.accent_contrast
        } else {
            p.text
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                on_toggle(this, cx);
                cx.notify();
            }),
        )
}

/// Render a standard Settings row (title + muted description left, control right).
fn setting_row(
    title: impl Into<SharedString>,
    desc: impl Into<SharedString>,
    control: gpui_kit::AnyElement,
    p: &Palette,
) -> gpui_kit::Div {
    div()
        .w_full()
        .py(px(14.0))
        .border_b_1()
        .border_color(p.line)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
                        .text_size(px(13.5))
                        .text_color(p.text)
                        .child(title.into()),
                )
                .child(div().text_xs().text_color(p.muted).child(desc.into())),
        )
        .child(control)
}

fn section_heading(icon_name: &str, title: &str, p: &Palette) -> gpui_kit::Div {
    div()
        .pt(px(20.0))
        .pb(px(10.0))
        .border_b_1()
        .border_color(p.line)
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(icon(icon_name).size(px(15.0)).text_color(p.accent))
        .child(
            div()
                .text_size(px(14.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(title.to_owned()),
        )
}

/// Render the full-window Settings overlay.
pub fn render_settings_overlay(
    w: &Workbench,
    page: SettingsPage,
    p: &Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let query = w.settings_search.trim().to_ascii_lowercase();
    let nav_items: &[(&'static str, &'static str, &'static str, SettingsPage)] = &[
        ("nav-agent", "spark", "agent", SettingsPage::Agent),
        ("nav-flash", "hard-drive", "flashTitle", SettingsPage::Flash),
        ("nav-usb", "usb", "usbDebugTitle", SettingsPage::UsbDebug),
        ("nav-relay", "bolt", "relayTitle", SettingsPage::Relay),
        (
            "nav-serial",
            "terminal",
            "serialTitle",
            SettingsPage::Serial,
        ),
        ("nav-media", "eye", "deviceMonitor", SettingsPage::Media),
        (
            "nav-tools",
            "download",
            "toolsDownload",
            SettingsPage::ToolDownloads,
        ),
        ("nav-general", "settings", "settings", SettingsPage::General),
        (
            "nav-remote",
            "globe",
            "remoteHostsTitle",
            SettingsPage::RemoteHosts,
        ),
        ("nav-about", "info", "aboutTitle", SettingsPage::About),
    ];

    let mut sidebar_items = div().flex().flex_col().gap(px(3.0));
    for &(id, ico, key, target_page) in nav_items {
        let label = i18n::label(key);
        if !query.is_empty() && !label.to_ascii_lowercase().contains(&query) {
            continue;
        }
        let active = page == target_page;
        sidebar_items = sidebar_items.child(
            div()
                .id(id)
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if active { p.raised } else { p.sidebar })
                .hover(|s| s.bg(p.hover))
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    icon(ico)
                        .size(px(15.0))
                        .text_color(if active { p.accent } else { p.muted }),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(if active { p.text } else { p.muted })
                        .child(label),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.open_settings_page(target_page);
                        cx.notify();
                    }),
                ),
        );
    }

    let page_title = match page {
        SettingsPage::Agent => i18n::label("agent"),
        SettingsPage::Flash => i18n::label("flashTitle"),
        SettingsPage::UsbDebug => i18n::label("usbDebugTitle"),
        SettingsPage::Relay => i18n::label("relayTitle"),
        SettingsPage::Serial => i18n::label("serialTitle"),
        SettingsPage::Media => i18n::label("deviceMonitor"),
        SettingsPage::ToolDownloads => i18n::label("toolsDownload"),
        SettingsPage::General => i18n::label("settings"),
        SettingsPage::RemoteHosts => i18n::label("remoteHostsTitle"),
        SettingsPage::About => i18n::label("aboutTitle"),
    };

    let content = match page {
        SettingsPage::General => render_general_page(w, p, cx).into_any_element(),
        SettingsPage::Agent => render_agent_page(w, p, cx).into_any_element(),
        SettingsPage::Flash => render_flash_page(w, p).into_any_element(),
        SettingsPage::UsbDebug => render_usb_debug_page(w, p, cx).into_any_element(),
        SettingsPage::Relay => render_relay_page(w, p, cx).into_any_element(),
        SettingsPage::Serial => render_serial_page(w, p, cx).into_any_element(),
        SettingsPage::Media => render_media_page(w, p).into_any_element(),
        SettingsPage::ToolDownloads => render_tools_page(w, p, cx).into_any_element(),
        SettingsPage::RemoteHosts => render_remote_hosts_page(w, p, cx).into_any_element(),
        SettingsPage::About => render_about_page(w, p).into_any_element(),
    };

    div()
        .id("settings-overlay-root")
        .absolute()
        .inset_0()
        .bg(p.bg)
        .flex()
        .flex_row()
        .child(
            // Left sidebar with search box + 10 navigation categories
            div()
                .w(px(236.0))
                .h_full()
                .bg(p.sidebar)
                .border_r_1()
                .border_color(p.border)
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .id("settings-search-box")
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(6.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(if w.settings_search_focused {
                            p.accent
                        } else {
                            p.border
                        })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon("search").size(px(13.0)).text_color(p.muted))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if w.settings_search.is_empty() {
                                    p.faint
                                } else {
                                    p.text
                                })
                                .child(if w.settings_search.is_empty() {
                                    i18n::label("searchSettings").to_owned()
                                } else {
                                    w.settings_search.clone()
                                }),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.settings_search_focused = true;
                                this.host_form_open = false;
                                cx.notify();
                            }),
                        ),
                )
                .child(sidebar_items),
        )
        .child(
            // Right content area with header bar + scrollable settings body
            div()
                .flex_1()
                .h_full()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(46.0))
                        .flex_none()
                        .px(px(24.0))
                        .border_b_1()
                        .border_color(p.line)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(page_title),
                                )
                                .when(
                                    page != SettingsPage::RemoteHosts && w.core.target().is_remote,
                                    |el| {
                                        el.child(
                                            div()
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(p.accent_weak)
                                                .text_xs()
                                                .text_color(p.accent)
                                                .child(w.core.target().label),
                                        )
                                    },
                                ),
                        )
                        .child(
                            div()
                                .id("btn-close-settings")
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(p.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon("x").size(px(15.0)).text_color(p.muted))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                        this.close_settings();
                                        cx.notify();
                                    }),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("settings-scroll-body")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .px(px(28.0))
                        .py(px(18.0))
                        .child(
                            div()
                                .max_w(px(860.0))
                                .w_full()
                                .mx_auto()
                                .flex()
                                .flex_col()
                                .child(content),
                        ),
                ),
        )
}

fn render_general_page(
    w: &Workbench,
    p: &Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let is_zh = w.lang.code() == "zh-CN";
    let lang_label = if is_zh {
        "简体中文 ▾"
    } else {
        "English ▾"
    };
    let theme_label = match w.theme_mode {
        crate::theme::ThemeMode::Dark => {
            if is_zh {
                "深色 ▾"
            } else {
                "Dark ▾"
            }
        }
        crate::theme::ThemeMode::Light => {
            if is_zh {
                "浅色 ▾"
            } else {
                "Light ▾"
            }
        }
    };
    let show_cmd = w.settings.terminal.show_command_bar;
    let taskbar_alerts_on = !w.settings.alerts.mute_taskbar_alerts;
    let font_label = w.settings.terminal.font_family.clone().unwrap_or_else(|| {
        if is_zh {
            "默认字体".to_owned()
        } else {
            "Default".to_owned()
        }
    });
    let font_size = w.effective_font_size();

    div()
        .flex()
        .flex_col()
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .pb(px(6.0))
                .child(i18n::label("settings")),
        )
        .child(section_heading(
            "settings",
            i18n::label("displayAndInteraction"),
            p,
        ))
        .child(setting_row(
            i18n::label("language"),
            i18n::label("languageDesc"),
            div()
                .id("set-lang-btn")
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .hover(|s| s.border_color(p.accent))
                .text_xs()
                .text_color(p.text)
                .child(lang_label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.toggle_language();
                        cx.notify();
                    }),
                )
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            i18n::label("theme"),
            i18n::label("themeDesc"),
            div()
                .id("set-theme-btn")
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .hover(|s| s.border_color(p.accent))
                .text_xs()
                .text_color(p.text)
                .child(theme_label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.toggle_theme();
                        cx.notify();
                    }),
                )
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            i18n::label("showCustomCommands"),
            i18n::label("showCustomCommandsDesc"),
            toggle_switch(
                "set-show-cmd-bar",
                show_cmd,
                p,
                |this, _cx| this.toggle_show_command_bar(),
                cx,
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            i18n::label("taskbarAlerts"),
            i18n::label("taskbarAlertsDesc"),
            toggle_switch(
                "set-taskbar-alerts",
                taskbar_alerts_on,
                p,
                |this, _cx| this.toggle_taskbar_alerts(),
                cx,
            )
            .into_any_element(),
            p,
        ))
        .child(section_heading("terminal", i18n::label("terminalFont"), p))
        .child(setting_row(
            i18n::label("fontFamilyLabel"),
            i18n::label("fontFamilyDesc"),
            div()
                .id("set-font-family")
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .hover(|s| s.border_color(p.accent))
                .text_xs()
                .text_color(p.text)
                .child(format!("{font_label} ▾"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.cycle_terminal_font(FONT_FAMILIES);
                        cx.notify();
                    }),
                )
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            i18n::label("fontSizeLabel"),
            i18n::label("fontSizeDesc"),
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("set-font-dec")
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(p.text)
                        .child("-")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.adjust_font_size(-0.5);
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .text_xs()
                        .text_color(p.text)
                        .child(format!("{font_size:.1} px")),
                )
                .child(
                    div()
                        .id("set-font-inc")
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(p.text)
                        .child("+")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.adjust_font_size(0.5);
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .id("set-font-reset")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.muted)
                        .child(i18n::label("restoreDefault"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.reset_font_size();
                                cx.notify();
                            }),
                        ),
                )
                .into_any_element(),
            p,
        ))
}

fn render_agent_page(w: &Workbench, p: &Palette, cx: &mut Context<Workbench>) -> impl IntoElement {
    let lan_enabled = w
        .mcp_status
        .as_ref()
        .map_or(w.settings.agent_access.lan_access, |s| s.lan_access);
    let host_display = w
        .mcp_status
        .as_ref()
        .and_then(|s| s.advertised_host.clone())
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let port_display = w
        .mcp_status
        .as_ref()
        .map_or(w.settings.agent_access.http_port, |s| s.main_port);
    let snippet = w
        .mcp_export
        .as_ref()
        .map_or_else(|| "{}".to_owned(), |e| e.config_json.clone());
    let snippet_copy = snippet.clone();

    let dut_id = w.selected_dut_id.clone();
    let active_status = dut_id.as_deref().and_then(|id| {
        w.agent_sessions
            .iter()
            .find(|s| s.dut_id == id)
            .map(|s| s.status.clone())
    });
    let transcript_text = if w.agent_transcript.is_empty() {
        "No Agent transcript entries yet on the target server.".to_owned()
    } else {
        w.agent_transcript
            .iter()
            .map(|e| format!("[{}] {}", e.kind, e.text))
            .collect::<Vec<_>>()
            .join("\n")
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("agent")),
        )
        .child(section_heading("shield", "MCP HTTP Server", p))
        .child(setting_row(
            "LAN Access (0.0.0.0 + Bearer)",
            format!("Endpoint: http://{host_display}:{port_display}/mcp"),
            toggle_switch(
                "set-lan-access",
                lan_enabled,
                p,
                |this, _cx| this.toggle_lan_access(),
                cx,
            )
            .into_any_element(),
            p,
        ))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(p.muted).child(".mcp.json"))
                .child(
                    div()
                        .id("btn-settings-copy-mcp")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(p.accent)
                        .text_xs()
                        .text_color(p.accent_contrast)
                        .cursor_pointer()
                        .child("Copy .mcp.json")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    snippet_copy.clone(),
                                ));
                                this.status_toast = Some("Copied .mcp.json".to_owned());
                                cx.notify();
                            }),
                        ),
                ),
        )
        .child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.term)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.term_fg)
                .child(snippet),
        )
        .child(section_heading("spark", "Hosted Agent Session", p))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().text_xs().text_color(p.text).child(format!(
                    "{}: {}",
                    w.core.target().label,
                    active_status.as_deref().unwrap_or("stopped")
                )))
                .child(
                    div()
                        .id("btn-set-agent-start")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(p.accent)
                        .text_xs()
                        .text_color(p.accent_contrast)
                        .cursor_pointer()
                        .child("Start")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                if let Some(id) = this.selected_dut_id.clone() {
                                    if let Err(err) = this.core.agent_session_start(&id) {
                                        this.status_toast =
                                            Some(format!("Agent start failed: {err}"));
                                    }
                                    this.refresh_agent();
                                    cx.notify();
                                }
                            }),
                        ),
                )
                .child(
                    div()
                        .id("btn-set-agent-stop")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(p.raised)
                        .text_xs()
                        .text_color(p.text)
                        .cursor_pointer()
                        .child("Stop")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                if let Some(id) = this.selected_dut_id.clone() {
                                    let _ = this.core.agent_session_stop(&id);
                                    this.refresh_agent();
                                    cx.notify();
                                }
                            }),
                        ),
                ),
        )
        .child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .child(transcript_text),
        )
}

fn render_flash_page(w: &Workbench, p: &Palette) -> impl IntoElement {
    let mut rows = div().flex().flex_col().gap(px(8.0));
    if w.settings.flash_tools.is_empty() {
        rows = rows.child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.muted)
                .child("No flash tool presets configured in settings.json."),
        );
    } else {
        for preset in &w.settings.flash_tools {
            rows = rows.child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.text)
                            .child(preset.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(preset.executable.clone()),
                    ),
            );
        }
    }
    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("flashTitle")),
        )
        .child(rows)
}

fn render_usb_debug_page(
    w: &Workbench,
    p: &Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let mut list = div().flex().flex_col().gap(px(6.0));
    if w.adb_devices.is_empty() {
        list = list.child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.muted)
                .child("No USB debug devices reported by target daemon."),
        );
    } else {
        for dev in &w.adb_devices {
            let line = serde_json::to_string(dev).unwrap_or_default();
            list = list.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.text)
                    .child(line),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(21.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(i18n::label("usbDebugTitle")),
                )
                .child(
                    div()
                        .id("btn-refresh-adb")
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(p.raised)
                        .text_xs()
                        .text_color(p.text)
                        .cursor_pointer()
                        .child("Refresh")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.refresh_usb_and_tools();
                                cx.notify();
                            }),
                        ),
                ),
        )
        .child(setting_row(
            "ADB Executable",
            w.settings.tools.adb_executable.clone(),
            div()
                .text_xs()
                .text_color(p.muted)
                .child(w.settings.tools.hdc_executable.clone())
                .into_any_element(),
            p,
        ))
        .child(list)
}

fn render_relay_page(w: &Workbench, p: &Palette, cx: &mut Context<Workbench>) -> impl IntoElement {
    let roles: &[(&'static str, &'static str, &'static str)] = &[
        ("hold-power", "power", "Hold Power"),
        ("hold-reset", "reset", "Hold Reset"),
        ("hold-recovery", "recovery", "Hold Recovery"),
        ("hold-maskrom", "maskrom", "Hold MaskROM"),
        ("hold-pkey", "power_key", "Hold Power Key"),
    ];
    let mut hold_row = div().flex().flex_wrap().gap(px(8.0));
    for &(id, role, label) in roles {
        let active = w.holding_relay.as_ref().is_some_and(|(_, r)| r == role);
        hold_row = hold_row.child(
            div()
                .id(id)
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(if active { p.warn } else { p.raised })
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(if active { p.accent_contrast } else { p.text })
                .cursor_pointer()
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.start_hold(role);
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                        this.release_active_hold();
                        cx.notify();
                    }),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                        this.release_active_hold();
                        cx.notify();
                    }),
                ),
        );
    }

    let recipes: &[(&'static str, &'static str, &'static str)] = &[
        ("set-rcp-reboot", "reboot", "Reboot"),
        ("set-rcp-maskrom", "enter_maskrom", "Enter MaskROM"),
        ("set-rcp-loader", "enter_loader", "Enter Loader"),
        ("set-rcp-flash", "flash_boot", "Flash & Boot"),
    ];
    let mut recipe_row = div().flex().flex_wrap().gap(px(8.0));
    for &(id, recipe, label) in recipes {
        recipe_row = recipe_row.child(
            div()
                .id(id)
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .cursor_pointer()
                .child(label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.run_recipe(recipe);
                        cx.notify();
                    }),
                ),
        );
    }

    let mut boards_view = div().flex().flex_col().gap(px(6.0));
    if w.duts_file.relay_boards.is_empty() {
        boards_view = boards_view.child(
            div()
                .text_xs()
                .text_color(p.muted)
                .child("No USB relay boards registered in duts.json."),
        );
    } else {
        for board in &w.duts_file.relay_boards {
            boards_view = boards_view.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .justify_between()
                    .child(div().text_xs().text_color(p.text).child(format!(
                        "{} ({} · {} ch)",
                        board.name, board.driver, board.channel_count
                    )))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(board.node.clone()),
                    ),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("relayTitle")),
        )
        .child(section_heading("bolt", "Relay Boards", p))
        .child(boards_view)
        .child(section_heading("power", "Hold-to-Test Matrix", p))
        .child(hold_row)
        .child(section_heading("play", "DutNode Recipes", p))
        .child(recipe_row)
}

fn render_serial_page(w: &Workbench, p: &Palette, cx: &mut Context<Workbench>) -> impl IntoElement {
    let scrollback = w.settings.serial.scrollback_rows.unwrap_or(1000);
    let copy_on_select = w.settings.serial.copy_on_select;
    let paste_on_right = w.settings.serial.paste_on_right_click;

    div()
        .flex()
        .flex_col()
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .pb(px(6.0))
                .child(i18n::label("serialTitle")),
        )
        .child(setting_row(
            "Scrollback History Rows",
            "Terminal scrollback capacity for newly opened serial sessions",
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .id("set-sb-dec")
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.text)
                        .child("-500")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.adjust_scrollback(-500);
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .px(px(8.0))
                        .text_xs()
                        .text_color(p.text)
                        .child(scrollback.to_string()),
                )
                .child(
                    div()
                        .id("set-sb-inc")
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.text)
                        .child("+500")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.adjust_scrollback(500);
                                cx.notify();
                            }),
                        ),
                )
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Copy on Select",
            "Automatically copy highlighted terminal text to the clipboard",
            toggle_switch(
                "set-copy-select",
                copy_on_select,
                p,
                |this, _cx| this.toggle_copy_on_select(),
                cx,
            )
            .into_any_element(),
            p,
        ))
        .child(setting_row(
            "Paste on Right-Click",
            "Right-click inside the terminal viewport to paste clipboard text",
            toggle_switch(
                "set-paste-right",
                paste_on_right,
                p,
                |this, _cx| this.toggle_paste_on_right_click(),
                cx,
            )
            .into_any_element(),
            p,
        ))
}

fn render_media_page(w: &Workbench, p: &Palette) -> impl IntoElement {
    let mut rows = div().flex().flex_col().gap(px(8.0));
    for dut in &w.duts {
        let hdmi = if dut.media.hdmi.video.is_empty() {
            "unbound".to_owned()
        } else {
            dut.media.hdmi.video.clone()
        };
        let cam = if dut.media.camera.video.is_empty() {
            "unbound".to_owned()
        } else {
            dut.media.camera.video.clone()
        };
        rows = rows.child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_sm().text_color(p.text).child(dut.name.clone()))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("HDMI: {hdmi}")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("Camera: {cam}")),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("deviceMonitor")),
        )
        .child(rows)
}

fn render_tools_page(w: &Workbench, p: &Palette, cx: &mut Context<Workbench>) -> impl IntoElement {
    let proxy_label = match w.settings.tools.download.proxy.mode {
        DownloadProxyMode::Env => "Env ▾",
        DownloadProxyMode::Off => "Direct (Off) ▾",
        DownloadProxyMode::Custom => "Custom ▾",
    };

    let mut rows = div().flex().flex_col().gap(px(8.0));
    if w.tools_status.is_empty() {
        rows = rows.child(
            div()
                .text_xs()
                .text_color(p.muted)
                .child("No tool download entries reported."),
        );
    } else {
        for tool in &w.tools_status {
            let tool_id = tool.id.clone();
            let status_text = if tool.installing {
                format!("Downloading ({} B)...", tool.bytes_received)
            } else if tool.installed {
                tool.effective_path
                    .clone()
                    .unwrap_or_else(|| "Installed".to_owned())
            } else {
                "Not installed".to_owned()
            };
            rows = rows.child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_sm().text_color(p.text).child(tool.name.clone()))
                            .child(div().text_xs().text_color(p.muted).child(status_text)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("btn-install-{}", tool.id)))
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(if tool.installed { p.raised } else { p.accent })
                            .text_xs()
                            .text_color(if tool.installed {
                                p.text
                            } else {
                                p.accent_contrast
                            })
                            .cursor_pointer()
                            .child(if tool.installing {
                                "Installing..."
                            } else if tool.installed {
                                "Reinstall"
                            } else {
                                "Download"
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    this.install_tool(&tool_id, true);
                                    cx.notify();
                                }),
                            ),
                    ),
            );
        }
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("toolsDownload")),
        )
        .child(rows)
        .child(setting_row(
            "Download Proxy",
            "Proxy policy used by duthub-tooldown on the target server",
            div()
                .id("set-proxy-mode")
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .text_xs()
                .text_color(p.text)
                .child(proxy_label)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.cycle_download_proxy();
                        cx.notify();
                    }),
                )
                .into_any_element(),
            p,
        ))
}

/// Herdr-style `Remote Hosts` management page (matching user's screenshot).
fn render_remote_hosts_page(
    w: &Workbench,
    p: &Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let active_target_id = w.core.target().id;
    let is_live = matches!(w.core.connection_state(), ConnectionState::Live { .. });

    let mut host_rows = div().flex().flex_col();

    // Row 1: This Computer (with Restart Server button — no Stop Server button)
    let is_local_live = active_target_id == "local" && is_live;
    host_rows = host_rows.child(
        div()
            .py(px(12.0))
            .border_b_1()
            .border_color(p.line)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .id("remote-row-local")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(i18n::label("remoteThisComputer")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(w.local_hostname.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(i18n::label("localServerConnected")),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.switch_to_local();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_local_live { p.accent } else { p.muted })
                            .child(if is_local_live {
                                i18n::label("remoteConnected")
                            } else {
                                i18n::label("remoteConnect")
                            }),
                    )
                    .child(
                        div()
                            .id("btn-restart-local-server")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .bg(p.raised)
                            .border_1()
                            .border_color(p.border)
                            .hover(|s| s.border_color(p.accent))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text)
                            .child(i18n::label("remoteRestartServer"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.restart_local_server();
                                    cx.notify();
                                }),
                            ),
                    ),
            ),
    );

    // Saved remote host rows
    for entry in &w.hosts_file.hosts {
        let is_active = active_target_id == entry.id && is_live;
        let entry_connect = entry.clone();
        let entry_edit = entry.clone();
        let delete_id = entry.id.clone();
        host_rows = host_rows.child(
            div()
                .py(px(12.0))
                .border_b_1()
                .border_color(p.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .id(SharedString::from(format!("remote-row-{}", entry.id)))
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(entry.label.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(entry.address.clone()),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                this.initiate_remote_connect(entry_connect.clone());
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if is_active { p.accent } else { p.muted })
                                .child(if is_active {
                                    i18n::label("remoteConnected")
                                } else {
                                    i18n::label("remoteSaved")
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("remote-edit-{}", entry.id)))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .bg(p.raised)
                                .border_1()
                                .border_color(p.border)
                                .cursor_pointer()
                                .text_xs()
                                .text_color(p.text)
                                .child(i18n::label("remoteEdit"))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                        this.host_form = HostFormDraft::from_entry(&entry_edit);
                                        this.host_form_open = true;
                                        this.settings_search_focused = false;
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("remote-remove-{}", entry.id)))
                                .px(px(10.0))
                                .py(px(4.0))
                                .rounded(px(5.0))
                                .bg(gpui_kit::Rgba {
                                    r: 72.0 / 255.0,
                                    g: 27.0 / 255.0,
                                    b: 31.0 / 255.0,
                                    a: 1.0,
                                })
                                .border_1()
                                .border_color(p.red)
                                .cursor_pointer()
                                .text_xs()
                                .text_color(p.red)
                                .child(i18n::label("remoteRemove"))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                        this.delete_saved_host(&delete_id);
                                        cx.notify();
                                    }),
                                ),
                        ),
                ),
        );
    }

    let field_box = |id: &'static str, title: &'static str, value: String, field: HostFormField| {
        let active = w.host_form.active_field == field;
        div()
            .id(id)
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(p.term)
            .border_1()
            .border_color(if active { p.accent } else { p.border })
            .cursor_pointer()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(div().text_xs().text_color(p.faint).child(title))
            .child(
                div()
                    .text_xs()
                    .text_color(p.text)
                    .child(if value.is_empty() {
                        "…".to_owned()
                    } else {
                        value
                    }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                    this.host_form.active_field = field;
                    this.settings_search_focused = false;
                    cx.notify();
                }),
            )
    };

    let auth_label = match w.host_form.auth_kind {
        AuthKindChoice::Agent => "SSH Agent / Default Keys",
        AuthKindChoice::KeyFile => "Private Key File",
        AuthKindChoice::Password => "Password",
    };

    let ssh_socket = if cfg!(windows) {
        "default (OpenSSH / Pageant)".to_owned()
    } else {
        std::env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| "default".to_owned())
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(21.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(i18n::label("remoteHostsTitle")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(i18n::label("remoteHostsSubtitle")),
                ),
        )
        .child(
            div()
                .pt(px(8.0))
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(i18n::label("remoteHostsSection")),
        )
        .child(host_rows)
        .child(
            div()
                .pt(px(6.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .id("btn-open-add-remote")
                        .px(px(12.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .bg(p.raised)
                        .border_1()
                        .border_color(p.border)
                        .hover(|s| s.border_color(p.accent))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.text)
                        .child(i18n::label("switcherAddRemote"))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.host_form = HostFormDraft::default();
                                this.host_form_open = !this.host_form_open;
                                this.settings_search_focused = false;
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.faint)
                        .child(i18n::label("remoteLocalScopeNote")),
                ),
        )
        .when(w.host_form_open, |el| {
            el.child(
                div()
                    .p(px(14.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.accent)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(field_box(
                        "field-host-label",
                        i18n::label("remoteLabelField"),
                        w.host_form.label.clone(),
                        HostFormField::Label,
                    ))
                    .child(field_box(
                        "field-host-addr",
                        i18n::label("remoteAddressField"),
                        w.host_form.address.clone(),
                        HostFormField::Address,
                    ))
                    .when(w.host_form.auth_kind == AuthKindChoice::KeyFile, |f| {
                        f.child(field_box(
                            "field-host-key",
                            i18n::label("remoteKeyPathField"),
                            w.host_form.key_path.clone(),
                            HostFormField::KeyPath,
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("btn-cycle-auth")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(format!(
                                        "{}: {auth_label}",
                                        i18n::label("remoteAuthField")
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.host_form.cycle_auth();
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-cycle-shell")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(format!(
                                        "{}: {}",
                                        i18n::label("remoteShellField"),
                                        shell_badge(w.host_form.shell)
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.host_form.cycle_shell();
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-cancel-host")
                                    .ml_auto()
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.muted)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteCancel"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.host_form_open = false;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-save-host")
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_xs()
                                    .text_color(p.accent_contrast)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteSaveHost"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.save_host_form();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    ),
            )
        })
        .child(
            div()
                .pt(px(12.0))
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(i18n::label("remoteSshSection")),
        )
        .child(setting_row(
            i18n::label("remoteSshAgent"),
            auth_badge(&duthub_remote::AuthPreference::Agent),
            div()
                .px(px(12.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .child("System ▾")
                .into_any_element(),
            p,
        ))
        .child(setting_row(
            i18n::label("remoteSshAgentSocket"),
            "Active SSH agent endpoint",
            div()
                .text_xs()
                .text_color(p.muted)
                .child(ssh_socket)
                .into_any_element(),
            p,
        ))
}

fn render_about_page(w: &Workbench, p: &Palette) -> impl IntoElement {
    let status = w.core.daemon_status().ok();
    let host_line = w.core.host_info().map_or_else(
        || w.core.target().label,
        |h| {
            let lan = h
                .lan_ip
                .as_deref()
                .map_or_else(String::new, |ip| format!(" · LAN {ip}"));
            format!("{} ({}/{}{lan})", h.hostname, h.os, h.arch)
        },
    );
    let details = format!(
        "Duthub v{}\nTarget Daemon: {host_line}\nConfig Dir: {}\nWork Dir: {}\nActive Sessions: {}\nConnected Clients: {}",
        env!("CARGO_PKG_VERSION"),
        w.core.local_config_dir().display(),
        w.core.local_workdir().display(),
        status.as_ref().map_or(0, |s| s.active_sessions),
        status.as_ref().map_or(0, |s| s.connected_clients),
    );
    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("aboutTitle")),
        )
        .child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .child(details),
        )
}
