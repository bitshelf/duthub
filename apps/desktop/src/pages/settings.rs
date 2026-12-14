//! General Settings page matching `legacy`:
//! Appearance & language, terminal font, workspace dir & storage quota, quick commands CRUD,
//! MCP Access (LAN `0.0.0.0` + real server LAN IP, Bearer credential grant matrix, `.mcp.json` &
//! `SKILL.md` export), A2A global & peer management, Global Alerts suppression, and Config Import/Export.

use duthub_core::agent_access::{AgentCredential, AgentListener, DutAction, DutGrant};
use duthub_core::alerts::AlertSource;
use duthub_core::model::{A2aConfig, A2aPeer, QuickCommand};
use duthub_proto::dto::ExportedClientConfigDto;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::{
    BtnVariant, btn, chip, copy_text, field, icon_btn, panel_head, pill, subtle, toggle,
};
use crate::i18n::{self, Lang};
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::{
    alert_source_label_key, config_block, detected_lan_ip, listener_endpoint_label, setting_row,
    settings_panel, settings_panel_with_header,
};

const FONT_FAMILIES: &[(&str, Option<&str>)] = &[
    ("Default", None),
    ("Cascadia Mono", Some("Cascadia Mono")),
    ("JetBrains Mono", Some("JetBrains Mono")),
    ("Consolas", Some("Consolas")),
];

const GRANT_ACTIONS: [(DutAction, &str); 8] = [
    (DutAction::Read, "agentAccessGrantRead"),
    (DutAction::Capture, "agentAccessGrantCapture"),
    (DutAction::SerialWrite, "agentAccessGrantSerialWrite"),
    (DutAction::Reset, "agentAccessGrantReset"),
    (DutAction::Power, "agentAccessGrantPower"),
    (DutAction::Relay, "agentAccessGrantRelay"),
    (DutAction::Adb, "agentAccessGrantAdb"),
    (DutAction::Flash, "agentAccessGrantFlash"),
];

/// Render the full General Settings page (`ConfigPage::Settings` parity).
pub fn render_settings(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.))
        .mx_auto()
        .w_full()
        .pb(px(24.))
        .child(
            div().pb(px(10.)).child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight(650.0))
                    .text_color(p.text)
                    .child(i18n::label("settings")),
            ),
        )
        .child(appearance_panel(w, p, cx))
        .child(terminal_font_panel(w, p, cx))
        .child(workspace_dir_panel(w, p, window, cx))
        .child(commands_panel(w, p, window, cx))
        .child(a2a_panel(w, p, window, cx))
        .child(global_alerts_panel(w, p, cx))
        .child(config_files_panel(w, p, window, cx))
}

