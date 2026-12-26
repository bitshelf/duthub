//! Settings -> Domains page: cgroup-inspired hierarchical DUT domains with
//! shared images, scoped MCP endpoints/tokens, and domain-hosted Agents.

use std::path::Path;
use std::sync::Arc;

use duthub_core::agent_access::DutAction;
use duthub_core::domain::{DutDomain, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID};
use duthub_proto::dto::DomainDetailDto;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::components::{BtnVariant, btn, copy_text, icon_btn, panel_head, pill, subtle, toggle};
use crate::i18n;
use crate::inputs::In;
use crate::pages::agent_panel::format_sandbox_status;
use crate::pages::mcp_endpoint::{
    McpDisplayTarget, McpPickerScope, available_interfaces, build_mcp_client_snippet,
    render_mcp_target_picker, resolve_effective_target,
};
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

const ALL_ACTIONS: [DutAction; 10] = [
    DutAction::Read,
    DutAction::Capture,
    DutAction::SerialWrite,
    DutAction::Reset,
    DutAction::Power,
    DutAction::Relay,
    DutAction::Adb,
    DutAction::Flash,
    DutAction::Probe,
    DutAction::Hid,
];

fn human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        let hundredths = bytes.saturating_mul(100) / GIB;
        format!("{}.{:02} GiB", hundredths / 100, hundredths % 100)
    } else if bytes >= MIB {
        let hundredths = bytes.saturating_mul(100) / MIB;
        format!("{}.{:02} MiB", hundredths / 100, hundredths % 100)
    } else if bytes >= KIB {
        let tenths = bytes.saturating_mul(10) / KIB;
        format!("{}.{} KiB", tenths / 10, tenths % 10)
    } else {
        format!("{bytes} B")
    }
}

fn display_domain_name(dom: &DomainDetailDto) -> String {
    if dom.is_root {
        i18n::label("rootDomainName").to_owned()
    } else if dom.is_isolated {
        i18n::label("isolatedDomainName").to_owned()
    } else {
        dom.name.clone()
    }
}

fn clear_domain_form_drafts(w: &mut Workbench) {
    for field in [In::DomainName, In::DomainDescription, In::DomainMcpPort] {
        w.form.drafts.remove(&field);
        w.form.reset_field(field);
    }
}

fn open_folder_in_os(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// Render the `SettingsPage::Domains` management view.
pub fn render_domains_page(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    if !w.settings_ui.domains_loaded && !w.settings_ui.domains_loading {
        w.spawn_refresh_domains(cx);
    }
    let domains = w.settings_ui.domains_cache.clone();
    let selected_id = w
        .settings_ui
        .selected_domain_id
        .clone()
        .filter(|id| domains.iter().any(|d| d.id == *id))
        .unwrap_or_else(|| ROOT_DOMAIN_ID.to_owned());
    let selected_is_isolated = domains
        .iter()
        .find(|d| d.id == selected_id)
        .is_some_and(|d| d.is_isolated);

    let creating = w.settings_ui.domain_creating;
    if !creating
        && !selected_is_isolated
        && w.settings_ui.domain_images_for.as_deref() != Some(selected_id.as_str())
    {
        w.spawn_refresh_domain_images(&selected_id, cx);
    }

    let left_pane = render_domain_tree(w, &domains, &selected_id, creating, p, cx);
    let right_pane = if creating {
        render_create_domain_form(w, &domains, p, window, cx)
    } else if let Some(dom) = domains.iter().find(|d| d.id == selected_id).cloned() {
        render_domain_detail(w, &dom, &domains, p, window, cx)
    } else {
        div().child(subtle(i18n::label("domainsSubtitle"), p))
    };

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .pb(px(24.))
        .w_full()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(21.))
                        .font_weight(FontWeight(650.0))
                        .text_color(p.text)
                        .child(i18n::label("domainsTitle")),
                )
                .child(subtle(i18n::label("domainsSubtitle"), p)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(16.))
                .w_full()
                .child(left_pane)
                .child(right_pane),
        )
}

