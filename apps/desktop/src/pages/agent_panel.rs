//! Panel #6 in Connection Management: per-DUT Agent runtime selector, session controls,
//! and real Windows MXC OS Sandbox status badge & trust proof (`core.sandbox_status()`).

use duthub_core::agent_config::{AgentDefinition, AgentKind};
use duthub_core::model::{ModelProvider, ProviderModel};
use duthub_core::{Provider, model_provider_credential_id};
use duthub_proto::dto::SandboxStatusDto;
use gpui_kit::component::Disableable;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::components::{BtnVariant, btn, field, icon_btn, panel_head, pill, subtle, toggle};
use crate::i18n;
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::{ConnectionPanel, setting_row, settings_panel, settings_panel_with_header};

/// Render Panel #6 (`Agent runtime and session`) inside Connection Management.
pub fn connection_agent_panel(
    w: &mut Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let domain_id = dut
        .domain_id
        .clone()
        .unwrap_or_else(|| duthub_core::domain::ROOT_DOMAIN_ID.to_owned());
    if domain_id == duthub_core::domain::ISOLATED_DOMAIN_ID {
        let header = ConnectionPanel::new(
            "agentSessionTitle",
            "spark",
            i18n::label("agentSessionTitle"),
        );
        return header.render(
            w,
            Some(
                div().child(
                    div()
                        .id("dut-agent-isolated-hint")
                        .test_support()
                        .child(subtle(i18n::label("dutAgentIsolatedHint"), p)),
                ),
            ),
            p,
            cx,
        );
    }
    let domain_label = w
        .settings_ui
        .domains_cache
        .iter()
        .find(|d| d.id == domain_id)
        .map_or_else(
            || {
                if domain_id == duthub_core::domain::ROOT_DOMAIN_ID {
                    i18n::label("rootDomainName").to_owned()
                } else {
                    domain_id.clone()
                }
            },
            |d| {
                if d.is_root {
                    i18n::label("rootDomainName").to_owned()
                } else if d.is_isolated {
                    i18n::label("isolatedDomainName").to_owned()
                } else {
                    d.name.clone()
                }
            },
        );
    let toggle_dom = domain_id.clone();
    let enabled = w.conn.bindings.is_domain_enabled(&domain_id);
    let header = ConnectionPanel::new(
        "agentSessionTitle",
        "spark",
        i18n::label("agentSessionTitle"),
    )
    .control(
        toggle("toggle-agent-session-details", enabled, p).on_click(cx.listener(
            move |this, checked: &bool, _, cx| {
                this.conn.bindings.set_domain_enabled(&toggle_dom, *checked);
                if this.is_live() {
                    if let Err(err) = this.core.config_save_bindings(
                        &this.conn.bindings,
                        Some(this.conn.bindings_revision),
                    ) {
                        this.status_toast = Some(format!("Save bindings failed: {err}"));
                    }
                    this.refresh_config();
                }
                cx.notify();
            },
        )),
    );
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let agent_id = w.conn.bindings.agent_id_for_domain(&domain_id);
    let agents = &w.conn.agents.agents;
    let selected_idx = agents.iter().position(|a| a.id == agent_id);
    let selected_label = selected_idx.map_or_else(|| agent_id.clone(), |i| agents[i].name.clone());
    let agent_ids: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
    let options: Vec<(String, usize)> = agents
        .iter()
        .enumerate()
        .map(|(i, a)| (a.name.clone(), i))
        .collect();
    let bind_dom = domain_id.clone();

    let agent_select = w.conn_select_field(
        "dut-agent-select",
        selected_label,
        options,
        selected_idx,
        std::sync::Arc::new(move |this, idx, _, cx| {
            if let Some(chosen) = agent_ids.get(idx) {
                this.conn.bindings.set_domain_agent_id(&bind_dom, chosen);
                if this.is_live() {
                    if let Err(err) = this.core.config_save_bindings(
                        &this.conn.bindings,
                        Some(this.conn.bindings_revision),
                    ) {
                        this.status_toast = Some(format!("Save bindings failed: {err}"));
                    }
                    this.refresh_config();
                }
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let session_info = w
        .agent_sessions
        .iter()
        .find(|s| s.domain_id == domain_id)
        .map(|s| s.status.clone());
    let running = session_info
        .as_deref()
        .is_some_and(|st| !st.eq_ignore_ascii_case("stopped"));

    let (status_text, status_color) = match session_info.as_deref() {
        Some("ready") => (i18n::label("agentStatusReady").to_owned(), p.prompt),
        Some("busy") => (i18n::label("agentStatusBusy").to_owned(), p.accent),
        Some("starting") => (i18n::label("agentStatusStarting").to_owned(), p.blue),
        Some("stopped") | None => (i18n::label("agentStatusStopped").to_owned(), p.muted),
        Some(other) => (other.to_owned(), p.warn),
    };

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(subtle(
            &i18n::message("domainAgentOwner", &[("domain", &domain_label)]),
            p,
        ))
        .child(setting_row(
            i18n::label("agent"),
            "",
            div().w(px(210.)).child(agent_select),
            p,
        ));

    // Session status & Start/Stop/Cancel controls (owned by domain)
    let start_dut = domain_id.clone();
    let stop_dut = domain_id.clone();
    let cancel_dut = domain_id;
    let action_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.))
        .child(div().size(px(6.)).rounded_full().bg(status_color))
        .child(
            div()
                .text_size(px(12.))
                .text_color(status_color)
                .child(SharedString::from(status_text)),
        )
        .child(div().flex_1())
        .child(if running {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(
                    btn(
                        "agent-session-cancel",
                        i18n::label("cancel"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(err) = this.core.agent_cancel(&cancel_dut) {
                            this.status_toast = Some(format!("Cancel agent failed: {err}"));
                        }
                        this.refresh_agent();
                        cx.notify();
                    })),
                )
                .child(
                    btn(
                        "agent-session-stop",
                        i18n::label("agentSessionStop"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(err) = this.core.agent_session_stop(&stop_dut) {
                            this.status_toast = Some(format!("Stop agent failed: {err}"));
                        }
                        this.refresh_agent();
                        cx.notify();
                    })),
                )
        } else {
            div().child(
                btn(
                    "agent-session-start",
                    i18n::label("agentSessionStart"),
                    BtnVariant::Primary,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Err(err) = this.core.agent_session_start(&start_dut) {
                        this.status_toast = Some(err.to_string());
                    }
                    this.refresh_agent();
                    cx.notify();
                })),
            )
        });
    body = body.child(action_row);

    // Real Windows MXC OS Sandbox badge & trust proof (`core.sandbox_status()`)
    if let Some(sandbox) = w.cached_sandbox_status(cx) {
        let badge_text = format_sandbox_status(&sandbox);
        let tier_label = sandbox.tier.as_deref().unwrap_or(sandbox.backend.as_str());
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .pt(px(4.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(pill(&format!("OS Sandbox: {tier_label}"), p))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(if sandbox.supported { p.prompt } else { p.warn })
                                .child(SharedString::from(badge_text)),
                        ),
                )
                .when_some(sandbox.reason.filter(|r| !r.is_empty()), |el, reason| {
                    el.child(subtle(&reason, p))
                }),
        );
    }

    header.render(w, Some(body), p, cx)
}