fn appearance_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let lang_options = vec![
        ("System".to_owned(), 0),
        ("简体中文".to_owned(), 1),
        ("English".to_owned(), 2),
    ];
    let lang_idx = match w.settings.appearance.language.as_str() {
        "zh-CN" => 1,
        "en-US" => 2,
        _ => 0,
    };
    let lang_select = w.settings_select_field(
        "set-lang-select",
        lang_options[lang_idx].0.clone(),
        lang_options,
        Some(lang_idx),
        std::sync::Arc::new(|this, idx, _, cx| {
            let setting = match idx {
                1 => "zh-CN",
                2 => "en-US",
                _ => "system",
            };
            let resolved = Lang::from_setting(setting);
            resolved.activate();
            this.lang = resolved;
            let mut next = this.settings.clone();
            setting.clone_into(&mut next.appearance.language);
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let theme_options: Vec<(String, usize)> = crate::theme::ThemeMode::ALL
        .iter()
        .enumerate()
        .map(|(idx, mode)| (i18n::label(mode.i18n_key()).to_owned(), idx))
        .collect();
    let theme_idx = crate::theme::ThemeMode::ALL
        .iter()
        .position(|&mode| mode == w.theme_mode)
        .unwrap_or(0);
    let theme_select = w.settings_select_field(
        "set-theme-select",
        theme_options[theme_idx].0.clone(),
        theme_options,
        Some(theme_idx),
        std::sync::Arc::new(|this, idx, _, cx| {
            let selected = crate::theme::ThemeMode::ALL
                .get(idx)
                .copied()
                .unwrap_or_default();
            let mut next = this.settings.clone();
            selected.id().clone_into(&mut next.appearance.theme);
            this.theme_mode = selected;
            this.sync_brand_theme(cx);
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let show_cmd = toggle("set-show-cmd-bar", w.settings.terminal.show_command_bar, p).on_click(
        cx.listener(|this, _, _, cx| {
            this.toggle_show_command_bar();
            cx.notify();
        }),
    );

    let tray_alerts = toggle(
        "set-taskbar-alerts",
        !w.settings.alerts.mute_taskbar_alerts,
        p,
    )
    .on_click(cx.listener(|this, _, _, cx| {
        this.toggle_taskbar_alerts();
        cx.notify();
    }));

    let body = div()
        .child(setting_row(
            i18n::label("language"),
            i18n::label("languageDesc"),
            div().w(px(160.)).child(lang_select),
            p,
        ))
        .child(setting_row(
            i18n::label("theme"),
            i18n::label("themeDesc"),
            div().w(px(260.)).child(theme_select),
            p,
        ))
        .child(setting_row(
            i18n::label("showCustomCommands"),
            i18n::label("showCustomCommandsDesc"),
            show_cmd,
            p,
        ))
        .child(setting_row(
            i18n::label("taskbarAlerts"),
            i18n::label("taskbarAlertsDesc"),
            tray_alerts,
            p,
        ));
    settings_panel(
        "settings",
        i18n::label("displayAndInteraction"),
        None,
        body,
        p,
    )
}

fn terminal_font_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let current = w.settings.terminal.font_family.as_deref();
    let idx = FONT_FAMILIES
        .iter()
        .position(|(_, fam)| *fam == current)
        .unwrap_or(0);
    let font_select = w.settings_select_field(
        "set-font-family",
        FONT_FAMILIES[idx].0.to_owned(),
        FONT_FAMILIES
            .iter()
            .enumerate()
            .map(|(i, (name, _))| ((*name).to_owned(), i))
            .collect(),
        Some(idx),
        std::sync::Arc::new(|this, choice, _, cx| {
            let mut next = this.settings.clone();
            next.terminal.font_family = FONT_FAMILIES
                .get(choice)
                .and_then(|(_, fam)| (*fam).map(str::to_owned));
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );
    let font_size = w.effective_font_size();

    let size_ctrl = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            btn("set-font-dec", "-", BtnVariant::Tiny, p).on_click(cx.listener(
                |this, _, _, cx| {
                    this.adjust_font_size(-0.5);
                    cx.notify();
                },
            )),
        )
        .child(
            div()
                .px(px(8.))
                .text_xs()
                .font_family(MONO_FONT)
                .text_color(p.text)
                .child(format!("{font_size:.1} px")),
        )
        .child(
            btn("set-font-inc", "+", BtnVariant::Tiny, p).on_click(cx.listener(
                |this, _, _, cx| {
                    this.adjust_font_size(0.5);
                    cx.notify();
                },
            )),
        )
        .child(
            btn(
                "set-font-reset",
                i18n::label("restoreDefault"),
                BtnVariant::Tiny,
                p,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.reset_font_size();
                cx.notify();
            })),
        );

    let body = div()
        .child(setting_row(
            i18n::label("fontFamilyLabel"),
            i18n::label("fontFamilyDesc"),
            div().w(px(180.)).child(font_select),
            p,
        ))
        .child(setting_row(
            i18n::label("fontSizeLabel"),
            i18n::label("fontSizeDesc"),
            size_ctrl,
            p,
        ));
    settings_panel("terminal", i18n::label("terminalFont"), None, body, p)
}

fn workspace_dir_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let dir_val = w.settings_input_value(In::WorkDir);
    let dir_placeholder = w
        .core
        .host_info()
        .and_then(|h| h.workdir)
        .unwrap_or_else(|| w.core.local_workdir().display().to_string());
    let dir_field =
        w.settings_text_field(In::WorkDir, &dir_val, &dir_placeholder, true, p, window, cx);
    let gib_val = w.settings_input_value(In::DutStorageGib);
    let gib_field = w.settings_text_field(In::DutStorageGib, &gib_val, "10", true, p, window, cx);

    let body = div()
        .child(setting_row(
            i18n::label("workspaceDirTitle"),
            i18n::label("workspaceDirHint"),
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().w(px(280.)).child(dir_field))
                .child(
                    btn(
                        "save-work-dir",
                        i18n::label("save"),
                        BtnVariant::TinyPrimary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let val = this.settings_input_value(In::WorkDir).trim().to_owned();
                        let mut next = this.settings.clone();
                        next.workspace_dir = (!val.is_empty()).then_some(val);
                        this.persist_settings(next);
                        this.form.drafts.remove(&In::WorkDir);
                        this.status_toast = Some(i18n::label("saved").to_owned());
                        cx.notify();
                    })),
                ),
            p,
        ))
        .child(setting_row(
            i18n::label("dutStorageGibTitle"),
            i18n::label("dutStorageGibHint"),
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().w(px(100.)).child(gib_field))
                .child(
                    btn("save-storage-gib", i18n::label("save"), BtnVariant::Tiny, p).on_click(
                        cx.listener(|this, _, _, cx| {
                            let raw = this.settings_input_value(In::DutStorageGib);
                            let mut next = this.settings.clone();
                            if raw.trim().is_empty() {
                                next.dut_storage_gib = None;
                            } else if let Ok(v) = raw.trim().parse::<u32>()
                                && v > 0
                            {
                                next.dut_storage_gib = Some(v);
                            } else {
                                this.status_toast =
                                    Some("Storage quota must be > 0 GiB".to_owned());
                                cx.notify();
                                return;
                            }
                            this.persist_settings(next);
                            this.form.drafts.remove(&In::DutStorageGib);
                            this.status_toast = Some(i18n::label("saved").to_owned());
                            cx.notify();
                        }),
                    ),
                ),
            p,
        ));
    settings_panel("folder", i18n::label("workspaceDirTitle"), None, body, p)
}

fn commands_panel(
    w: &mut Workbench,
    p: &'static Palette,
    _window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut body = div().flex().flex_col();
    for (index, command) in w.settings.commands.iter().enumerate() {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .py(px(9.))
                .px(px(11.))
                .mb(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(p.border)
                .bg(p.bg)
                .child(
                    div()
                        .min_w(px(105.))
                        .font_weight(FontWeight(600.0))
                        .text_size(px(12.))
                        .text_color(p.text)
                        .child(SharedString::from(command.name.clone())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .font_family(MONO_FONT)
                        .text_color(p.accent)
                        .overflow_hidden()
                        .child(SharedString::from(command.value.clone())),
                )
                .child(
                    icon_btn(SharedString::from(format!("cmd-del-{index}")), "trash", p).on_click(
                        cx.listener(move |this, _, _, cx| {
                            let mut next = this.settings.clone();
                            if index < next.commands.len() {
                                next.commands.remove(index);
                                this.persist_settings(next);
                            }
                            cx.notify();
                        }),
                    ),
                ),
        );
    }

    let add = btn(
        "add-command",
        i18n::label("addCommand"),
        BtnVariant::Tiny,
        p,
    )
    .on_click(cx.listener(move |_this, _, window, cx| {
        let name_s = cx.new(|cx| InputState::new(window, cx).placeholder("dmesg"));
        let val_s = cx.new(|cx| InputState::new(window, cx).placeholder("dmesg | tail -n 50"));
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let v = view.clone();
            let ns = name_s.clone();
            let vs = val_s.clone();
            dialog.width(px(420.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(i18n::label("addCommand")),
                    )
                    .child(field(
                        i18n::label("commandName"),
                        Input::new(&ns).w_full(),
                        None,
                        p,
                    ))
                    .child(field(
                        i18n::label("commandValue"),
                        Input::new(&vs).w_full(),
                        None,
                        p,
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(
                                Button::new("cmd-dlg-cancel")
                                    .label(i18n::label("cancel"))
                                    .on_click(|_, w, c| w.close_dialog(c)),
                            )
                            .child(
                                Button::new("cmd-dlg-save")
                                    .primary()
                                    .label(i18n::label("save"))
                                    .on_click(move |_, w, c| {
                                        let name = ns.read(c).value().trim().to_owned();
                                        let value = vs.read(c).value().to_string();
                                        w.close_dialog(c);
                                        let _ = v.update(c, |this, c| {
                                            if !name.is_empty() && !value.trim().is_empty() {
                                                let mut next = this.settings.clone();
                                                next.commands.push(QuickCommand {
                                                    name,
                                                    value,
                                                    icon: String::new(),
                                                });
                                                this.persist_settings(next);
                                            }
                                            c.notify();
                                        });
                                    }),
                            ),
                    ),
            )
        });
    }));

    let header =
        panel_head("bolt", i18n::label("customCommands"), p).child(div().flex_none().child(add));
    settings_panel_with_header(header, body, p)
}