fn render_domain_tree(
    w: &Workbench,
    domains: &[DomainDetailDto],
    selected_id: &str,
    creating: bool,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut list = div().flex().flex_col().gap(px(4.));
    for dom in domains {
        let active = !creating && dom.id == selected_id;
        let dom_id = dom.id.clone();
        let sub_parent_id = dom.id.clone();
        let indent = px(f32::from(u16::try_from(dom.depth).unwrap_or(16)) * 14.0 + 8.0);
        let agent_running = w
            .agent_sessions
            .iter()
            .any(|s| s.domain_id == dom.id && s.status != "stopped");
        let count_label = format!(
            "{}/{}",
            dom.direct_dut_ids.len(),
            dom.effective_dut_ids.len()
        );

        list = list.child(
            div()
                .id(SharedString::from(format!("domain-tree-row-{}", dom.id)))
                .test_support()
                .w_full()
                .pl(indent)
                .pr(px(6.))
                .py(px(6.))
                .rounded(px(6.))
                .bg(if active { p.raised } else { p.surface })
                .border_1()
                .border_color(if active { p.accent } else { p.line })
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_domain(&dom_id, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(div().size(px(6.)).rounded_full().bg(if dom.mcp.running {
                            p.prompt
                        } else {
                            p.muted
                        }))
                        .when(agent_running, |d| {
                            d.child(div().size(px(6.)).rounded_full().bg(p.accent))
                        })
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(p.text)
                                .truncate()
                                .child(display_domain_name(dom)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(pill(&count_label, p))
                        .when(!dom.is_isolated, |d| {
                            d.child(
                                icon_btn(format!("domain-add-sub-{}", dom.id), "plus", p).on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.settings_ui.domain_creating = true;
                                        this.settings_ui.pending_delete_domain_id = None;
                                        this.settings_ui.domain_draft_parent =
                                            Some(sub_parent_id.clone());
                                        this.settings_ui.domain_draft_actions = None;
                                        clear_domain_form_drafts(this);
                                        cx.notify();
                                    }),
                                ),
                            )
                        }),
                ),
        );
    }

    div()
        .w(px(270.))
        .flex_shrink_0()
        .p(px(10.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(i18n::label("domainsTitle")),
                )
                .child(
                    btn(
                        "domain-new-btn",
                        i18n::label("domainNew"),
                        BtnVariant::TinyPrimary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_ui.domain_creating = true;
                        this.settings_ui.pending_delete_domain_id = None;
                        this.settings_ui.domain_draft_parent = Some(ROOT_DOMAIN_ID.to_owned());
                        this.settings_ui.domain_draft_actions = None;
                        clear_domain_form_drafts(this);
                        cx.notify();
                    })),
                ),
        )
        .child(list)
}

fn render_create_domain_form(
    w: &mut Workbench,
    domains: &[DomainDetailDto],
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let name_val = w.settings_input_value(In::DomainName);
    let desc_val = w.settings_input_value(In::DomainDescription);
    let name_field = w.settings_text_field(
        In::DomainName,
        &name_val,
        i18n::label("domainNamePlaceholder"),
        false,
        p,
        window,
        cx,
    );
    let desc_field = w.settings_text_field(
        In::DomainDescription,
        &desc_val,
        i18n::label("domainDescriptionPlaceholder"),
        false,
        p,
        window,
        cx,
    );
    let parent_candidates: Vec<&DomainDetailDto> =
        domains.iter().filter(|d| !d.is_isolated).collect();
    let parent_id = w
        .settings_ui
        .domain_draft_parent
        .clone()
        .filter(|id| id != ISOLATED_DOMAIN_ID)
        .unwrap_or_else(|| ROOT_DOMAIN_ID.to_owned());
    let parent_opts: Vec<(String, usize)> = parent_candidates
        .iter()
        .enumerate()
        .map(|(i, d)| (display_domain_name(d), i))
        .collect();
    let parent_ids: Vec<String> = parent_candidates.iter().map(|d| d.id.clone()).collect();
    let selected_parent_idx = parent_ids.iter().position(|id| *id == parent_id);
    let selected_parent_label = selected_parent_idx
        .and_then(|i| parent_candidates.get(i))
        .map_or_else(
            || i18n::label("rootDomainName").to_owned(),
            |d| display_domain_name(d),
        );
    let parent_select = w.settings_select_field(
        "domain-create-parent",
        selected_parent_label,
        parent_opts,
        selected_parent_idx,
        Arc::new(move |this, idx, _, cx| {
            if let Some(chosen) = parent_ids.get(idx) {
                this.settings_ui.domain_draft_parent = Some(chosen.clone());
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let actions_pills = render_actions_editor(w, false, p, cx);

    div()
        .flex_1()
        .min_w_0()
        .p(px(16.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(panel_head("layers", i18n::label("domainNew"), p))
        .child(labeled_row(i18n::label("domainName"), name_field, p))
        .child(labeled_row(i18n::label("domainParent"), parent_select, p))
        .child(labeled_row(i18n::label("domainDescription"), desc_field, p))
        .child(actions_pills)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    btn(
                        "domain-create-save",
                        i18n::label("domainSave"),
                        BtnVariant::Primary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let name = this.settings_input_value(In::DomainName).trim().to_owned();
                        let description = this
                            .settings_input_value(In::DomainDescription)
                            .trim()
                            .to_owned();
                        let parent_id = this
                            .settings_ui
                            .domain_draft_parent
                            .clone()
                            .filter(|id| id != ROOT_DOMAIN_ID);
                        let allowed_actions = this
                            .settings_ui
                            .domain_draft_actions
                            .as_ref()
                            .map(|list| parse_action_list(list));
                        let draft = DutDomain {
                            id: String::new(),
                            name,
                            parent_id,
                            description,
                            allowed_actions,
                        };
                        match this.core.domain_upsert(&draft, Some(this.duts_revision)) {
                            Ok(saved) => {
                                this.settings_ui.domain_creating = false;
                                this.settings_ui.selected_domain_id = Some(saved.id.clone());
                                this.settings_ui
                                    .domain_draft_parent
                                    .clone_from(&saved.parent_id);
                                this.settings_ui.domain_draft_actions = saved
                                    .allowed_actions
                                    .as_ref()
                                    .map(|a| a.iter().map(|act| act.as_str().to_owned()).collect());
                                clear_domain_form_drafts(this);
                                this.refresh_config();
                                this.spawn_refresh_domains(cx);
                                this.spawn_refresh_domain_images(&saved.id, cx);
                                this.status_toast = Some(i18n::label("domainSaved").to_owned());
                            }
                            Err(err) => {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        }
                        cx.notify();
                    })),
                )
                .child(
                    btn(
                        "domain-create-cancel",
                        i18n::label("cancel"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_ui.domain_creating = false;
                        clear_domain_form_drafts(this);
                        cx.notify();
                    })),
                ),
        )
}

fn parse_action_list(names: &[String]) -> Vec<DutAction> {
    ALL_ACTIONS
        .iter()
        .copied()
        .filter(|act| names.iter().any(|n| n == act.as_str()))
        .collect()
}

fn render_actions_editor(
    w: &Workbench,
    disabled: bool,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let restricted = w.settings_ui.domain_draft_actions.is_some();
    let current = w
        .settings_ui
        .domain_draft_actions
        .clone()
        .unwrap_or_default();

    let mut row = div().flex().flex_wrap().items_center().gap(px(6.));
    for act in ALL_ACTIONS {
        let key = act.as_str().to_owned();
        let active = !restricted || current.iter().any(|item| item == &key);
        let toggle_key = key.clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("domain-act-{key}")))
                .px(px(8.))
                .py(px(3.))
                .rounded(px(99.))
                .border_1()
                .border_color(if active { p.accent } else { p.line })
                .bg(if active { p.raised } else { p.bg })
                .text_size(px(11.))
                .text_color(if active { p.text } else { p.muted })
                .cursor_pointer()
                .when(!disabled && restricted, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        let list = this
                            .settings_ui
                            .domain_draft_actions
                            .get_or_insert_with(Vec::new);
                        if let Some(pos) = list.iter().position(|x| x == &toggle_key) {
                            list.remove(pos);
                        } else {
                            list.push(toggle_key.clone());
                        }
                        cx.notify();
                    }))
                })
                .child(key),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(i18n::label("domainAllowedActions")),
                )
                .when(!disabled, |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(subtle(
                                i18n::label(if restricted {
                                    "domainActionsCap"
                                } else {
                                    "domainActionsInherit"
                                }),
                                p,
                            ))
                            .child(
                                toggle("domain-actions-restrict-toggle", restricted, p).on_click(
                                    cx.listener(|this, checked: &bool, _, cx| {
                                        this.settings_ui.domain_draft_actions = if *checked {
                                            Some(
                                                DutAction::DEDICATED_ENDPOINT_ACTIONS
                                                    .iter()
                                                    .map(|a| a.as_str().to_owned())
                                                    .collect(),
                                            )
                                        } else {
                                            None
                                        };
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                }),
        )
        .child(row)
}

fn labeled_row(label: &str, control: impl gpui_kit::IntoElement, p: &'static Palette) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .w(px(130.))
                .flex_shrink_0()
                .text_size(px(12.))
                .text_color(p.muted)
                .child(label.to_owned()),
        )
        .child(div().flex_1().min_w_0().child(control))
}