#[must_use]
pub fn format_sandbox_status(status: &SandboxStatusDto) -> String {
    if status.supported {
        let mut caps = Vec::new();
        if status.read_deny {
            caps.push(i18n::label("agentSandboxCapFs"));
        }
        if status.host_loopback {
            caps.push(i18n::label("agentSandboxCapNet"));
        }
        if status.ui_isolation {
            caps.push(i18n::label("agentSandboxCapUi"));
        }
        if status.capture_denials {
            caps.push(i18n::label("agentSandboxCapCapture"));
        }
        i18n::message(
            "agentSandboxReady",
            &[("backend", &status.backend), ("caps", &caps.join(" · "))],
        )
    } else {
        let reason = status
            .reason
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .unwrap_or("unavailable");
        i18n::message(
            "agentSandboxUnavailable",
            &[("backend", &status.backend), ("reason", reason)],
        )
    }
}

/// Full Settings -> Agent & Providers page:
/// Windows MXC OS Sandbox badge, Agent Registry CRUD + `agent_probe` + env keyring editor,
/// and LLM Provider Catalog (`provider_key_set`/`delete`, `provider_test`, active model).
pub fn render_agent_settings(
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
        .pb(px(22.))
        .child(
            div().pb(px(8.)).child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight(650.0))
                    .text_color(p.text)
                    .child(i18n::label("agent")),
            ),
        )
        .child(sandbox_proof_panel(w, p, cx))
        .child(agent_registry_panel(w, p, window, cx))
        .child(providers_panel(w, p, window, cx))
}