/// The MCP settings page: LAN-first global endpoint configuration and
/// per-credential DUT authorization matrix.
pub fn render_mcp_settings(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.))
        .mx_auto()
        .w_full()
        .pb(px(24.))
        .child(
            div().pb(px(10.)).child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight(650.0))
                    .text_color(p.text)
                    .child(i18n::label("mcpSettingsTitle")),
            ),
        )
        .child(mcp_service_panel(w, p, window, cx))
        .child(mcp_credentials_panel(w, p, window, cx))
}

fn mcp_service_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let access = w.settings.agent_access.clone();
    let lan_ip = if access.lan_access && access.enabled {
        detected_lan_ip(w)
    } else {
        None
    };
    let port_val = w.settings_input_value(In::AgentAccessPort);
    let ttl_val = w.settings_input_value(In::AgentAccessTtl);
    let extra_port = w.settings_input_value(In::AgentAccessExtraPort);

    let port_field =
        w.settings_text_field(In::AgentAccessPort, &port_val, "8797", true, p, window, cx);
    let ttl_field = w.settings_text_field(In::AgentAccessTtl, &ttl_val, "120", true, p, window, cx);
    let extra_field = w.settings_text_field(
        In::AgentAccessExtraPort,
        &extra_port,
        "8788",
        true,
        p,
        window,
        cx,
    );

    let generic_listeners: Vec<&AgentListener> = access
        .listeners
        .iter()
        .filter(|l| l.dut_id.is_none())
        .collect();
    let bind_errors: Vec<(u16, String)> = w.mcp_status.as_ref().map_or_default(|s| {
        s.listeners
            .iter()
            .filter_map(|l| l.error.as_ref().map(|err| (l.port, err.clone())))
            .collect()
    });

    let status_badge = if !access.enabled {
        pill(i18n::label("mcpStatusStopped"), p)
    } else if !bind_errors.is_empty() {
        pill(i18n::label("mcpStatusError"), p)
            .text_color(p.red)
            .border_color(p.red)
    } else {
        pill(i18n::label("mcpStatusRunning"), p)
            .text_color(p.accent)
            .border_color(p.accent)
    };

    let mut body = div().flex().flex_col();

    if access.enabled {
        if access.lan_access && lan_ip.is_none() {
            body = body.child(div().pb(px(6.)).child(subtle(i18n::label("mcpLanNoIp"), p)));
        }
        for (port, err) in &bind_errors {
            body = body.child(
                div().pb(px(4.)).child(
                    subtle(
                        &i18n::message(
                            "mcpBindFailure",
                            &[("port", &port.to_string()), ("reason", err)],
                        ),
                        p,
                    )
                    .text_color(p.red),
                ),
            );
        }
    }

    body = body
        .child(setting_row(
            i18n::label("agentAccessAuthSwitch"),
            i18n::label("mcpServiceSwitchDesc"),
            toggle("aa-auth-enabled", access.enabled, p).on_click(cx.listener(
                |this, checked: &bool, _, cx| {
                    let mut next = this.settings.clone();
                    next.agent_access.enabled = *checked;
                    this.persist_settings(next);
                    this.refresh_mcp();
                    cx.notify();
                },
            )),
            p,
        ))
        .child(setting_row(
            i18n::label("mcpLanAccess"),
            i18n::label("mcpLanAccessDesc"),
            toggle("aa-lan-access", access.lan_access, p).on_click(cx.listener(
                |this, _, _, cx| {
                    this.toggle_lan_access();
                    this.refresh_mcp();
                    cx.notify();
                },
            )),
            p,
        ))
        .child(setting_row(
            i18n::label("mcpExperimentalFiles"),
            i18n::label("mcpFileTransferDesc"),
            toggle("aa-experimental-files", access.experimental_file_uploads, p).on_click(
                cx.listener(|this, checked: &bool, _, cx| {
                    let mut next = this.settings.clone();
                    next.agent_access.experimental_file_uploads = *checked;
                    this.persist_settings(next);
                    this.refresh_mcp();
                    cx.notify();
                }),
            ),
            p,
        ))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_end()
                .gap(px(12.))
                .py(px(14.))
                .border_b_1()
                .border_color(p.line)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight(600.0))
                                .text_color(p.text)
                                .child(i18n::label("agentAccessHttpPort")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(div().w(px(96.)).child(port_field))
                                .child(
                                    icon_btn("aa-random-port", "refresh", p)
                                        .w(px(28.))
                                        .h(px(28.))
                                        .tooltip(i18n::label("mcpRegeneratePort"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.randomize_global_mcp_port();
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight(600.0))
                                .text_color(p.text)
                                .child(i18n::label("agentAccessLeaseTtl")),
                        )
                        .child(div().w(px(88.)).child(ttl_field)),
                )
                .child(
                    btn("aa-save", i18n::label("save"), BtnVariant::TinyPrimary, p).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.save_agent_access_listen();
                            cx.notify();
                        }),
                    ),
                ),
        )
        .child(
            div()
                .pt(px(12.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight(600.0))
                                .text_color(p.text)
                                .child(i18n::label("mcpExtraPort")),
                        )
                        .child(div().w(px(110.)).child(extra_field))
                        .child(
                            btn(
                                "aa-add-listener",
                                i18n::label("mcpAddListener"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                let raw = this.settings_input_value(In::AgentAccessExtraPort);
                                let Ok(port @ 1..=u16::MAX) = raw.trim().parse::<u16>() else {
                                    this.status_toast =
                                        Some(i18n::label("mcpListenerInvalidPort").to_owned());
                                    cx.notify();
                                    return;
                                };
                                if crate::workbench::mcp_port_configured(
                                    &this.settings,
                                    &this.duts,
                                    port,
                                    None,
                                ) || !this
                                    .mcp_port_is_free(port, !this.settings.agent_access.lan_access)
                                {
                                    this.status_toast =
                                        Some(i18n::label("mcpListenerPortInUse").to_owned());
                                    cx.notify();
                                    return;
                                }
                                let mut next = this.settings.clone();
                                next.agent_access.listeners.push(AgentListener {
                                    id: format!(
                                        "mcp-{}",
                                        &uuid::Uuid::new_v4().simple().to_string()[..6]
                                    ),
                                    port,
                                    dut_id: None,
                                });
                                this.persist_settings(next);
                                this.form.drafts.remove(&In::AgentAccessExtraPort);
                                this.form.reset_field(In::AgentAccessExtraPort);
                                this.refresh_mcp();
                                cx.notify();
                            })),
                        ),
                )
                .children(generic_listeners.iter().map(|listener| {
                    let id = listener.id.clone();
                    setting_row(
                        &listener_endpoint_label(listener.port, lan_ip.as_deref()),
                        "",
                        icon_btn(format!("aa-remove-listener-{id}"), "trash", p).on_click(
                            cx.listener(move |this, _, _, cx| {
                                let mut next = this.settings.clone();
                                next.agent_access.listeners.retain(|l| l.id != id);
                                this.persist_settings(next);
                                this.refresh_mcp();
                                cx.notify();
                            }),
                        ),
                        p,
                    )
                })),
        );

    let skill_btn = btn("settings-mcp-export-skill", "SKILL.md", BtnVariant::Tiny, p).on_click(
        cx.listener(|this, _, _, cx| {
            if let Ok(md) = this.core.mcp_export_skill(None) {
                copy_text(cx, &md);
                this.status_toast = Some(i18n::label("mcpSkillCopied").to_owned());
            }
            cx.notify();
        }),
    );
    let header = panel_head("link", i18n::label("mcpServicePanelTitle"), p).child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(skill_btn)
            .child(status_badge),
    );
    settings_panel_with_header(header, body, p)
}