fn render_domain_detail(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    all_domains: &[DomainDetailDto],
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let basic_card = render_basic_card(w, dom, all_domains, p, window, cx);
    let members_card = render_members_card(w, dom, p, cx);
    if dom.is_isolated {
        return div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(basic_card)
            .child(members_card);
    }
    let images_card = render_images_card(w, dom, p, cx);
    let mcp_card = render_mcp_card(w, dom, p, window, cx);
    let agent_card = render_agent_card(w, dom, p, cx);

    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(basic_card)
        .child(members_card)
        .child(images_card)
        .child(mcp_card)
        .child(agent_card)
}

fn render_basic_card(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    all_domains: &[DomainDetailDto],
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let name_val = w.settings_input_value(In::DomainName);
    let desc_val = w.settings_input_value(In::DomainDescription);
    let name_field = w.settings_text_field(
        In::DomainName,
        &name_val,
        i18n::label("domainNamePlaceholder"),
        false,
        p,
        window,
        cx,
    );
    let desc_field = w.settings_text_field(
        In::DomainDescription,
        &desc_val,
        i18n::label("domainDescriptionPlaceholder"),
        false,
        p,
        window,
        cx,
    );

    let mut card = div()
        .p(px(14.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(panel_head("layers", &display_domain_name(dom), p))
                .child(pill(&dom.path, p)),
        );

    if dom.is_root {
        card = card.child(subtle(&dom.effective_actions.join(", "), p));
        return card;
    }
    if dom.is_isolated {
        card = card.child(subtle(i18n::label("isolatedDomainDesc"), p));
        return card;
    }

    let parent_candidates: Vec<&DomainDetailDto> = all_domains
        .iter()
        .filter(|d| {
            !d.is_isolated && d.id != dom.id && !d.path.starts_with(&format!("{}/", dom.path))
        })
        .collect();
    let current_parent = w
        .settings_ui
        .domain_draft_parent
        .clone()
        .or_else(|| dom.parent_id.clone())
        .unwrap_or_else(|| ROOT_DOMAIN_ID.to_owned());
    let parent_ids: Vec<String> = parent_candidates.iter().map(|d| d.id.clone()).collect();
    let parent_opts: Vec<(String, usize)> = parent_candidates
        .iter()
        .enumerate()
        .map(|(i, d)| (display_domain_name(d), i))
        .collect();
    let sel_parent_idx = parent_ids.iter().position(|id| *id == current_parent);
    let sel_parent_label = sel_parent_idx
        .and_then(|i| parent_candidates.get(i))
        .map_or_else(
            || i18n::label("rootDomainName").to_owned(),
            |d| display_domain_name(d),
        );
    let parent_select = w.settings_select_field(
        "domain-edit-parent",
        sel_parent_label,
        parent_opts,
        sel_parent_idx,
        Arc::new(move |this, idx, _, cx| {
            if let Some(id) = parent_ids.get(idx) {
                this.settings_ui.domain_draft_parent = Some(id.clone());
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let save_id = dom.id.clone();
    let orig_parent = dom.parent_id.clone();
    let del_id = dom.id.clone();
    let confirming_delete = w.settings_ui.pending_delete_domain_id.as_deref() == Some(&dom.id);

    card = card
        .child(labeled_row(i18n::label("domainName"), name_field, p))
        .child(labeled_row(i18n::label("domainParent"), parent_select, p))
        .child(labeled_row(i18n::label("domainDescription"), desc_field, p))
        .child(render_actions_editor(w, false, p, cx))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    btn(
                        "domain-save-btn",
                        i18n::label("domainSave"),
                        BtnVariant::Primary,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let name = this.settings_input_value(In::DomainName).trim().to_owned();
                        let description = this
                            .settings_input_value(In::DomainDescription)
                            .trim()
                            .to_owned();
                        let next_parent = this
                            .settings_ui
                            .domain_draft_parent
                            .clone()
                            .filter(|id| id != ROOT_DOMAIN_ID);
                        let allowed_actions = this
                            .settings_ui
                            .domain_draft_actions
                            .as_ref()
                            .map(|list| parse_action_list(list));
                        let updated = DutDomain {
                            id: save_id.clone(),
                            name,
                            parent_id: orig_parent.clone(),
                            description,
                            allowed_actions,
                        };
                        let upsert_res =
                            this.core.domain_upsert(&updated, Some(this.duts_revision));
                        match upsert_res {
                            Ok(_) => {
                                if next_parent == orig_parent {
                                    clear_domain_form_drafts(this);
                                    this.refresh_config();
                                    this.spawn_refresh_domains(cx);
                                    this.status_toast = Some(i18n::label("domainSaved").to_owned());
                                } else {
                                    this.refresh_config();
                                    match this.core.domain_move(
                                        &save_id,
                                        next_parent.as_deref(),
                                        Some(this.duts_revision),
                                    ) {
                                        Ok(()) => {
                                            clear_domain_form_drafts(this);
                                            this.refresh_config();
                                            this.spawn_refresh_domains(cx);
                                            this.status_toast =
                                                Some(i18n::label("domainSaved").to_owned());
                                        }
                                        Err(err) => {
                                            this.refresh_config();
                                            this.spawn_refresh_domains(cx);
                                            this.status_toast = Some(i18n::message(
                                                "domainOpFailed",
                                                &[("error", &err.to_string())],
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        }
                        cx.notify();
                    })),
                )
                .child(if confirming_delete {
                    let confirm_id = del_id.clone();
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(subtle(
                            &i18n::message("domainDeleteConfirm", &[("name", &dom.name)]),
                            p,
                        ))
                        .child(
                            btn(
                                "domain-delete-confirm",
                                i18n::label("domainDelete"),
                                BtnVariant::Normal,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    match this
                                        .core
                                        .domain_delete(&confirm_id, Some(this.duts_revision))
                                    {
                                        Ok(()) => {
                                            this.settings_ui.pending_delete_domain_id = None;
                                            this.settings_ui
                                                .domain_mcp_export_cache
                                                .remove(&confirm_id);
                                            if this
                                                .settings_ui
                                                .expanded_domain_mcp_config
                                                .as_deref()
                                                == Some(confirm_id.as_str())
                                            {
                                                this.settings_ui.expanded_domain_mcp_config = None;
                                            }
                                            if this.active_agent_domain_id.as_deref()
                                                == Some(confirm_id.as_str())
                                            {
                                                this.active_agent_domain_id = None;
                                            }
                                            if this.home_domain_filter.as_deref()
                                                == Some(confirm_id.as_str())
                                            {
                                                this.home_domain_filter = None;
                                            }
                                            this.settings_ui.selected_domain_id =
                                                Some(ROOT_DOMAIN_ID.to_owned());
                                            clear_domain_form_drafts(this);
                                            this.refresh_config();
                                            this.spawn_refresh_domains(cx);
                                            this.spawn_refresh_domain_images(ROOT_DOMAIN_ID, cx);
                                            this.status_toast =
                                                Some(i18n::label("domainDeleted").to_owned());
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
                        .child(
                            btn(
                                "domain-delete-cancel",
                                i18n::label("cancel"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_ui.pending_delete_domain_id = None;
                                cx.notify();
                            })),
                        )
                } else {
                    div().child(
                        btn(
                            "domain-delete-btn",
                            i18n::label("domainDelete"),
                            BtnVariant::Normal,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.settings_ui.pending_delete_domain_id = Some(del_id.clone());
                            cx.notify();
                        })),
                    )
                }),
        );

    card
}

fn render_members_card(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut member_rows = div().flex().flex_col().gap(px(4.));
    if dom.direct_dut_ids.is_empty() {
        member_rows = member_rows.child(subtle(i18n::label("domainNoDuts"), p));
    } else {
        for dut_id in &dom.direct_dut_ids {
            let dut_name = w
                .duts
                .iter()
                .find(|d| d.id == *dut_id)
                .map_or_else(|| dut_id.clone(), |d| d.name.clone());
            let move_id = dut_id.clone();
            member_rows = member_rows.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(5.))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_size(px(12.)).text_color(p.text).child(dut_name))
                            .child(subtle(dut_id, p)),
                    )
                    .when(!dom.is_root, |d| {
                        d.child(
                            btn(
                                format!("domain-remove-dut-{dut_id}"),
                                i18n::label("domainRemoveDut"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Err(err) = this.core.domain_assign_dut(
                                        &move_id,
                                        None,
                                        Some(this.duts_revision),
                                    ) {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    } else {
                                        this.refresh_config();
                                        this.spawn_refresh_domains(cx);
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            );
        }
    }

    let add_candidates: Vec<(String, String)> = w
        .duts
        .iter()
        .filter(|d| !dom.direct_dut_ids.contains(&d.id))
        .map(|d| (d.id.clone(), d.name.clone()))
        .collect();
    let add_ids: Vec<String> = add_candidates.iter().map(|(id, _)| id.clone()).collect();
    let add_opts: Vec<(String, usize)> = add_candidates
        .iter()
        .enumerate()
        .map(|(i, (id, name))| (format!("{name} ({id})"), i))
        .collect();
    let target_dom = (!dom.is_root).then(|| dom.id.clone());

    let header_stats = format!(
        "{}: {}  ·  {}: {}",
        i18n::label("domainDirectDuts"),
        dom.direct_dut_ids.len(),
        i18n::label("domainEffectiveDuts"),
        dom.effective_dut_ids.len()
    );

    let mut card = div()
        .p(px(14.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(panel_head("cpu", i18n::label("domainMembersTitle"), p))
                .child(subtle(&header_stats, p)),
        )
        .child(member_rows);

    if !add_opts.is_empty() {
        let picker = w.settings_select_field(
            "domain-add-dut-picker",
            i18n::label("domainAddDut").to_owned(),
            add_opts,
            None,
            Arc::new(move |this, idx, _, cx| {
                if let Some(dut_id) = add_ids.get(idx) {
                    if let Err(err) = this.core.domain_assign_dut(
                        dut_id,
                        target_dom.as_deref(),
                        Some(this.duts_revision),
                    ) {
                        this.status_toast = Some(i18n::message(
                            "domainOpFailed",
                            &[("error", &err.to_string())],
                        ));
                    } else {
                        this.refresh_config();
                        this.spawn_refresh_domains(cx);
                    }
                }
                cx.notify();
            }),
            p,
            cx,
        );
        card = card.child(picker);
    }

    card
}

fn render_images_card(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let images = w.settings_ui.domain_images_cache.clone();
    let dom_id_import = dom.id.clone();
    let dom_id_open = dom.id.clone();
    let folder_name = if dom.is_root {
        "root".to_owned()
    } else {
        dom.name.clone()
    };
    let is_local = !w.core.target().is_remote;
    let folder_path = w
        .core
        .explicit_workdir()
        .map(std::path::Path::to_path_buf)
        .or_else(|| {
            w.settings
                .workspace_dir
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from)
        })
        .unwrap_or_else(|| w.core.local_workdir().to_path_buf())
        .join("domains")
        .join(&folder_name)
        .join("image");

    let curl_url = dom
        .mcp
        .url
        .as_deref()
        .map_or("http://127.0.0.1:8797", |u| u.trim_end_matches("/mcp"))
        .to_owned();
    let curl_dom_id = dom.id.clone();

    let mut rows = div().flex().flex_col().gap(px(4.));
    if images.is_empty() {
        rows = rows.child(subtle(i18n::label("domainImagesEmpty"), p));
    } else {
        for img in &images {
            let del_dom = dom.id.clone();
            let del_file = img.filename.clone();
            let sha_short = img
                .sha256
                .as_deref()
                .map(|s| s.chars().take(12).collect::<String>());
            rows = rows.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(5.))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_size(px(12.))
                                    .text_color(p.text)
                                    .child(img.filename.clone()),
                            )
                            .child(subtle(&human_bytes(img.bytes), p))
                            .when_some(sha_short, |d, sha| d.child(subtle(&sha, p)))
                            .when(img.inherited, |d| {
                                d.child(pill(
                                    &i18n::message(
                                        "domainImageInherited",
                                        &[("domain", &img.domain_name)],
                                    ),
                                    p,
                                ))
                            }),
                    )
                    .when(!img.inherited, |d| {
                        d.child(
                            btn(
                                format!("domain-img-del-{}", img.filename),
                                i18n::label("domainImageDelete"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    if let Err(err) =
                                        this.core.domain_image_delete(&del_dom, &del_file)
                                    {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    } else {
                                        this.spawn_refresh_domain_images(&del_dom, cx);
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            );
        }
    }

    let takeover_id = dom.id.clone();

    div()
        .p(px(14.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(panel_head("hard-drive", i18n::label("domainImagesTitle"), p))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            btn(
                                "domain-img-import",
                                i18n::label("domainImageImport"),
                                BtnVariant::TinyPrimary,
                                p,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                                    files: true,
                                    directories: false,
                                    multiple: false,
                                    prompt: Some(SharedString::from(
                                        i18n::label("domainImageImport").to_owned(),
                                    )),
                                });
                                let dom_id = dom_id_import.clone();
                                let core = this.core.clone();
                                let generation = this.target_generation;
                                cx.spawn(async move |weak, cx| {
                                    let Ok(Ok(Some(paths))) = rx.await else {
                                        return;
                                    };
                                    let Some(src) = paths.into_iter().next() else {
                                        return;
                                    };
                                    let import_dom = dom_id.clone();
                                    let res = cx
                                        .background_executor()
                                        .spawn(async move {
                                            core.domain_image_import(&import_dom, &src, None)
                                        })
                                        .await;
                                    let _ = weak.update(cx, |this, cx| {
                                        if this.quitting || this.target_generation != generation {
                                            return;
                                        }
                                        match res {
                                            Ok(_) => {
                                                if this.settings_ui.domain_images_for.as_deref()
                                                    == Some(dom_id.as_str())
                                                {
                                                    this.spawn_refresh_domain_images(&dom_id, cx);
                                                }
                                                this.status_toast = Some(
                                                    i18n::label("domainImageImported").to_owned(),
                                                );
                                            }
                                            Err(err) => {
                                                this.status_toast = Some(i18n::message(
                                                    "domainOpFailed",
                                                    &[("error", &err.to_string())],
                                                ));
                                            }
                                        }
                                        cx.notify();
                                    });
                                })
                                .detach();
                            })),
                        )
                        .when(is_local, |d| {
                            d.child(
                                btn(
                                    "domain-img-open-folder",
                                    i18n::label("domainImageOpenFolder"),
                                    BtnVariant::Tiny,
                                    p,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        open_folder_in_os(&folder_path);
                                        this.spawn_refresh_domain_images(&dom_id_open, cx);
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .child(
                            btn(
                                "domain-img-copy-curl",
                                i18n::label("domainImageCopyCurl"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let token = this
                                    .ensure_domain_mcp_export_cached(&curl_dom_id)
                                    .map_or_else(|| "<TOKEN>".to_owned(), |e| e.token);
                                let cmd = format!(
                                    "curl -fS -H \"Authorization: Bearer {token}\" -T firmware.bin \"{curl_url}/domain/{curl_dom_id}/image/firmware.bin\""
                                );
                                copy_text(cx, &cmd);
                                this.status_toast =
                                    Some(i18n::label("domainImageCopyCommandDone").to_owned());
                                cx.notify();
                            })),
                        )
                        .child(
                            btn(
                                "domain-takeover-dir",
                                i18n::label("domainTakeoverDir"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                match this.core.domain_takeover_dir(&takeover_id) {
                                    Ok(_) => {
                                        this.spawn_refresh_domain_images(&takeover_id, cx);
                                        this.status_toast =
                                            Some(i18n::label("domainTakeoverDone").to_owned());
                                    }
                                    Err(err) => {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    }
                                }
                                cx.notify();
                            })),
                        ),
                ),
        )
        .child(subtle(i18n::label("domainImagesHint"), p))
        .child(rows)
}

fn render_mcp_card(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let port_val = w.settings_input_value(In::DomainMcpPort);
    let port_field = w.settings_text_field(
        In::DomainMcpPort,
        &port_val,
        &dom.mcp.port.to_string(),
        true,
        p,
        window,
        cx,
    );
    let enabled_dom = dom.id.clone();
    let loopback_dom = dom.id.clone();
    let port_dom = dom.id.clone();
    let export_dom = dom.id.clone();
    let skill_dom = dom.id.clone();
    let cred_id = dom.mcp.credential_id.clone();
    let expanded = w.settings_ui.expanded_domain_mcp_config.as_deref() == Some(&dom.id);
    let network_enabled = w.settings.agent_access.lan_access && !dom.mcp.loopback_only;
    let interfaces = available_interfaces(w);
    let remote_target = w.core.target();
    let is_remote = remote_target.address.is_some();
    let effective_target = resolve_effective_target(
        w.settings_ui.domain_mcp_targets.get(&dom.id),
        network_enabled,
        is_remote,
        remote_target.address.as_deref(),
        &interfaces,
    );
    let export_dto = (expanded && !matches!(effective_target, McpDisplayTarget::Stdio))
        .then(|| w.ensure_domain_mcp_export_cached(&dom.id))
        .flatten();
    let (stdio_cmd, stdio_cfg_dir) = w.resolved_stdio_command();
    let copy_target = effective_target.clone();
    let copy_port = dom.mcp.port;
    let copy_stdio_cmd = stdio_cmd.clone();
    let copy_stdio_cfg_dir = stdio_cfg_dir.clone();
    let picker = render_mcp_target_picker(
        w,
        &format!("domain-mcp-ip-picker-{}", dom.id),
        McpPickerScope::Domain(&dom.id),
        &effective_target,
        dom.mcp.port,
        network_enabled,
        &interfaces,
        p,
        cx,
    );

    let mut card = div()
        .p(px(14.))
        .rounded(px(8.))
        .bg(p.surface)
        .border_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(panel_head("link", i18n::label("domainMcpTitle"), p))
                .child(pill(
                    i18n::label(if dom.mcp.running {
                        "domainStatusRunning"
                    } else {
                        "domainStatusStopped"
                    }),
                    p,
                )),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(subtle(i18n::label("domainMcpEnabled"), p))
                        .child(
                            toggle("domain-mcp-enabled-toggle", dom.mcp.enabled, p).on_click(
                                cx.listener(move |this, checked: &bool, _, cx| {
                                    let rev = if enabled_dom == ROOT_DOMAIN_ID {
                                        this.settings_revision
                                    } else {
                                        this.duts_revision
                                    };
                                    if let Err(err) = this.core.domain_set_mcp(
                                        &enabled_dom,
                                        Some(*checked),
                                        None,
                                        None,
                                        Some(rev),
                                    ) {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    } else {
                                        this.refresh_config();
                                        this.spawn_refresh_domains(cx);
                                        this.refresh_mcp();
                                    }
                                    cx.notify();
                                }),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(subtle(i18n::label("domainMcpLoopbackOnly"), p))
                        .child(
                            toggle("domain-mcp-loopback-toggle", dom.mcp.loopback_only, p)
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    let rev = if loopback_dom == ROOT_DOMAIN_ID {
                                        this.settings_revision
                                    } else {
                                        this.duts_revision
                                    };
                                    if let Err(err) = this.core.domain_set_mcp(
                                        &loopback_dom,
                                        None,
                                        Some(*checked),
                                        None,
                                        Some(rev),
                                    ) {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    } else {
                                        this.refresh_config();
                                        this.spawn_refresh_domains(cx);
                                        this.refresh_mcp();
                                    }
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(subtle(i18n::label("domainMcpPort"), p))
                        .child(div().w(px(90.)).child(port_field))
                        .child(
                            btn(
                                "domain-mcp-port-save",
                                i18n::label("save"),
                                BtnVariant::TinyPrimary,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let raw = this.settings_input_value(In::DomainMcpPort);
                                    if let Ok(port @ 1..=u16::MAX) = raw.trim().parse::<u16>() {
                                        let rev = if port_dom == ROOT_DOMAIN_ID {
                                            this.settings_revision
                                        } else {
                                            this.duts_revision
                                        };
                                        if let Err(err) = this.core.domain_set_mcp(
                                            &port_dom,
                                            None,
                                            None,
                                            Some(port),
                                            Some(rev),
                                        ) {
                                            this.status_toast = Some(i18n::message(
                                                "domainOpFailed",
                                                &[("error", &err.to_string())],
                                            ));
                                        } else {
                                            this.form.drafts.remove(&In::DomainMcpPort);
                                            this.form.reset_field(In::DomainMcpPort);
                                            this.refresh_config();
                                            this.spawn_refresh_domains(cx);
                                            this.refresh_mcp();
                                        }
                                    } else {
                                        this.status_toast = Some(i18n::message(
                                            "domainInvalidPort",
                                            &[("port", raw.trim())],
                                        ));
                                    }
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(subtle(i18n::label("mcpAccessTarget"), p))
                .child(picker),
        )
        .when_some(dom.mcp.error.as_ref(), |d, err| {
            d.child(
                div()
                    .text_size(px(11.5))
                    .text_color(p.red)
                    .child(err.clone()),
            )
        })
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .when_some(cred_id, |d, cid| {
                    let dom_clear = dom.id.clone();
                    d.child(
                        btn(
                            "domain-mcp-rotate",
                            i18n::label("domainMcpRotateToken"),
                            BtnVariant::Tiny,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this.core.mcp_credential_rotate(&cid) {
                                Ok(tok) => {
                                    this.settings_ui.domain_mcp_export_cache.remove(&dom_clear);
                                    copy_text(cx, &tok);
                                    this.status_toast =
                                        Some(i18n::label("domainMcpTokenRotated").to_owned());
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
                        })),
                    )
                })
                .child(
                    btn(
                        "domain-mcp-export",
                        i18n::label("domainMcpExportConfig"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings_ui.expanded_domain_mcp_config =
                            (!expanded).then(|| export_dom.clone());
                        if !expanded {
                            let token = if matches!(copy_target, McpDisplayTarget::Stdio) {
                                Some(String::new())
                            } else {
                                this.ensure_domain_mcp_export_cached(&export_dom)
                                    .map(|dto| dto.token)
                            };
                            if let Some(tok) = token {
                                let text = build_mcp_client_snippet(
                                    McpPickerScope::Domain(&export_dom),
                                    &copy_target,
                                    copy_port,
                                    &tok,
                                    &copy_stdio_cmd,
                                    copy_stdio_cfg_dir.as_deref(),
                                );
                                copy_text(cx, &text);
                                this.status_toast =
                                    Some(i18n::label("domainMcpConfigCopied").to_owned());
                            }
                        }
                        cx.notify();
                    })),
                )
                .child(
                    btn("domain-mcp-skill", "SKILL.md", BtnVariant::Tiny, p).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let target =
                                (skill_dom != ROOT_DOMAIN_ID).then_some(skill_dom.as_str());
                            match this.core.mcp_export_skill(None, target) {
                                Ok(md) => {
                                    copy_text(cx, &md);
                                    this.status_toast =
                                        Some(i18n::label("mcpSkillCopied").to_owned());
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
                ),
        );

    let preview_token = if expanded {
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
                .rounded(px(6.))
                .bg(p.term)
                .border_1()
                .border_color(p.line)
                .font_family(MONO_FONT)
                .text_size(px(11.))
                .text_color(p.term_fg)
                .child(preview),
        );
    }

    card
}

fn render_agent_card(
    w: &mut Workbench,
    dom: &DomainDetailDto,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let enabled = w.conn.bindings.is_domain_enabled(&dom.id);
    let agent_id = w.conn.bindings.agent_id_for_domain(&dom.id);
    let agents = &w.conn.agents.agents;
    let selected_idx = agents.iter().position(|a| a.id == agent_id);
    let selected_label = selected_idx.map_or_else(|| agent_id.clone(), |i| agents[i].name.clone());
    let agent_ids: Vec<String> = agents.iter().map(|a| a.id.clone()).collect();
    let options: Vec<(String, usize)> = agents
        .iter()
        .enumerate()
        .map(|(i, a)| (a.name.clone(), i))
        .collect();

    let toggle_dom = dom.id.clone();
    let bind_dom = dom.id.clone();
    let start_dom = dom.id.clone();
    let stop_dom = dom.id.clone();
    let cancel_dom = dom.id.clone();
    let open_dom = dom.id.clone();

    let status = w
        .agent_sessions
        .iter()
        .find(|s| s.domain_id == dom.id)
        .map_or_else(|| "stopped".to_owned(), |s| s.status.clone());
    let running = status != "stopped";

    let mut card =
        div()
            .p(px(14.))
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.line)
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(panel_head("spark", i18n::label("domainAgentTitle"), p))
                    .child(toggle("domain-agent-enabled-toggle", enabled, p).on_click(
                        cx.listener(move |this, checked: &bool, _, cx| {
                            this.conn.bindings.set_domain_enabled(&toggle_dom, *checked);
                            if this.is_live() {
                                if let Err(err) = this.core.config_save_bindings(
                                    &this.conn.bindings,
                                    Some(this.conn.bindings_revision),
                                ) {
                                    this.status_toast = Some(i18n::message(
                                        "domainOpFailed",
                                        &[("error", &err.to_string())],
                                    ));
                                }
                                this.refresh_config();
                            }
                            cx.notify();
                        }),
                    )),
            );

    if !enabled {
        return card;
    }

    let select = w.settings_select_field(
        "domain-agent-select",
        selected_label,
        options,
        selected_idx,
        Arc::new(move |this, idx, _, cx| {
            if let Some(chosen) = agent_ids.get(idx) {
                this.conn.bindings.set_domain_agent_id(&bind_dom, chosen);
                if this.is_live() {
                    if let Err(err) = this.core.config_save_bindings(
                        &this.conn.bindings,
                        Some(this.conn.bindings_revision),
                    ) {
                        this.status_toast = Some(i18n::message(
                            "domainOpFailed",
                            &[("error", &err.to_string())],
                        ));
                    }
                    this.refresh_config();
                }
            }
            cx.notify();
        }),
        p,
        cx,
    );

    card = card
        .child(labeled_row(i18n::label("domainAgentSelect"), select, p))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(pill(&status, p))
                .when(running, |d| {
                    d.child(
                        btn(
                            "domain-agent-cancel",
                            i18n::label("cancel"),
                            BtnVariant::Tiny,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(err) = this.core.agent_cancel(&cancel_dom) {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                            this.refresh_agent();
                            cx.notify();
                        })),
                    )
                    .child(
                        btn(
                            "domain-agent-stop",
                            i18n::label("agentSessionStop"),
                            BtnVariant::Tiny,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(err) = this.core.agent_session_stop(&stop_dom) {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                            this.refresh_agent();
                            cx.notify();
                        })),
                    )
                })
                .when(!running, |d| {
                    d.child(
                        btn(
                            "domain-agent-start",
                            i18n::label("agentSessionStart"),
                            BtnVariant::Primary,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(err) = this.core.agent_session_start(&start_dom) {
                                this.status_toast = Some(err.to_string());
                            }
                            this.refresh_agent();
                            cx.notify();
                        })),
                    )
                })
                .child(
                    btn(
                        "domain-agent-open-drawer",
                        i18n::label("domainAgentOpenDrawer"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_agent_domain_id = Some(open_dom.clone());
                        this.settings_overlay = None;
                        this.refresh_agent();
                        cx.notify();
                    })),
                ),
        );

    if let Some(sandbox) = w.cached_sandbox_status(cx) {
        let tier = sandbox.tier.as_deref().unwrap_or(sandbox.backend.as_str());
        card = card.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(pill(&format!("OS Sandbox: {tier}"), p))
                .child(subtle(&format_sandbox_status(&sandbox), p)),
        );
    }

    card
}