fn sandbox_proof_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let body = if let Some(sandbox) = w.cached_sandbox_status(cx) {
        let tier = sandbox
            .tier
            .as_deref()
            .unwrap_or(sandbox.backend.as_str())
            .to_owned();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(pill(&format!("OS Sandbox: {tier}"), p))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if sandbox.supported { p.prompt } else { p.warn })
                            .child(SharedString::from(format_sandbox_status(&sandbox))),
                    ),
            )
            .when_some(
                sandbox.reason.filter(|r| !r.trim().is_empty()),
                |el, reason| el.child(subtle(&reason, p)),
            )
    } else {
        subtle("Checking daemon OS sandbox capabilities...", p)
    };
    settings_panel("shield", "Windows MXC OS Sandbox", Some("mxc-sdk"), body, p)
}

fn agent_registry_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let agents = w.conn.agents.agents.clone();
    let selected = w
        .settings_ui
        .agent_reg_selected
        .min(agents.len().saturating_sub(1));

    let mut body = div().flex().flex_col().gap(px(8.));
    for (idx, agent) in agents.iter().enumerate() {
        let active = idx == selected;
        let id = agent.id.clone();
        body = body.child(
            div()
                .id(SharedString::from(format!("agent-reg-row-{id}")))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(if active { p.accent } else { p.border })
                .bg(if active { p.hover } else { p.bg })
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(8.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_ui.agent_reg_selected = idx;
                    this.settings_ui.agent_reg_edit = None;
                    this.settings_ui.agent_probe_result = None;
                    this.form.drafts.remove(&In::AgentRegName);
                    this.form.drafts.remove(&In::AgentRegProgram);
                    this.form.drafts.remove(&In::AgentRegArgs);
                    this.form.drafts.remove(&In::AgentRegEnvKeys);
                    cx.notify();
                }))
                .child(pill(agent.kind.label(), p))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.5))
                        .text_color(p.text)
                        .child(SharedString::from(format!(
                            "{} ({})",
                            agent.name,
                            agent.program.as_deref().unwrap_or("builtin")
                        ))),
                )
                .child(
                    Switch::new(SharedString::from(format!("agent-reg-en-{id}")))
                        .checked(agent.enabled)
                        .on_click(cx.listener({
                            let aid = id.clone();
                            move |this, checked: &bool, _, cx| {
                                if let Some(entry) =
                                    this.conn.agents.agents.iter_mut().find(|a| a.id == aid)
                                {
                                    entry.enabled = *checked;
                                    let _ = this.core.config_save_agents(
                                        &this.conn.agents,
                                        Some(this.conn.agents_revision),
                                    );
                                    this.refresh_config();
                                }
                                cx.notify();
                            }
                        })),
                )
                .child(
                    icon_btn(
                        SharedString::from(format!("agent-reg-del-{id}")),
                        "trash",
                        p,
                    )
                    .disabled(agents.len() <= 1)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.conn.agents.agents.len() > 1 {
                            this.conn.agents.agents.retain(|a| a.id != id);
                            this.settings_ui.agent_reg_selected = 0;
                            let _ = this.core.config_save_agents(
                                &this.conn.agents,
                                Some(this.conn.agents_revision),
                            );
                            this.refresh_config();
                        }
                        cx.notify();
                    })),
                ),
        );
    }

    if let Some(current) = w
        .settings_ui
        .agent_reg_edit
        .as_ref()
        .or_else(|| agents.get(selected))
        .cloned()
    {
        let name_val = w.settings_input_value(In::AgentRegName);
        let prog_val = w.settings_input_value(In::AgentRegProgram);
        let args_val = w.settings_input_value(In::AgentRegArgs);
        let keys_val = w.settings_input_value(In::AgentRegEnvKeys);

        let name_in = w.settings_text_field(
            In::AgentRegName,
            &name_val,
            "My ACP Agent",
            false,
            p,
            window,
            cx,
        );
        let prog_in = w.settings_text_field(
            In::AgentRegProgram,
            &prog_val,
            "goose / C:\\...\\agent.exe",
            true,
            p,
            window,
            cx,
        );
        let args_in =
            w.settings_text_field(In::AgentRegArgs, &args_val, "acp", true, p, window, cx);
        let env_in = w.settings_text_field(
            In::AgentRegEnvKeys,
            &keys_val,
            "API_KEY, CUSTOM_FLAG",
            true,
            p,
            window,
            cx,
        );

        let is_goose = current.id == "goose" || prog_val.to_ascii_lowercase().contains("goose");
        let agent_id = current.id.clone();

        body = body.child(
            div()
                .mt(px(4.))
                .p(px(12.))
                .rounded(px(8.))
                .bg(p.surface)
                .border_1()
                .border_color(p.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(field(i18n::label("agentRegNameLabel"), name_in, None, p))
                .child(field(i18n::label("agentRegProgramLabel"), prog_in, None, p))
                .child(field(i18n::label("agentRegArgsLabel"), args_in, None, p))
                .child(field(i18n::label("agentRegEnvKeysLabel"), env_in, None, p))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            btn(
                                "agent-probe-btn",
                                i18n::label("testAction"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let prog = this.settings_input_value(In::AgentRegProgram);
                                    match this.core.agent_probe(prog.trim(), is_goose) {
                                        Ok((ver, sha)) => {
                                            let short = &sha[..sha.len().min(12)];
                                            this.settings_ui.agent_probe_result =
                                                Some((true, format!("{ver} · sha256:{short}")));
                                        }
                                        Err(err) => {
                                            this.settings_ui.agent_probe_result =
                                                Some((false, err.to_string()));
                                        }
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            btn(
                                "agent-reg-save-btn",
                                i18n::label("save"),
                                BtnVariant::TinyPrimary,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.save_selected_agent_reg();
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .when_some(w.settings_ui.agent_probe_result.clone(), |el, (ok, msg)| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .font_family(MONO_FONT)
                            .text_color(if ok { p.accent } else { p.red })
                            .child(SharedString::from(msg)),
                    )
                })
                .child(agent_env_keyring_row(
                    w,
                    &agent_id,
                    &current.env_keys,
                    p,
                    window,
                    cx,
                )),
        );
    }

    let add = btn(
        "agent-reg-add",
        i18n::label("addAction"),
        BtnVariant::Tiny,
        p,
    )
    .on_click(cx.listener(|this, _, _, cx| {
        let new_agent = AgentDefinition {
            id: format!("agent-{}", &uuid::Uuid::new_v4().simple().to_string()[..6]),
            name: format!("Agent {}", this.conn.agents.agents.len() + 1),
            kind: AgentKind::Acp,
            program: None,
            args: vec!["acp".to_owned()],
            env_keys: Vec::new(),
            cli_profile: None,
            enabled: true,
            auth_mode: "inherit".to_owned(),
            trust_level: "os_sandboxed".to_owned(),
            expected_sha256: None,
        };
        this.conn.agents.agents.push(new_agent);
        this.settings_ui.agent_reg_selected = this.conn.agents.agents.len() - 1;
        let _ = this
            .core
            .config_save_agents(&this.conn.agents, Some(this.conn.agents_revision));
        this.refresh_config();
        cx.notify();
    }));

    let header = panel_head("spark", i18n::label("agentRegistryTitle"), p)
        .child(div().flex_none().child(add));
    settings_panel_with_header(header, body, p)
}

fn agent_env_keyring_row(
    w: &mut Workbench,
    agent_id: &str,
    env_keys: &[String],
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut block = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .pt(px(6.))
        .border_t_1()
        .border_color(p.line)
        .child(subtle(i18n::label("agentEnvValueTitle"), p));

    if env_keys.is_empty() {
        return block.child(subtle(i18n::label("agentEnvKeysFirst"), p));
    }

    let selected = w
        .settings_ui
        .agent_env_selected
        .clone()
        .filter(|k| env_keys.contains(k))
        .unwrap_or_else(|| env_keys[0].clone());
    let sel_idx = env_keys.iter().position(|k| k == &selected).unwrap_or(0);
    let keys_copy = env_keys.to_vec();
    let key_select = w.settings_select_field(
        "agent-env-key-select",
        selected.clone(),
        env_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect(),
        Some(sel_idx),
        std::sync::Arc::new(move |this, idx, _, cx| {
            if let Some(k) = keys_copy.get(idx) {
                this.settings_ui.agent_env_selected = Some(k.clone());
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let env_val_field = w.settings_masked_field(
        In::AgentRegEnvValue,
        "",
        i18n::label("agentEnvValuePlaceholder"),
        p,
        window,
        cx,
    );
    let save_aid = agent_id.to_owned();
    let del_aid = agent_id.to_owned();
    let save_key = selected.clone();
    let del_key = selected;

    block = block.child(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().w(px(200.)).child(key_select))
            .child(div().flex_1().child(env_val_field))
            .child(
                btn(
                    "agent-env-save",
                    i18n::label("agentEnvWrite"),
                    BtnVariant::TinyPrimary,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let val = this.settings_input_value(In::AgentRegEnvValue);
                    match this.core.agent_env_set(&save_aid, &save_key, val.trim()) {
                        Ok(()) => {
                            this.form.drafts.remove(&In::AgentRegEnvValue);
                            this.status_toast = Some(format!("Saved env {save_key} in keyring"));
                        }
                        Err(err) => {
                            this.status_toast = Some(format!("Failed: {err}"));
                        }
                    }
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "agent-env-del",
                    i18n::label("agentEnvDelete"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let _ = this.core.agent_env_delete(&del_aid, &del_key);
                    this.status_toast = Some(format!("Removed env {del_key}"));
                    cx.notify();
                })),
            ),
    );
    block
}

fn providers_panel(
    w: &mut Workbench,
    p: &'static Palette,
    _window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let providers = w.settings.agent.providers.clone();
    let current_provider_id = w.settings.agent.active_provider_id.clone();
    let current_model_id = w.settings.agent.active_model_id.clone();

    let mut body = div().flex().flex_col().gap(px(8.));
    if providers.is_empty() {
        body = body.child(subtle("No LLM model providers configured yet.", p));
    }

    for (idx, provider) in providers.iter().enumerate() {
        let pid = provider.id.clone();
        let cred_id =
            model_provider_credential_id(&provider.id, provider.protocol, &provider.base_url);
        let first_model = provider
            .models
            .first()
            .map_or_else(|| "deepseek-chat".to_owned(), |m| m.id.clone());
        let is_active = current_provider_id.as_deref() == Some(pid.as_str());
        let test_base = provider.base_url.clone();
        let test_proto = provider_wire_name(provider.protocol).to_owned();
        let test_model = current_model_id
            .clone()
            .filter(|_| is_active)
            .unwrap_or_else(|| first_model.clone());
        let test_cred = cred_id.clone();

        body = body.child(
            div()
                .p(px(10.))
                .rounded(px(8.))
                .bg(p.bg)
                .border_1()
                .border_color(if is_active { p.accent } else { p.border })
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(200.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight(600.0))
                                .text_color(p.text)
                                .child(SharedString::from(format!(
                                    "{} · {}",
                                    provider.name,
                                    provider.protocol.label()
                                ))),
                        )
                        .child(subtle(&provider.base_url, p)),
                )
                .child(
                    btn(
                        SharedString::from(format!("prov-use-{idx}")),
                        if is_active { "Active" } else { "Activate" },
                        if is_active {
                            BtnVariant::TinyPrimary
                        } else {
                            BtnVariant::Tiny
                        },
                        p,
                    )
                    .on_click(cx.listener({
                        let target_provider = pid.clone();
                        let target_model = first_model.clone();
                        move |this, _, _, cx| {
                            let mut next = this.settings.clone();
                            next.agent.active_provider_id = Some(target_provider.clone());
                            next.agent.active_model_id = Some(target_model.clone());
                            this.persist_settings(next);
                            cx.notify();
                        }
                    })),
                )
                .child(
                    btn(
                        SharedString::from(format!("prov-key-{idx}")),
                        "API Key",
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener({
                        let cid = cred_id.clone();
                        move |this, _, window, cx| {
                            open_provider_key_dialog(this, &cid, p, window, cx);
                        }
                    })),
                )
                .child(
                    btn(
                        SharedString::from(format!("prov-test-{idx}")),
                        i18n::label("testAction"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match this.core.provider_test(
                            &test_proto,
                            &test_base,
                            &test_model,
                            None,
                            Some(&test_cred),
                            "model",
                        ) {
                            Ok(val) => {
                                this.settings_ui.provider_test_output = Some(val.to_string());
                            }
                            Err(err) => {
                                this.settings_ui.provider_test_output = Some(err.to_string());
                            }
                        }
                        cx.notify();
                    })),
                )
                .child(
                    icon_btn(SharedString::from(format!("prov-del-{idx}")), "trash", p).on_click(
                        cx.listener(move |this, _, _, cx| {
                            let mut next = this.settings.clone();
                            if next.agent.providers.try_remove(idx).is_some() {
                                this.persist_settings(next);
                            }
                            cx.notify();
                        }),
                    ),
                ),
        );
    }

    if let Some(out) = &w.settings_ui.provider_test_output {
        body = body.child(
            div()
                .p(px(8.))
                .rounded(px(6.))
                .bg(p.term)
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(p.text)
                .child(SharedString::from(out.clone())),
        );
    }

    let add_provider = btn(
        "prov-add-preset",
        "Add DeepSeek / Compatible",
        BtnVariant::Tiny,
        p,
    )
    .on_click(cx.listener(move |_this, _, window, cx| {
        let name_s = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).default_value("DeepSeek")
        });
        let base_s = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx)
                .default_value("https://api.deepseek.com/anthropic")
        });
        let model_s = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).default_value("deepseek-chat")
        });
        let key_s = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx)
                .masked(true)
                .placeholder(i18n::label("agentModelTokenPlaceholder"))
        });
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, _| {
            let v = view.clone();
            let ns = name_s.clone();
            let bs = base_s.clone();
            let ms = model_s.clone();
            let ks = key_s.clone();
            dialog.width(px(480.)).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Add LLM Provider"),
                    )
                    .child(field(
                        "Name",
                        gpui_kit::component::input::Input::new(&ns).w_full(),
                        None,
                        p,
                    ))
                    .child(field(
                        "Base URL",
                        gpui_kit::component::input::Input::new(&bs).w_full(),
                        None,
                        p,
                    ))
                    .child(field(
                        "Model ID",
                        gpui_kit::component::input::Input::new(&ms).w_full(),
                        None,
                        p,
                    ))
                    .child(field(
                        "API Key",
                        gpui_kit::component::input::Input::new(&ks).w_full(),
                        None,
                        p,
                    ))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                Button::new("prov-dlg-cancel")
                                    .label(i18n::label("cancel"))
                                    .on_click(|_, w, c| w.close_dialog(c)),
                            )
                            .child(
                                Button::new("prov-dlg-save")
                                    .primary()
                                    .label(i18n::label("save"))
                                    .on_click(move |_, w, c| {
                                        let name = ns.read(c).value().trim().to_owned();
                                        let base_url = bs.read(c).value().trim().to_owned();
                                        let model_id = ms.read(c).value().trim().to_owned();
                                        let api_key = ks.read(c).value().trim().to_owned();
                                        w.close_dialog(c);
                                        let _ = v.update(c, |this, c| {
                                            if !name.is_empty() && !base_url.is_empty() {
                                                let protocol = if base_url.contains("anthropic") {
                                                    Provider::Anthropic
                                                } else {
                                                    Provider::Compatible
                                                };
                                                let id = format!(
                                                    "prov-{}",
                                                    &uuid::Uuid::new_v4().simple().to_string()[..8]
                                                );
                                                let cred_id = model_provider_credential_id(
                                                    &id, protocol, &base_url,
                                                );
                                                if !api_key.is_empty() {
                                                    let _ = this
                                                        .core
                                                        .provider_key_set(&cred_id, &api_key);
                                                }
                                                let model = if model_id.is_empty() {
                                                    "deepseek-chat".to_owned()
                                                } else {
                                                    model_id
                                                };
                                                let mut next = this.settings.clone();
                                                next.agent.providers.push(ModelProvider {
                                                    id: id.clone(),
                                                    name,
                                                    base_url,
                                                    protocol,
                                                    enabled: true,
                                                    models: vec![ProviderModel::new(
                                                        model.clone(),
                                                        true,
                                                    )],
                                                });
                                                next.agent.active_provider_id = Some(id);
                                                next.agent.active_model_id = Some(model);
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
        panel_head("cpu", "LLM Model Providers", p).child(div().flex_none().child(add_provider));
    settings_panel_with_header(header, body, p)
}

fn open_provider_key_dialog(
    _w: &mut Workbench,
    credential_id: &str,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) {
    let state = cx.new(|cx| {
        gpui_kit::component::input::InputState::new(window, cx)
            .masked(true)
            .placeholder(i18n::label("agentModelTokenPlaceholder"))
    });
    let view = cx.entity().downgrade();
    let cid = credential_id.to_owned();
    window.open_dialog(cx, move |dialog, _, _| {
        let v = view.clone();
        let st = state.clone();
        let save_cid = cid.clone();
        let del_cid = cid.clone();
        dialog.width(px(420.)).child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Provider API Key (OS Keyring)"),
                )
                .child(field(
                    "API Key",
                    gpui_kit::component::input::Input::new(&st).w_full(),
                    None,
                    p,
                ))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            Button::new("prov-key-del")
                                .danger()
                                .label(i18n::label("delete"))
                                .on_click(move |_, w, c| {
                                    w.close_dialog(c);
                                    let _ = v.update(c, |this, c| {
                                        let _ = this.core.provider_key_delete(&del_cid);
                                        this.status_toast =
                                            Some("Deleted provider key from keyring".to_owned());
                                        c.notify();
                                    });
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.))
                                .child(
                                    Button::new("prov-key-cancel")
                                        .label(i18n::label("cancel"))
                                        .on_click(|_, w, c| w.close_dialog(c)),
                                )
                                .child({
                                    let v2 = view.clone();
                                    Button::new("prov-key-save")
                                        .primary()
                                        .label(i18n::label("save"))
                                        .on_click(move |_, w, c| {
                                            let secret = st.read(c).value().trim().to_owned();
                                            w.close_dialog(c);
                                            let _ = v2.update(c, |this, c| {
                                                if !secret.is_empty() {
                                                    match this
                                                        .core
                                                        .provider_key_set(&save_cid, &secret)
                                                    {
                                                        Ok(()) => {
                                                            this.status_toast = Some(
                                                                "Saved provider key in keyring"
                                                                    .to_owned(),
                                                            );
                                                        }
                                                        Err(err) => {
                                                            this.status_toast =
                                                                Some(format!("Failed: {err}"));
                                                        }
                                                    }
                                                }
                                                c.notify();
                                            });
                                        })
                                }),
                        ),
                ),
        )
    });
}

fn provider_wire_name(protocol: Provider) -> &'static str {
    match protocol {
        Provider::Openai => "openai",
        Provider::OpenaiResponses => "openai_responses",
        Provider::Anthropic => "anthropic",
        Provider::Gemini => "gemini",
        Provider::Deepseek => "deepseek",
        Provider::Qwen => "qwen",
        Provider::Compatible => "compatible",
    }
}