fn mcp_credentials_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let access = w.settings.agent_access.clone();
    let lan_ip = if access.lan_access && access.enabled {
        detected_lan_ip(w)
    } else {
        None
    };
    let cred_name = w.settings_input_value(In::AgentAccessCredName);
    let cred_field = w.settings_text_field(
        In::AgentAccessCredName,
        &cred_name,
        i18n::label("agentAccessCredNamePlaceholder"),
        false,
        p,
        window,
        cx,
    );

    let generic_listeners: Vec<&AgentListener> = access
        .listeners
        .iter()
        .filter(|l| l.dut_id.is_none())
        .collect();
    let endpoints: Vec<(Option<String>, u16)> = std::iter::once((None, access.http_port))
        .chain(
            generic_listeners
                .iter()
                .map(|l| (Some(l.id.clone()), l.port)),
        )
        .collect();
    let selected_idx = endpoints
        .iter()
        .position(|(id, _)| *id == w.settings_ui.agent_credential_listener)
        .unwrap_or(0);
    let listener_options: Vec<(String, usize)> = endpoints
        .iter()
        .enumerate()
        .map(|(i, (_, port))| (listener_endpoint_label(*port, lan_ip.as_deref()), i))
        .collect();
    let endpoint_ids: Vec<Option<String>> = endpoints.iter().map(|(id, _)| id.clone()).collect();
    let listener_select = w.settings_select_field(
        "aa-credential-listener",
        listener_endpoint_label(endpoints[selected_idx].1, lan_ip.as_deref()),
        listener_options,
        Some(selected_idx),
        std::sync::Arc::new(move |this, idx, _, cx| {
            if let Some(id) = endpoint_ids.get(idx) {
                this.settings_ui.agent_credential_listener.clone_from(id);
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let duts_list: Vec<(String, String)> = w
        .duts
        .iter()
        .map(|d| (d.id.clone(), d.name.clone()))
        .collect();
    let generic_creds: Vec<AgentCredential> = access
        .agents
        .iter()
        .filter(|cred| access.is_generic_credential(cred))
        .cloned()
        .collect();
    let can_revoke = generic_creds.len() > 1;
    let show_endpoint_tag = !generic_listeners.is_empty();
    let expanded_id = w.settings_ui.expanded_global_mcp_cred.clone();

    let mut cards = Vec::with_capacity(generic_creds.len());
    for cred in &generic_creds {
        let endpoint = show_endpoint_tag.then(|| {
            let port = match cred.listener_id.as_deref() {
                None => access.http_port,
                Some(id) => access
                    .listeners
                    .iter()
                    .find(|l| l.id == id)
                    .map_or(access.http_port, |l| l.port),
            };
            listener_endpoint_label(port, lan_ip.as_deref())
        });
        let expanded = expanded_id.as_deref() == Some(cred.id.as_str());
        let expanded_export = if expanded {
            w.ensure_global_mcp_export_cached(&cred.id)
        } else {
            None
        };
        cards.push(aa_credential_card(
            cred,
            endpoint,
            can_revoke,
            expanded,
            expanded_export.as_ref(),
            &duts_list,
            p,
            cx,
        ));
    }

    let body = div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(10.))
                .pb(px(6.))
                .child(div().w(px(220.)).child(cred_field))
                .when(!generic_listeners.is_empty(), |el| {
                    el.child(div().min_w(px(160.)).child(listener_select))
                })
                .child(
                    btn(
                        "aa-add-cred",
                        i18n::label("agentAccessGenerateAdd"),
                        BtnVariant::TinyPrimary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.create_agent_credential(cx);
                        cx.notify();
                    })),
                ),
        )
        .children(cards);

    settings_panel(
        "shield",
        i18n::label("agentAccessCredentialsSection"),
        None,
        body,
        p,
    )
}

fn grant_check(id: impl Into<SharedString>, checked: bool, p: &'static Palette) -> Stateful<Div> {
    div()
        .id(id.into())
        .size(px(16.))
        .rounded(px(4.))
        .border_1()
        .border_color(if checked { p.accent } else { p.border })
        .bg(if checked { p.accent } else { p.bg })
        .flex()
        .items_center()
        .justify_center()
        .text_color(p.accent_contrast)
        .text_size(px(11.))
        .cursor_pointer()
        .hover(|s| s.border_color(p.accent))
        .when(checked, |el| el.child("✓"))
}

