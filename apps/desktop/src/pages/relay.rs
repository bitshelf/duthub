//! Control device (relay board) management and per-DUT relay channel bindings + Hold-to-Test.

use duthub_core::model::{CustomRelayKey, RelayBoard, RelayChannels, RelayConfig, RelayDriverKind};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable, WindowExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::{BtnVariant, btn, icon_btn, subtle, toggle};
use crate::i18n;
use crate::inputs::{In, RelayField};
use crate::theme::Palette;
use crate::workbench::Workbench;

use super::{ConnectionPanel, setting_row};

/// Settings -> Relay board editor panel (shared boards, probe port, save/revert/delete).
pub fn render_relay_boards(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let board_count = w.duts_file.relay_boards.len();
    if board_count > 0 && w.conn.relay_board_selected >= board_count {
        w.conn.relay_board_selected = board_count - 1;
        w.conn.relay_board_draft = None;
    }
    let saved_board = w
        .duts_file
        .relay_boards
        .get(w.conn.relay_board_selected)
        .cloned();
    let edit_board = match (&w.conn.relay_board_draft, &saved_board) {
        (Some(draft), Some(saved)) if draft.id == saved.id => Some(draft.clone()),
        _ => saved_board.clone(),
    };
    let dirty = matches!((&edit_board, &saved_board), (Some(a), Some(b)) if a != b);
    let saved_id = saved_board.as_ref().map(|b| b.id.clone());

    let mut list = div().flex().flex_col().w(px(220.)).flex_none().child(
        div()
            .px(px(10.))
            .pb(px(6.))
            .text_size(px(10.5))
            .font_family(crate::theme::MONO_FONT)
            .text_color(p.faint)
            .child(i18n::label("relayBoard")),
    );
    for (index, board) in w.duts_file.relay_boards.iter().enumerate() {
        let active = index == w.conn.relay_board_selected;
        let here_dirty = active && dirty;
        let port = if board.node.is_empty() {
            i18n::label("noSerialPortChosen").to_owned()
        } else {
            board.node.clone()
        };
        list = list.child(
            div()
                .id(SharedString::from(format!("relay-board-row-{index}")))
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .when(active, |row| row.bg(p.hover))
                .hover(|row| row.bg(p.hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.conn.relay_board_selected != index {
                        this.conn.relay_board_selected = index;
                        this.conn.relay_board_draft = None;
                        this.form.reset_field(In::RelayBoardName);
                        this.form.reset_field(In::RelayBoardNode);
                    }
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_size(px(12.5))
                                .text_color(if active { p.text } else { p.muted })
                                .child(SharedString::from(board.name.clone())),
                        )
                        .when(here_dirty, |row| {
                            row.child(div().flex_none().size(px(6.)).rounded(px(3.)).bg(p.accent))
                        }),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(crate::theme::MONO_FONT)
                        .text_color(p.faint)
                        .child(SharedString::from(port)),
                ),
        );
    }
    list = list.child(
        div()
            .id("relay-board-add")
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .cursor_pointer()
            .text_size(px(12.))
            .text_color(p.accent)
            .hover(|row| row.bg(p.hover))
            .on_click(cx.listener(|this, _, _, cx| {
                let next_idx = this.duts_file.relay_boards.len() + 1;
                this.duts_file.relay_boards.push(RelayBoard {
                    id: format!("board-{}", uuid::Uuid::new_v4().simple()),
                    name: format!("Relay-{next_idx}"),
                    host: String::new(),
                    node: String::new(),
                    driver: RelayDriverKind::Ch340.id().into(),
                    channel_count: 8,
                });
                this.conn.relay_board_selected = this.duts_file.relay_boards.len() - 1;
                this.conn.relay_board_draft = None;
                let _ = this
                    .core
                    .config_save_duts(&this.duts_file, Some(this.duts_revision));
                this.refresh_config();
                cx.notify();
            }))
            .child(
                crate::icons::icon("plus")
                    .size(px(14.))
                    .text_color(p.accent),
            )
            .child(i18n::label("addRelayBoard")),
    );

    let mut detail = div()
        .flex_1()
        .min_w_0()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .rounded(px(12.))
        .px(px(20.))
        .py(px(18.));

    if let Some(edit) = edit_board {
        let ports: Vec<(String, String)> = w
            .ports
            .iter()
            .map(|pi| {
                (
                    pi.port_name.clone(),
                    pi.description
                        .clone()
                        .unwrap_or_else(|| pi.port_name.clone()),
                )
            })
            .collect();
        let name_input =
            w.conn_text_field(In::RelayBoardName, &edit.name, "", false, p, window, cx);
        let node_combo = w.conn_combobox(
            In::RelayBoardNode,
            crate::inputs::Dd::RelayBoardPort,
            &edit.node,
            "COM25",
            true,
            &ports,
            p,
            window,
            cx,
        );
        let probe_id = edit.id.clone();
        let probe_node = edit.node.clone();
        let probe_name = edit.name.clone();
        let count_select = w.conn_select_field(
            "relay-board-channel-count",
            edit.channel_count.to_string(),
            (1..=usize::from(edit.channel_count.max(8)))
                .map(|c| (c.to_string(), c))
                .collect(),
            Some(usize::from(edit.channel_count)),
            std::sync::Arc::new(|this, count, _, cx| {
                let count_u8 = u8::try_from(count).unwrap_or(8);
                if let Some(saved) = this
                    .duts_file
                    .relay_boards
                    .get(this.conn.relay_board_selected)
                    .cloned()
                {
                    let draft = this.conn.relay_board_draft.get_or_insert(saved);
                    draft.channel_count = count_u8;
                }
                cx.notify();
            }),
            p,
            cx,
        );
        let driver_kind = RelayDriverKind::from_id(&edit.driver);
        let driver_label = driver_kind.map_or_else(|| edit.driver.clone(), relay_driver_label);
        let driver_options: Vec<(String, usize)> = RelayDriverKind::ALL
            .iter()
            .copied()
            .enumerate()
            .map(|(index, kind)| (relay_driver_label(kind), index))
            .collect();
        let driver_selected =
            driver_kind.and_then(|kind| RelayDriverKind::ALL.iter().position(|k| *k == kind));
        let driver_select = w.conn_select_field(
            "relay-board-driver",
            driver_label,
            driver_options,
            driver_selected,
            std::sync::Arc::new(|this, index, _, cx| {
                if let Some(kind) = RelayDriverKind::ALL.get(index).copied()
                    && let Some(saved) = this
                        .duts_file
                        .relay_boards
                        .get(this.conn.relay_board_selected)
                        .cloned()
                {
                    let draft = this.conn.relay_board_draft.get_or_insert(saved);
                    kind.id().clone_into(&mut draft.driver);
                }
                cx.notify();
            }),
            p,
            cx,
        );
        detail = detail
            .child(setting_row(
                i18n::label("name"),
                "",
                div().w(px(320.)).child(name_input),
                p,
            ))
            .child(setting_row(
                i18n::label("relaySerialPort"),
                i18n::label("selectAConnectedPortOrType"),
                div()
                    .w(px(320.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(node_combo))
                    .child(
                        icon_btn("relay-port-refresh", "refresh", p)
                            .tooltip(i18n::label("refreshSerialPorts"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Ok(ports) = this.core.ports_list() {
                                    this.ports = ports;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        btn(
                            "relay-probe-btn",
                            i18n::label("testAction"),
                            BtnVariant::Tiny,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.status_toast = Some(
                                match this
                                    .core
                                    .relay_probe_board(Some(&probe_id), Some(&probe_node))
                                {
                                    Ok(val) => {
                                        let state = val["state"].as_str().unwrap_or_default();
                                        let detail = val["detail"].as_str().unwrap_or_default();
                                        match state {
                                            "online" => i18n::message(
                                                "relayTestOk",
                                                &[("board", probe_name.as_str())],
                                            ),
                                            "offline" => i18n::message(
                                                "relayBoardOfflineDetail",
                                                &[
                                                    ("board", probe_name.as_str()),
                                                    ("detail", detail),
                                                ],
                                            ),
                                            _ => i18n::message(
                                                "relayUnobservableToast",
                                                &[
                                                    ("board", probe_name.as_str()),
                                                    ("detail", detail),
                                                ],
                                            ),
                                        }
                                    }
                                    Err(err) => err.to_string(),
                                },
                            );
                            cx.notify();
                        })),
                    ),
                p,
            ))
            .child(setting_row(
                i18n::label("channelCount"),
                "",
                div().w(px(120.)).child(count_select),
                p,
            ))
            .child(setting_row(
                i18n::label("controlDeviceDriver"),
                "",
                div().w(px(320.)).child(driver_select),
                p,
            ))
            .child(
                div()
                    .pt(px(14.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id("control-device-delete")
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .text_size(px(12.))
                            .text_color(p.red)
                            .cursor_pointer()
                            .hover(|el| el.bg(p.hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(id) = saved_id.clone() {
                                    if let Some(dut) = this.duts_file.duts.iter().find(|dut| {
                                        matches!(
                                            &dut.relay,
                                            RelayConfig::UsbBoard { board_id, .. }
                                                if *board_id == id
                                        )
                                    }) {
                                        this.status_toast = Some(i18n::message(
                                            "controlDeviceInUse",
                                            &[("dut", dut.name.as_str())],
                                        ));
                                        cx.notify();
                                        return;
                                    }
                                    let view = cx.entity().downgrade();
                                    window.open_dialog(cx, move |dialog, _, _| {
                                        let v = view.clone();
                                        let del = id.clone();
                                        dialog
                                            .width(px(380.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(12.))
                                                    .child(i18n::label("deleteControlDevice"))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .justify_end()
                                                            .gap(px(8.))
                                                            .child(Button::new("rb-del-cancel").label(i18n::label("cancel")).on_click(|_, w, c| w.close_dialog(c)))
                                                            .child(Button::new("rb-del-ok").danger().label(i18n::label("delete")).on_click(move |_, w, c| {
                                                                w.close_dialog(c);
                                                                let _ = v.update(c, |this, c| {
                                                                    this.duts_file.relay_boards.retain(|b| b.id != del);
                                                                    this.conn.relay_board_draft = None;
                                                                    let _ = this.core.config_save_duts(&this.duts_file, Some(this.duts_revision));
                                                                    this.refresh_config();
                                                                    c.notify();
                                                                });
                                                            })),
                                                    ),
                                            )
                                    });
                                }
                            }))
                            .child(i18n::label("deleteControlDevice")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .id("relay-board-revert")
                                    .px(px(10.))
                                    .py(px(6.))
                                    .rounded(px(6.))
                                    .text_size(px(12.))
                                    .text_color(if dirty { p.muted } else { p.faint })
                                    .cursor_pointer()
                                    .when(dirty, |el| el.hover(|s| s.bg(p.hover).text_color(p.text)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.conn.relay_board_draft = None;
                                        this.form.reset_field(In::RelayBoardName);
                                        this.form.reset_field(In::RelayBoardNode);
                                        cx.notify();
                                    }))
                                    .child(i18n::label("revertChanges")),
                            )
                            .child(
                                btn(
                                    "relay-board-save",
                                    i18n::label("saveRelayBoard"),
                                    BtnVariant::Primary,
                                    p,
                                )
                                .disabled(!dirty)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let Some(draft) = this.conn.relay_board_draft.clone() else {
                                        cx.notify();
                                        return;
                                    };
                                    if draft.name.trim().is_empty() || draft.node.trim().is_empty()
                                    {
                                        this.status_toast =
                                            Some(i18n::label("relayBoardIncomplete").to_owned());
                                        cx.notify();
                                        return;
                                    }
                                    let mut next = this.duts_file.clone();
                                    let Some(slot) = next
                                        .relay_boards
                                        .get_mut(this.conn.relay_board_selected)
                                    else {
                                        cx.notify();
                                        return;
                                    };
                                    *slot = draft;
                                    match this
                                        .core
                                        .config_save_duts(&next, Some(this.duts_revision))
                                    {
                                        Ok(()) => {
                                            this.duts_file = next;
                                            this.conn.relay_board_draft = None;
                                            this.refresh_config();
                                            this.status_toast =
                                                Some(i18n::label("save").to_owned());
                                        }
                                        Err(err) => {
                                            this.status_toast = Some(format!(
                                                "{} {err}",
                                                i18n::label("saveFailed")
                                            ));
                                        }
                                    }
                                    cx.notify();
                                })),
                            ),
                    ),
            );
    } else {
        detail = detail.child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .py(px(40.))
                .child(subtle(i18n::label("addARelayBoardToBind"), p)),
        );
    }

    div()
        .w_full()
        .max_w(px(980.))
        .mx_auto()
        .p(px(24.))
        .flex()
        .items_start()
        .gap(px(20.))
        .child(list)
        .child(detail)
}