impl Workbench {
    pub(crate) fn save_selected_agent_reg(&mut self) {
        let idx = self
            .settings_ui
            .agent_reg_selected
            .min(self.conn.agents.agents.len().saturating_sub(1));
        let name = self
            .settings_input_value(In::AgentRegName)
            .trim()
            .to_owned();
        let prog = self
            .settings_input_value(In::AgentRegProgram)
            .trim()
            .to_owned();
        let args_str = self.settings_input_value(In::AgentRegArgs);
        let keys_str = self.settings_input_value(In::AgentRegEnvKeys);
        let Some(agent) = self.conn.agents.agents.get_mut(idx) else {
            return;
        };
        if !name.is_empty() {
            agent.name = name;
        }
        agent.program = (!prog.is_empty()).then_some(prog);
        agent.args = args_str.split_whitespace().map(str::to_owned).collect();
        agent.env_keys = keys_str
            .split([',', ';', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if let Err(err) = self
            .core
            .config_save_agents(&self.conn.agents, Some(self.conn.agents_revision))
        {
            self.status_toast = Some(format!("Save failed: {err}"));
        } else {
            self.form.drafts.remove(&In::AgentRegName);
            self.form.drafts.remove(&In::AgentRegProgram);
            self.form.drafts.remove(&In::AgentRegArgs);
            self.form.drafts.remove(&In::AgentRegEnvKeys);
            self.refresh_config();
            self.status_toast = Some(i18n::label("saved").to_owned());
        }
    }
}