#[expect(
    clippy::too_many_arguments,
    reason = "credential card renders per-credential metadata, toggle/copy/export actions, and grant matrix"
)]
fn aa_credential_card(
    cred: &AgentCredential,
    endpoint: Option<String>,
    can_revoke: bool,
    expanded: bool,
    expanded_export: Option<&ExportedClientConfigDto>,
    duts_list: &[(String, String)],
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let cred_id = cred.id.clone();
    let mut card = div()
        .mt(px(8.))
        .rounded(px(10.))
        .border_1()
        .border_color(p.line)
        .bg(p.surface)
        .px(px(12.))
        .py(px(10.))
        .flex()
        .flex_col()
        .gap(px(6.));

    let toggle_cred = cred.clone();
    let copy_cfg_id = cred_id.clone();
    let preview_id = cred_id.clone();
    let copy_token_id = cred_id.clone();
    let rotate_id = cred_id.clone();
    let revoke_id = cred_id.clone();

    let mut top_row = div().flex().flex_wrap().items_center().gap(px(8.)).child(
        div()
            .text_size(px(12.5))
            .font_weight(FontWeight(600.0))
            .text_color(p.text)
            .child(SharedString::from(cred.agent_name.clone())),
    );
    if let Some(ep) = endpoint {
        top_row = top_row.child(subtle(&ep, p));
    }
    top_row = top_row
        .child(
            chip(
                format!("aa-cred-toggle-{cred_id}"),
                i18n::label(if cred.enabled {
                    "agentAccessEnabled"
                } else {
                    "agentAccessDisabled"
                }),
                p,
            )
            .when(cred.enabled, |el| el.text_color(p.accent))
            .on_click(cx.listener(move |this, _, _, cx| {
                let mut updated = toggle_cred.clone();
                updated.enabled = !updated.enabled;
                let _ = this.core.mcp_credential_upsert(&updated);
                this.refresh_config();
                this.refresh_mcp();
                cx.notify();
            })),
        )
        .child(div().flex_1())
        .child(
            btn(
                format!("aa-cred-copy-cfg-{cred_id}"),
                i18n::label("mcpCopyConfig"),
                BtnVariant::TinyPrimary,
                p,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Ok(dto) = this.core.mcp_export_config_for_credential(&copy_cfg_id) {
                    copy_text(cx, &dto.config_json);
                    this.status_toast = Some(i18n::label("mcpConfigCopied").to_owned());
                }
                cx.notify();
            })),
        )
        .child(
            btn(
                format!("aa-cred-preview-{cred_id}"),
                ".mcp.json",
                BtnVariant::Tiny,
                p,
            )
            .child(
                crate::icons::kit_icon(if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                })
                .size(px(14.))
                .text_color(p.muted),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.settings_ui.expanded_global_mcp_cred = (!expanded).then(|| preview_id.clone());
                cx.notify();
            })),
        )
        .child(
            chip(
                format!("aa-cred-copy-{cred_id}"),
                i18n::label("mcpCopyToken"),
                p,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Ok(dto) = this.core.mcp_export_config_for_credential(&copy_token_id)
                    && !dto.token.trim().is_empty()
                {
                    copy_text(cx, &dto.token);
                    this.status_toast = Some(i18n::label("tokenCopied").to_owned());
                } else {
                    this.status_toast = Some(i18n::label("mcpCredentialMissing").to_owned());
                }
                cx.notify();
            })),
        )
        .child(
            chip(
                format!("aa-cred-rotate-{cred_id}"),
                i18n::label("mcpRegenerateToken"),
                p,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Ok(tok) = this.core.mcp_credential_rotate(&rotate_id) {
                    copy_text(cx, &tok);
                    this.refresh_config();
                    this.refresh_mcp();
                    this.status_toast = Some(i18n::label("tokenCopied").to_owned());
                }
                cx.notify();
            })),
        )
        .when(can_revoke, |el| {
            el.child(
                chip(
                    format!("aa-cred-revoke-{cred_id}"),
                    i18n::label("agentAccessRevoke"),
                    p,
                )
                .text_color(p.red)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let _ = this.core.mcp_credential_delete(&revoke_id);
                    if this.settings_ui.expanded_global_mcp_cred.as_deref()
                        == Some(revoke_id.as_str())
                    {
                        this.settings_ui.expanded_global_mcp_cred = None;
                    }
                    this.refresh_config();
                    this.refresh_mcp();
                    cx.notify();
                })),
            )
        });
    card = card.child(top_row);

    if let Some(export) = expanded_export {
        card = card.child(config_block(
            format!("aa-cred-cfg-block-{cred_id}"),
            None,
            &export.config_json,
            i18n::label("mcpCopyConfig"),
            i18n::label("mcpConfigCopied"),
            p,
            cx,
        ));
    }

    if duts_list.is_empty() {
        card = card.child(subtle(i18n::label("agentAccessNoSavedDuts"), p));
    } else {
        let all_dut_ids: Vec<String> = duts_list.iter().map(|(id, _)| id.clone()).collect();
        let all_duts_selected =
            !all_dut_ids.is_empty() && all_dut_ids.iter().all(|id| all_actions_granted(cred, id));
        let mut matrix = div().flex().flex_col().mt(px(2.));
        let mut header = div().flex().items_center().gap(px(4.)).py(px(2.));
        header = header
            .child(
                div()
                    .w(px(110.))
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(p.faint)
                    .child(i18n::label("agentAccessDutActionHeader")),
            )
            .child(
                div()
                    .w(px(64.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.))
                    .child(
                        grant_check(format!("aa-g-all-{cred_id}"), all_duts_selected, p).on_click(
                            cx.listener({
                                let updated = cred.clone();
                                let dut_ids = all_dut_ids;
                                move |this, _, _, cx| {
                                    let mut next_cred = updated.clone();
                                    toggle_all_duts_grants(&mut next_cred, &dut_ids);
                                    let _ = this.core.mcp_credential_upsert(&next_cred);
                                    this.refresh_config();
                                    this.refresh_mcp();
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.faint)
                            .child(i18n::label("mcpSelectAll")),
                    ),
            );
        for (_, label_key) in GRANT_ACTIONS {
            header = header.child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text_size(px(10.5))
                    .text_color(p.faint)
                    .child(i18n::label(label_key)),
            );
        }
        matrix = matrix.child(header);
        for (dut_id, dut_name) in duts_list {
            let mut row = div()
                .flex()
                .items_center()
                .gap(px(4.))
                .py(px(3.))
                .border_t_1()
                .border_color(p.line);
            let row_all_selected = all_actions_granted(cred, dut_id);
            let updated_row = cred.clone();
            let target_row_dut = dut_id.clone();
            row = row
                .child(
                    div()
                        .w(px(110.))
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(p.text)
                        .child(SharedString::from(dut_name.clone())),
                )
                .child(
                    div().w(px(64.)).flex_none().flex().justify_center().child(
                        grant_check(format!("aa-g-{cred_id}-{dut_id}-all"), row_all_selected, p)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut next_cred = updated_row.clone();
                                toggle_dut_all_grants(&mut next_cred, &target_row_dut);
                                let _ = this.core.mcp_credential_upsert(&next_cred);
                                this.refresh_config();
                                this.refresh_mcp();
                                cx.notify();
                            })),
                    ),
                );
            let granted = |action: DutAction| {
                cred.grants
                    .iter()
                    .find(|g| g.dut_id == *dut_id)
                    .is_some_and(|g| g.actions.contains(&action))
            };
            for (action, _) in GRANT_ACTIONS {
                let updated = cred.clone();
                let target_dut = dut_id.clone();
                row = row.child(
                    div().w(px(56.)).flex_none().flex().justify_center().child(
                        grant_check(
                            format!("aa-g-{}-{}-{}", cred_id, dut_id, action.as_str()),
                            granted(action),
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut next_cred = updated.clone();
                            toggle_grant_action(&mut next_cred, &target_dut, action);
                            let _ = this.core.mcp_credential_upsert(&next_cred);
                            this.refresh_config();
                            this.refresh_mcp();
                            cx.notify();
                        })),
                    ),
                );
            }
            matrix = matrix.child(row);
        }
        card = card.child(matrix);
    }

    card
}