/// Panel #4 in Connection Management: Control Device / Relay board selector +
/// 4 built-in rows (power, reset, powerKey, download) + custom relay keys +
/// per-row description & concurrent toggle test switches.
#[expect(
    clippy::too_many_lines,
    reason = "renders relay board selector, 4 built-in channels with descriptions/test switches, and dynamic custom relay keys"
)]
pub fn relay_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let boards: Vec<RelayBoard> = w
        .duts_file
        .relay_boards
        .iter()
        .filter(|b| !b.node.trim().is_empty())
        .cloned()
        .collect();
    let initial_board = boards.first().map(|b| b.id.clone());
    let enabled = !matches!(dut.relay, RelayConfig::Disabled);
    let can_add_custom = matches!(dut.relay, RelayConfig::UsbBoard { .. });
    let header = ConnectionPanel::new("relay", "bolt", i18n::label("relay")).control(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .when(can_add_custom, |row| {
                row.child(
                    btn(
                        "add-relay-key",
                        i18n::label("addRelayKey"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(d) = this.selected_dut_mut()
                            && let RelayConfig::UsbBoard { channels, .. } = &mut d.relay
                        {
                            let next_idx = channels.custom_keys.len() + 1;
                            let raw_uuid = uuid::Uuid::new_v4().simple().to_string();
                            let short = &raw_uuid[..8.min(raw_uuid.len())];
                            channels.custom_keys.push(CustomRelayKey {
                                id: format!("key-{short}"),
                                name: format!("Key {next_idx}"),
                                description: String::new(),
                                channel: None,
                            });
                            this.conn.dirty = true;
                        }
                        cx.notify();
                    })),
                )
            })
            .child(
                toggle("dut-relay-toggle", enabled, p)
                    .disabled(!enabled && initial_board.is_none())
                    .on_click(cx.listener(move |this, checked, _, cx| {
                        let relay = if *checked {
                            let Some(board_id) = initial_board.clone() else {
                                return;
                            };
                            RelayConfig::UsbBoard {
                                board_id,
                                channels: RelayChannels::default(),
                            }
                        } else {
                            this.release_all_holds();
                            RelayConfig::Disabled
                        };
                        if let Some(d) = this.selected_dut_mut() {
                            d.relay = relay;
                            this.conn.dirty = true;
                        }
                        cx.notify();
                    })),
            ),
    );
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let selected_board_id = match &dut.relay {
        RelayConfig::UsbBoard { board_id, .. } => Some(board_id.clone()),
        _ => None,
    };
    let selected_idx = selected_board_id
        .as_deref()
        .and_then(|id| boards.iter().position(|b| b.id == id));
    let missing_board =
        !matches!(dut.relay, RelayConfig::UsbBoard { .. }) || selected_idx.is_none();
    let board_label = if missing_board {
        i18n::label("controlDeviceUnavailable").to_owned()
    } else {
        selected_idx.map_or_else(
            || i18n::label("unbound").to_owned(),
            |i| format!("{} · {}", boards[i].name, boards[i].node),
        )
    };
    let mut options: Vec<(String, usize)> = vec![(i18n::label("unbound").to_owned(), 0)];
    options.extend(
        boards
            .iter()
            .enumerate()
            .map(|(i, b)| (format!("{} · {}", b.name, b.node), i + 1)),
    );
    let selected_option = selected_idx.map(|i| i + 1);
    let board_ids: Vec<String> = boards.iter().map(|b| b.id.clone()).collect();
    let board_select = w.conn_select_field(
        "dut-relay-board",
        board_label,
        options,
        selected_option,
        std::sync::Arc::new(move |this, idx, _, cx| {
            this.release_all_holds();
            if idx == 0 {
                if let Some(d) = this.selected_dut_mut() {
                    d.relay = RelayConfig::Disabled;
                    this.conn.dirty = true;
                }
                cx.notify();
                return;
            }
            if let Some(board_id) = board_ids.get(idx - 1).cloned()
                && let Some(d) = this.selected_dut_mut()
            {
                let channels = match &d.relay {
                    RelayConfig::UsbBoard { channels, .. } => channels.clone(),
                    _ => RelayChannels::default(),
                };
                d.relay = RelayConfig::UsbBoard { board_id, channels };
                this.conn.dirty = true;
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let mut body = div().flex().flex_col().gap(px(8.)).child(board_select);
    if let RelayConfig::UsbBoard { board_id, channels } = &dut.relay {
        let available_channels = w
            .duts_file
            .relay_boards
            .iter()
            .find(|b| b.id == *board_id)
            .map(|b| b.channel_count.max(1));
        let Some(available_channels) = available_channels else {
            body = body.child(subtle(
                &i18n::message("relayBoardMissingForDut", &[("name", dut.name.as_str())]),
                p,
            ));
            return header.render(w, Some(body), p, cx);
        };

        let ch_options: Vec<(String, usize)> = (1..=usize::from(available_channels))
            .map(|c| (format!("CH {c}"), c))
            .collect();

        let rows = [
            (
                "relay-power",
                "power",
                i18n::label("powerSupply"),
                channels.power,
            ),
            ("relay-reset", "reset", i18n::label("reset"), channels.reset),
            (
                "relay-power-key",
                "powerKey",
                i18n::label("powerKey"),
                channels.power_key,
            ),
            (
                "relay-download",
                "download",
                i18n::label("download"),
                channels.download,
            ),
        ];

        for (key, role_key, label, channel) in rows {
            let current =
                channel.map_or_else(|| i18n::label("unbound").to_owned(), |c| format!("CH {c}"));
            let target_dut = dut.id.clone();
            let ch_select = w.conn_select_field(
                key,
                current,
                ch_options.clone(),
                channel.map(usize::from),
                std::sync::Arc::new(move |this, val, _, cx| {
                    this.stop_hold_channel(&target_dut, key);
                    set_relay_channel(this, key, u8::try_from(val).ok());
                    cx.notify();
                }),
                p,
                cx,
            );

            let target_dut = dut.id.clone();
            let mut top = div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div().w(px(104.)).flex_none().child(
                        Checkbox::new(format!("{key}-enabled"))
                            .label(label)
                            .checked(channel.is_some())
                            .on_change(cx.listener(move |this, checked, _, cx| {
                                if *checked {
                                    this.form.open_dd = Some(key.into());
                                } else {
                                    this.stop_hold_channel(&target_dut, key);
                                    set_relay_channel(this, key, None);
                                    this.form.open_dd = None;
                                }
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    div()
                        .w(px(120.))
                        .flex_shrink_1()
                        .min_w(px(76.))
                        .child(ch_select),
                );

            if let Some(ch) = channel
                .filter(|c| *c > 0 && *c <= available_channels)
                .filter(|_| !w.conn.editing_new_connection)
            {
                let held = w.is_relay_binding_held(&dut.id, key);
                top = top.child(render_relay_test_toggle(
                    format!("{key}-test-toggle"),
                    held,
                    dut.id.clone(),
                    key.to_owned(),
                    ch,
                    p,
                    cx,
                ));
            }

            let mut row = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .py(px(5.))
                .border_t_1()
                .border_color(p.line)
                .child(top);
            if channel.is_some() {
                let desc_val = channels
                    .descriptions
                    .get(role_key)
                    .cloned()
                    .unwrap_or_default();
                let desc_input = w.conn_text_field(
                    In::Relay(RelayField::BuiltinDesc(role_key)),
                    &desc_val,
                    RelayChannels::default_description(role_key),
                    false,
                    p,
                    window,
                    cx,
                );
                row = row.child(desc_input);
            }
            body = body.child(row);
        }

        for (idx, custom) in channels.custom_keys.iter().enumerate() {
            let binding_key = format!("custom:{}", custom.id);
            let dd_key = format!("relay-custom-{idx}");
            let current = custom
                .channel
                .map_or_else(|| i18n::label("unbound").to_owned(), |c| format!("CH {c}"));
            let target_dut_select = dut.id.clone();
            let hold_key_select = binding_key.clone();
            let ch_select = w.conn_select_field(
                dd_key,
                current,
                ch_options.clone(),
                custom.channel.map(usize::from),
                std::sync::Arc::new(move |this, val, _, cx| {
                    this.stop_hold_channel(&target_dut_select, &hold_key_select);
                    if let Some(d) = this.selected_dut_mut()
                        && let RelayConfig::UsbBoard { channels, .. } = &mut d.relay
                        && let Some(slot) = channels.custom_keys.get_mut(idx)
                    {
                        slot.channel = u8::try_from(val).ok();
                        this.conn.dirty = true;
                    }
                    cx.notify();
                }),
                p,
                cx,
            );
            let name_input = w.conn_text_field(
                In::Relay(RelayField::CustomName(idx)),
                &custom.name,
                i18n::label("relayKeyNamePlaceholder"),
                false,
                p,
                window,
                cx,
            );
            let desc_input = w.conn_text_field(
                In::Relay(RelayField::CustomDesc(idx)),
                &custom.description,
                i18n::label("relayKeyDescPlaceholder"),
                false,
                p,
                window,
                cx,
            );

            let mut top = div()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(div().w(px(104.)).flex_none().child(name_input))
                .child(
                    div()
                        .w(px(120.))
                        .flex_shrink_1()
                        .min_w(px(76.))
                        .child(ch_select),
                );

            if let Some(ch) = custom
                .channel
                .filter(|c| *c > 0 && *c <= available_channels)
                .filter(|_| !w.conn.editing_new_connection)
            {
                let held = w.is_relay_binding_held(&dut.id, &binding_key);
                top = top.child(render_relay_test_toggle(
                    format!("relay-custom-{idx}-test-toggle"),
                    held,
                    dut.id.clone(),
                    binding_key.clone(),
                    ch,
                    p,
                    cx,
                ));
            } else {
                top = top.child(div().ml_auto());
            }

            let target_dut_del = dut.id.clone();
            let hold_key_del = binding_key;
            top = top.child(
                icon_btn(format!("relay-custom-del-{idx}"), "trash", p)
                    .tooltip(i18n::label("removeRelayKey"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.stop_hold_channel(&target_dut_del, &hold_key_del);
                        if let Some(d) = this.selected_dut_mut()
                            && let RelayConfig::UsbBoard { channels, .. } = &mut d.relay
                            && idx < channels.custom_keys.len()
                        {
                            channels.custom_keys.remove(idx);
                            this.form.reset_fields_where(|f| {
                                matches!(
                                    f,
                                    In::Relay(
                                        RelayField::CustomName(_) | RelayField::CustomDesc(_)
                                    )
                                )
                            });
                            this.conn.dirty = true;
                        }
                        cx.notify();
                    })),
            );

            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .py(px(5.))
                    .border_t_1()
                    .border_color(p.line)
                    .child(top)
                    .child(desc_input),
            );
        }
    }
    header.render(w, Some(body), p, cx)
}

fn render_relay_test_toggle(
    toggle_id: String,
    held: bool,
    target_dut: String,
    binding_key: String,
    channel: u8,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    div()
        .ml_auto()
        .flex()
        .items_center()
        .gap(px(8.))
        .flex_none()
        .child(
            div()
                .text_size(px(12.))
                .text_color(if held { p.accent } else { p.muted })
                .child(i18n::label("relayHold")),
        )
        .child(toggle(toggle_id, held, p).on_click(cx.listener(
            move |this, checked: &bool, _, cx| {
                if *checked {
                    this.start_hold_channel(&target_dut, &binding_key, channel);
                } else {
                    this.stop_hold_channel(&target_dut, &binding_key);
                }
                cx.notify();
            },
        )))
}

fn set_relay_channel(w: &mut Workbench, key: &str, channel: Option<u8>) {
    if let Some(d) = w.selected_dut_mut()
        && let RelayConfig::UsbBoard { channels, .. } = &mut d.relay
    {
        let slot = match key {
            "relay-power" => &mut channels.power,
            "relay-reset" => &mut channels.reset,
            "relay-power-key" => &mut channels.power_key,
            "relay-download" => &mut channels.download,
            _ => return,
        };
        *slot = channel;
        w.conn.dirty = true;
    }
}

/// Localized label for an implemented relay driver option.
fn relay_driver_label(kind: RelayDriverKind) -> String {
    match kind {
        RelayDriverKind::Ch340 => i18n::label("ch340RelayDriver").to_owned(),
        // `RelayDriverKind` is non-exhaustive; show future variants by id.
        _ => kind.id().to_owned(),
    }
}
