//! General Settings page matching `legacy`:
//! Appearance & language, terminal font, workspace dir & storage quota, quick commands CRUD,
//! MCP Access (LAN `0.0.0.0` + real server LAN IP, Bearer credential grant matrix, `.mcp.json` &
//! `SKILL.md` export), A2A global & peer management, Global Alerts suppression, and Config Import/Export.

use duthub_core::alerts::AlertSource;
use duthub_core::domain::ROOT_DOMAIN_ID;
use duthub_core::model::{A2aConfig, A2aPeer, QuickCommand};
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, FontWeight, IntoElement, ParentElement, SharedString, Styled, Window,
    div, px,
};

use crate::components::{
    BtnVariant, btn, copy_text, field, icon_btn, panel_head, pill, subtle, toggle,
};
use crate::i18n::{self, Lang};
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::mcp_endpoint::{
    McpDisplayTarget, McpPickerScope, available_interfaces, build_mcp_client_snippet,
    render_mcp_target_picker, resolve_effective_target,
};
use super::{
    alert_source_label_key, detected_lan_ip, setting_row, settings_panel,
    settings_panel_with_header,
};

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
                            if next.commands.try_remove(index).is_some() {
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
        .child(mcp_domains_summary_panel(w, p, cx))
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
    let port_field =
        w.settings_text_field(In::AgentAccessPort, &port_val, "8797", true, p, window, cx);
    let ttl_field = w.settings_text_field(In::AgentAccessTtl, &ttl_val, "120", true, p, window, cx);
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
        );

    let skill_btn = btn("settings-mcp-export-skill", "SKILL.md", BtnVariant::Tiny, p).on_click(
        cx.listener(|this, _, _, cx| {
            if let Ok(md) = this.core.mcp_export_skill(None, None) {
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

fn mcp_domains_summary_panel(
    w: &mut Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    if !w.settings_ui.domains_loaded && !w.settings_ui.domains_loading {
        w.spawn_refresh_domains(cx);
    }
    let domains = w.settings_ui.domains_cache.clone();
    let expanded = w.settings_ui.expanded_domain_mcp_config.clone();
    let interfaces = available_interfaces(w);
    let remote_target = w.core.target();
    let is_remote = remote_target.address.is_some();
    let (stdio_cmd, stdio_cfg_dir) = w.resolved_stdio_command();

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(subtle(i18n::label("mcpDomainsSummaryHint"), p));

    for dom in domains.iter().filter(|d| !d.is_isolated) {
        let dom_id = dom.id.clone();
        let dom_title = if dom.is_root {
            i18n::label("rootDomainName").to_owned()
        } else {
            dom.name.clone()
        };
        let is_expanded = expanded.as_deref() == Some(dom.id.as_str());
        let network_enabled = if dom.is_root {
            w.settings.agent_access.lan_access && w.settings.agent_access.enabled
        } else {
            w.settings.agent_access.lan_access && !dom.mcp.loopback_only
        };
        let effective_target = resolve_effective_target(
            w.settings_ui.domain_mcp_targets.get(&dom.id),
            network_enabled,
            is_remote,
            remote_target.address.as_deref(),
            &interfaces,
        );
        let export_dto = (is_expanded && !matches!(effective_target, McpDisplayTarget::Stdio))
            .then(|| w.ensure_domain_mcp_export_cached(&dom.id))
            .flatten();
        let picker = render_mcp_target_picker(
            w,
            &format!("mcp-sum-ip-picker-{}", dom.id),
            McpPickerScope::Domain(&dom.id),
            &effective_target,
            dom.mcp.port,
            network_enabled,
            &interfaces,
            p,
            cx,
        );
        let copy_target = effective_target.clone();
        let copy_port = dom.mcp.port;
        let copy_stdio_cmd = stdio_cmd.clone();
        let copy_stdio_cfg_dir = stdio_cfg_dir.clone();
        let cred_id = dom.mcp.credential_id.clone();
        let export_id = dom.id.clone();
        let open_id = dom.id.clone();

        let mut card = div()
            .p(px(10.))
            .rounded(px(6.))
            .bg(p.bg)
            .border_1()
            .border_color(p.line)
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(dom_title),
                            )
                            .child(pill(
                                if dom.mcp.running {
                                    "running"
                                } else {
                                    "stopped"
                                },
                                p,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .when_some(cred_id, |d, cid| {
                                let clear_id = dom.id.clone();
                                d.child(
                                    btn(
                                        format!("mcp-sum-rotate-{dom_id}"),
                                        i18n::label("domainMcpRotateToken"),
                                        BtnVariant::Tiny,
                                        p,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            match this.core.mcp_credential_rotate(&cid) {
                                                Ok(tok) => {
                                                    this.settings_ui
                                                        .domain_mcp_export_cache
                                                        .remove(&clear_id);
                                                    copy_text(cx, &tok);
                                                    this.status_toast = Some(
                                                        i18n::label("domainMcpTokenRotated")
                                                            .to_owned(),
                                                    );
                                                    this.refresh_config();
                                                    this.spawn_refresh_domains(cx);
                                                    this.refresh_mcp();
                                                }
                                                Err(err) => {
                                                    this.status_toast = Some(i18n::message(
                                                        "domainOpFailed",
                                                        &[("error", &err.to_string())],
                                                    ));
                                                }
                                            }
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child(
                                btn(
                                    format!("mcp-sum-export-{dom_id}"),
                                    i18n::label("domainMcpExportConfig"),
                                    BtnVariant::Tiny,
                                    p,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        let expanding = !is_expanded;
                                        this.settings_ui.expanded_domain_mcp_config =
                                            expanding.then(|| export_id.clone());
                                        if expanding {
                                            let token =
                                                if matches!(copy_target, McpDisplayTarget::Stdio) {
                                                    Some(String::new())
                                                } else {
                                                    this.ensure_domain_mcp_export_cached(&export_id)
                                                        .map(|dto| dto.token)
                                                };
                                            if let Some(tok) = token {
                                                let text = build_mcp_client_snippet(
                                                    McpPickerScope::Domain(&export_id),
                                                    &copy_target,
                                                    copy_port,
                                                    &tok,
                                                    &copy_stdio_cmd,
                                                    copy_stdio_cfg_dir.as_deref(),
                                                );
                                                copy_text(cx, &text);
                                                this.status_toast = Some(
                                                    i18n::label("domainMcpConfigCopied").to_owned(),
                                                );
                                            }
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .when(dom_id != ROOT_DOMAIN_ID, |d| {
                                d.child(
                                    btn(
                                        format!("mcp-sum-open-{dom_id}"),
                                        i18n::label("mcpOpenDomainsPage"),
                                        BtnVariant::Tiny,
                                        p,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.select_domain(&open_id, cx);
                                            this.settings_overlay = Some(
                                                crate::settings_overlay::SettingsPage::Domains,
                                            );
                                            cx.notify();
                                        },
                                    )),
                                )
                            }),
                    ),
            )
            .child(picker);
        let preview_token = if is_expanded {
            if matches!(effective_target, McpDisplayTarget::Stdio) {
                Some(String::new())
            } else {
                export_dto.as_ref().map(|dto| dto.token.clone())
            }
        } else {
            None
        };
        if let Some(tok) = preview_token {
            let preview = build_mcp_client_snippet(
                McpPickerScope::Domain(&dom.id),
                &effective_target,
                dom.mcp.port,
                &tok,
                &stdio_cmd,
                stdio_cfg_dir.as_deref(),
            );
            card = card.child(
                div()
                    .p(px(8.))
                    .rounded(px(5.))
                    .bg(p.term)
                    .font_family(MONO_FONT)
                    .text_size(px(11.))
                    .text_color(p.term_fg)
                    .child(preview),
            );
        }
        body = body.child(card);
    }

    let header = panel_head("layers", i18n::label("mcpDomainsSummaryTitle"), p).child(
        btn(
            "mcp-open-domains-btn",
            i18n::label("mcpOpenDomainsPage"),
            BtnVariant::TinyPrimary,
            p,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.open_settings_page(crate::settings_overlay::SettingsPage::Domains);
            this.spawn_refresh_domains(cx);
            cx.notify();
        })),
    );
    settings_panel_with_header(header, body, p)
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
                                && cfg.peers.try_remove(index).is_some()
                            {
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
}