fn all_actions_granted(cred: &AgentCredential, dut_id: &str) -> bool {
    cred.grants
        .iter()
        .find(|g| g.dut_id == dut_id)
        .is_some_and(|g| {
            GRANT_ACTIONS
                .iter()
                .all(|(action, _)| g.actions.contains(action))
        })
}

fn toggle_dut_all_grants(cred: &mut AgentCredential, dut_id: &str) {
    if all_actions_granted(cred, dut_id) {
        cred.grants.retain(|g| g.dut_id != dut_id);
        return;
    }
    let full_actions: Vec<DutAction> = GRANT_ACTIONS.iter().map(|(a, _)| *a).collect();
    if let Some(grant) = cred.grants.iter_mut().find(|g| g.dut_id == dut_id) {
        grant.actions = full_actions;
    } else {
        cred.grants.push(DutGrant {
            dut_id: dut_id.to_owned(),
            actions: full_actions,
        });
    }
}

fn toggle_all_duts_grants(cred: &mut AgentCredential, dut_ids: &[String]) {
    if dut_ids.is_empty() {
        return;
    }
    let all_selected = dut_ids.iter().all(|id| all_actions_granted(cred, id));
    if all_selected {
        cred.grants
            .retain(|g| !dut_ids.iter().any(|id| id == &g.dut_id));
        return;
    }
    let full_actions: Vec<DutAction> = GRANT_ACTIONS.iter().map(|(a, _)| *a).collect();
    for dut_id in dut_ids {
        if let Some(grant) = cred.grants.iter_mut().find(|g| g.dut_id == *dut_id) {
            grant.actions.clone_from(&full_actions);
        } else {
            cred.grants.push(DutGrant {
                dut_id: dut_id.clone(),
                actions: full_actions.clone(),
            });
        }
    }
}

fn toggle_grant_action(cred: &mut AgentCredential, dut_id: &str, action: DutAction) {
    if let Some(grant) = cred.grants.iter_mut().find(|g| g.dut_id == dut_id) {
        if let Some(pos) = grant.actions.iter().position(|a| *a == action) {
            grant.actions.remove(pos);
        } else {
            grant.actions.push(action);
        }
        if grant.actions.is_empty() {
            cred.grants.retain(|g| g.dut_id != dut_id);
        }
    } else {
        cred.grants.push(DutGrant {
            dut_id: dut_id.to_owned(),
            actions: vec![action],
        });
    }
}

fn a2a_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let a2a = w.settings.a2a.clone().unwrap_or_default();
    let name_val = w.settings_input_value(In::A2aName);
    let port_val = w.settings_input_value(In::A2aPort);
    let name_field =
        w.settings_text_field(In::A2aName, &name_val, "Duthub Agent", false, p, window, cx);
    let port_field = w.settings_text_field(In::A2aPort, &port_val, "8790", true, p, window, cx);

    let mut body = div().flex().flex_col();
    let enabled_duts: Vec<(String, u16)> = w
        .duts
        .iter()
        .filter(|d| d.a2a.enabled)
        .map(|d| (d.name.clone(), d.a2a.port))
        .collect();
    if enabled_duts.is_empty() {
        body = body.child(subtle(i18n::label("a2aNoDutEndpoints"), p));
    } else {
        for (name, port) in enabled_duts {
            body = body.child(subtle(&format!("{name} · :{port}"), p));
        }
    }

    body = body
        .child(
            div()
                .mt(px(10.))
                .text_size(px(12.5))
                .text_color(p.text)
                .child(i18n::label("a2aGlobalDeprecated")),
        )
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(14.))
                .mt(px(8.))
                .child(field(i18n::label("a2aAgentName"), name_field, None, p))
                .child(field(i18n::label("a2aPort"), port_field, None, p)),
        )
        .child(
            div().flex().items_center().gap(px(8.)).pt(px(6.)).child(
                btn(
                    "a2a-save",
                    i18n::label("saveConfig"),
                    BtnVariant::TinyPrimary,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    let name = this.settings_input_value(In::A2aName).trim().to_owned();
                    let port = this
                        .settings_input_value(In::A2aPort)
                        .trim()
                        .parse::<u16>()
                        .unwrap_or(8790);
                    let mut next = this.settings.clone();
                    let cfg = next.a2a.get_or_insert_with(A2aConfig::default);
                    if !name.is_empty() {
                        cfg.agent_name = name;
                    }
                    if port > 0 {
                        cfg.port = port;
                    }
                    this.persist_settings(next);
                    this.form.drafts.remove(&In::A2aName);
                    this.form.drafts.remove(&In::A2aPort);
                    this.status_toast = Some(i18n::label("saved").to_owned());
                    cx.notify();
                })),
            ),
        );

    let add_peer = btn(
        "a2a-add-peer",
        i18n::label("addServer"),
        BtnVariant::Tiny,
        p,
    )
    .on_click(cx.listener(move |_this, _, window, cx| {
        let name_s = cx.new(|cx| InputState::new(window, cx).placeholder("Peer Agent"));
        let url_s = cx.new(|cx| {
            InputState::new(window, cx).placeholder("http://127.0.0.1:8790/.well-known/agent.json")
        });
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let v = view.clone();
            let ns = name_s.clone();
            let us = url_s.clone();
            dialog.width(px(440.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(i18n::label("peerAgents")),
                    )
                    .child(field(
                        i18n::label("peerName"),
                        Input::new(&ns).w_full(),
                        None,
                        p,
                    ))
                    .child(field(
                        i18n::label("peerCardUrl"),
                        Input::new(&us).w_full(),
                        None,
                        p,
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .pt(px(4.))
                            .child(
                                Button::new("peer-dlg-cancel")
                                    .label(i18n::label("cancel"))
                                    .on_click(|_, w, c| w.close_dialog(c)),
                            )
                            .child(
                                Button::new("peer-dlg-save")
                                    .primary()
                                    .label(i18n::label("save"))
                                    .on_click(move |_, w, c| {
                                        let name = ns.read(c).value().trim().to_owned();
                                        let url = us.read(c).value().trim().to_owned();
                                        w.close_dialog(c);
                                        let _ = v.update(c, |this, c| {
                                            if !name.is_empty() && !url.is_empty() {
                                                let mut next = this.settings.clone();
                                                let cfg =
                                                    next.a2a.get_or_insert_with(A2aConfig::default);
                                                cfg.peers.push(A2aPeer {
                                                    id: format!(
                                                        "peer-{}",
                                                        &uuid::Uuid::new_v4().simple().to_string()
                                                            [..6]
                                                    ),
                                                    name,
                                                    card_url: url,
                                                });
                                                this.persist_settings(next);
                                            }
                                            c.notify();
                                        });
                                    }),
                            ),
                    ),
            )
        });
    }));

    body = body.child(
        div()
            .border_t_1()
            .border_color(p.line)
            .mt(px(14.))
            .pt(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight(600.0))
                            .text_color(p.text)
                            .child(i18n::label("peerAgents")),
                    )
                    .child(add_peer),
            ),
    );

    for (index, peer) in a2a.peers.iter().enumerate() {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .py(px(8.))
                .border_b_1()
                .border_color(p.line)
                .child(
                    div()
                        .font_weight(FontWeight(600.0))
                        .text_size(px(12.))
                        .text_color(p.text)
                        .child(SharedString::from(peer.name.clone())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.))
                        .font_family(MONO_FONT)
                        .text_color(p.muted)
                        .overflow_hidden()
                        .child(SharedString::from(peer.card_url.clone())),
                )
                .child(
                    icon_btn(SharedString::from(format!("peer-del-{index}")), "trash", p).on_click(
                        cx.listener(move |this, _, _, cx| {
                            let mut next = this.settings.clone();
                            if let Some(cfg) = next.a2a.as_mut()
                                && index < cfg.peers.len()
                            {
                                cfg.peers.remove(index);
                                this.persist_settings(next);
                            }
                            cx.notify();
                        }),
                    ),
                ),
        );
    }

    settings_panel(
        "network",
        i18n::label("agentCollaboration"),
        Some("A2A 1.0 · Agent Card"),
        body,
        p,
    )
}

fn global_alerts_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let suppressed = w.settings.alerts.suppressed_sources.clone();
    let available: Vec<AlertSource> = AlertSource::all()
        .iter()
        .copied()
        .filter(|src| !suppressed.iter().any(|k| k == src.key()))
        .collect();

    let add_ctrl: gpui_kit::AnyElement = if available.is_empty() {
        subtle(i18n::label("allSourcesSuppressed"), p).into_any_element()
    } else {
        let options: Vec<(String, usize)> = available
            .iter()
            .enumerate()
            .map(|(i, s)| (i18n::label(alert_source_label_key(*s)).to_owned(), i))
            .collect();
        div()
            .w(px(214.))
            .child(w.settings_select_field(
                "global-add-suppressed-source",
                i18n::label("addSuppressedSource").to_owned(),
                options,
                None,
                std::sync::Arc::new(move |this, idx, _, cx| {
                    if let Some(src) = available.get(idx).copied() {
                        this.suppress_alert_source_globally(src);
                        cx.notify();
                    }
                }),
                p,
                cx,
            ))
            .into_any_element()
    };

    let mut body = div().flex().flex_col().gap(px(8.)).child(setting_row(
        i18n::label("suppressedSourcesTitle"),
        "",
        add_ctrl,
        p,
    ));

    if suppressed.is_empty() {
        body = body.child(subtle(i18n::label("noSuppressedSources"), p));
    } else {
        let mut chips = div().flex().flex_wrap().items_center().gap(px(6.));
        for key in suppressed {
            let label = AlertSource::from_key(&key).map_or_else(
                || key.clone(),
                |src| i18n::label(alert_source_label_key(src)).to_owned(),
            );
            let remove_key = key.clone();
            chips = chips.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .pl(px(9.))
                    .pr(px(5.))
                    .py(px(3.))
                    .rounded(px(7.))
                    .bg(p.raised)
                    .border_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(p.text)
                            .child(SharedString::from(label)),
                    )
                    .child(
                        icon_btn(format!("global-unsuppress-{key}"), "x", p)
                            .w(px(20.))
                            .h(px(20.))
                            .tooltip(i18n::label("removeSuppressedSource"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(src) = AlertSource::from_key(&remove_key) {
                                    this.unsuppress_alert_source_globally(src);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        body = body.child(chips);
    }

    settings_panel("alert", i18n::label("alertsTitle"), None, body, p)
}

fn config_files_panel(
    w: &mut Workbench,
    p: &'static Palette,
    _window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let import_btn = btn("cfg-import-btn", i18n::label("import"), BtnVariant::Tiny, p).on_click(
        cx.listener(move |this, _, window, cx| {
            let initial = this.core.config_export().unwrap_or_default();
            this.settings_ui.import_json_draft.clone_from(&initial);
            let state = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .rows(12)
                    .default_value(initial)
            });
            let view = cx.entity().downgrade();
            let s_read = state.clone();
            window.open_dialog(cx, move |dialog, _, _| {
                let v = view.clone();
                let st = s_read.clone();
                dialog.width(px(560.)).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("settings.json Import"),
                        )
                        .child(Textarea::new(&st).w_full())
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    Button::new("cfg-import-cancel")
                                        .label(i18n::label("cancel"))
                                        .on_click(|_, w, c| w.close_dialog(c)),
                                )
                                .child(
                                    Button::new("cfg-import-apply")
                                        .primary()
                                        .label(i18n::label("import"))
                                        .on_click(move |_, w, c| {
                                            let json_text = st.read(c).value().to_string();
                                            w.close_dialog(c);
                                            let _ = v.update(c, |this, c| {
                                                match this.core.config_import(&json_text) {
                                                    Ok(()) => {
                                                        this.refresh_config();
                                                        this.sync_brand_theme(c);
                                                        this.refresh_mcp();
                                                        this.status_toast = Some(
                                                            "Imported settings.json".to_owned(),
                                                        );
                                                    }
                                                    Err(err) => {
                                                        this.status_toast =
                                                            Some(format!("Import failed: {err}"));
                                                    }
                                                }
                                                c.notify();
                                            });
                                        }),
                                ),
                        ),
                )
            });
        }),
    );

    let export_btn = btn("cfg-export-btn", i18n::label("export"), BtnVariant::Tiny, p).on_click(
        cx.listener(|this, _, _, cx| {
            match this.core.config_export() {
                Ok(json) => {
                    copy_text(cx, &json);
                    this.status_toast = Some("Copied settings.json export to clipboard".to_owned());
                }
                Err(err) => {
                    this.status_toast = Some(format!("Export failed: {err}"));
                }
            }
            cx.notify();
        }),
    );

    let body = div()
        .child(subtle(&w.core.local_config_dir().display().to_string(), p))
        .child(setting_row(
            "settings.json",
            i18n::label("personalSettings"),
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(import_btn)
                .child(export_btn),
            p,
        ));
    settings_panel("code", i18n::label("configFiles"), None, body, p)
}

impl Workbench {
    pub(crate) fn save_agent_access_listen(&mut self) {
        let raw_port = self.settings_input_value(In::AgentAccessPort);
        let Ok(port @ 1..=u16::MAX) = raw_port.trim().parse::<u16>() else {
            self.status_toast = Some(i18n::label("mcpListenerInvalidPort").to_owned());
            return;
        };
        if port != self.settings.agent_access.http_port
            && (crate::workbench::mcp_port_configured(&self.settings, &self.duts, port, None)
                || !self.mcp_port_is_free(port, !self.settings.agent_access.lan_access))
        {
            self.status_toast = Some(i18n::label("mcpListenerPortInUse").to_owned());
            return;
        }
        let raw_ttl = self.settings_input_value(In::AgentAccessTtl);
        let Ok(ttl) = raw_ttl.trim().parse::<u32>() else {
            self.status_toast = Some(i18n::label("mcpInvalidLeaseTtl").to_owned());
            return;
        };
        if ttl < 5 {
            self.status_toast = Some(i18n::label("mcpInvalidLeaseTtl").to_owned());
            return;
        }
        let mut next = self.settings.clone();
        next.agent_access.http_port = port;
        next.agent_access.lease_ttl_secs = ttl;
        self.persist_settings(next);
        self.form.drafts.remove(&In::AgentAccessPort);
        self.form.drafts.remove(&In::AgentAccessTtl);
        self.form.reset_field(In::AgentAccessPort);
        self.form.reset_field(In::AgentAccessTtl);
        self.refresh_mcp();
        self.status_toast = Some(i18n::label("agentAccessSaved").to_owned());
    }

    pub(crate) fn create_agent_credential(&mut self, cx: &mut Context<Self>) {
        let name = self
            .settings_input_value(In::AgentAccessCredName)
            .trim()
            .to_owned();
        let agent_name = if name.is_empty() {
            format!("Agent {}", self.settings.agent_access.agents.len() + 1)
        } else {
            name
        };
        let cred = AgentCredential {
            id: format!("cred-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            listener_id: self.settings_ui.agent_credential_listener.clone(),
            agent_name,
            token: String::new(),
            enabled: true,
            grants: Vec::new(),
        };
        match self.core.mcp_credential_upsert(&cred) {
            Ok(tok) => {
                if !tok.is_empty() {
                    copy_text(cx, &tok);
                }
                self.form.drafts.remove(&In::AgentAccessCredName);
                self.form.reset_field(In::AgentAccessCredName);
                self.refresh_config();
                self.refresh_mcp();
                self.status_toast = Some(i18n::label("tokenCopied").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Credential create failed: {err}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_cred() -> AgentCredential {
        AgentCredential {
            id: "cred-test".into(),
            listener_id: None,
            agent_name: "Default".into(),
            token: String::new(),
            enabled: true,
            grants: Vec::new(),
        }
    }

    #[test]
    fn toggle_dut_all_grants_fills_partial_then_clears() {
        let mut cred = empty_cred();
        toggle_grant_action(&mut cred, "dut-1", DutAction::Read);
        assert!(!all_actions_granted(&cred, "dut-1"));

        toggle_dut_all_grants(&mut cred, "dut-1");
        assert!(all_actions_granted(&cred, "dut-1"));
        assert_eq!(cred.grants[0].actions.len(), GRANT_ACTIONS.len());

        toggle_dut_all_grants(&mut cred, "dut-1");
        assert!(!all_actions_granted(&cred, "dut-1"));
        assert_eq!(cred.grants, Vec::new());
    }

    #[test]
    fn toggle_all_duts_grants_fills_and_clears_listed_duts_only() {
        let mut cred = empty_cred();
        toggle_dut_all_grants(&mut cred, "dut-other");
        toggle_grant_action(&mut cred, "dut-a", DutAction::Read);

        let listed = vec!["dut-a".to_owned(), "dut-b".to_owned()];
        toggle_all_duts_grants(&mut cred, &listed);
        assert!(all_actions_granted(&cred, "dut-a"));
        assert!(all_actions_granted(&cred, "dut-b"));
        assert!(all_actions_granted(&cred, "dut-other"));

        toggle_all_duts_grants(&mut cred, &listed);
        assert!(!all_actions_granted(&cred, "dut-a"));
        assert!(!all_actions_granted(&cred, "dut-b"));
        assert!(all_actions_granted(&cred, "dut-other"));
    }
}
