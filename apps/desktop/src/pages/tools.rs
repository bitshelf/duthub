//! Built-in tool downloads (live byte progress & proxy policy), Flash tool presets,
//! and USB Debug (ADB / HDC) executable settings.

use duthub_core::model::{DownloadProxyMode, FlashListParser, FlashToolPreset};
use duthub_proto::dto::ToolStatusDto;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, WindowExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::{BtnVariant, btn, field, icon_btn, panel_head, subtle};
use crate::i18n;
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::{setting_row, settings_panel, settings_panel_with_header};

/// Format byte counters cleanly (`B`, `KiB`, `MiB`).
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        let whole = bytes / MIB;
        let tenth = ((bytes % MIB) * 10) / MIB;
        format!("{whole}.{tenth} MiB")
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Exact integer percentage when the server provided a total byte length.
#[must_use]
pub fn progress_percent(bytes: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|t| *t > 0)?;
    let pct = bytes.saturating_mul(100) / total;
    u8::try_from(pct.min(100)).ok()
}

/// Compact download / update / cancel control for functional pages (`adb`, `ffmpeg`).
pub fn tool_install_controls(
    w: &Workbench,
    tool_id: &'static str,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let row = w.tools_status.iter().find(|t| t.id == tool_id);
    let live = w.settings_ui.tool_progress.get(tool_id).copied();
    let installed = row.is_some_and(|t| t.installed);
    let busy = row.is_some_and(|t| t.installing) || live.is_some();
    let (bytes, total) =
        live.unwrap_or_else(|| row.map_or((0, None), |t| (t.bytes_received, t.bytes_total)));

    let status = if busy {
        if let Some(pct) = progress_percent(bytes, total) {
            i18n::message("toolDownloading", &[("pct", &pct.to_string())])
        } else {
            i18n::message("toolDownloadingBytes", &[("bytes", &format_bytes(bytes))])
        }
    } else {
        String::new()
    };

    let mut controls = div().flex().items_center().gap(px(6.));
    if !status.is_empty() {
        controls = controls.child(subtle(&status, p));
    }
    controls.child(
        btn(
            SharedString::from(format!("tool-install-{tool_id}")),
            if busy {
                i18n::label("toolBtnCancel")
            } else if installed {
                i18n::label("toolBtnUpdate")
            } else {
                i18n::label("toolBtnDownload")
            },
            BtnVariant::Tiny,
            p,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if busy {
                this.cancel_tool_install(tool_id);
            } else {
                this.install_tool(tool_id, installed);
            }
            cx.notify();
        })),
    )
}

/// Render Flash Tool presets page (`Flash` tab in Settings).
pub fn render_flash_tools(
    w: &mut Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let page = div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.))
        .mx_auto()
        .w_full()
        .pb(px(12.))
        .child(
            div()
                .text_size(px(21.))
                .font_weight(FontWeight(650.0))
                .text_color(p.text)
                .child(i18n::label("flashTitle")),
        );
    div().child(page).child(flash_preset_panel(w, p, cx))
}

fn flash_preset_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let mut body = div().flex().flex_col();
    if w.settings.flash_tools.is_empty() {
        body = body.child(
            div()
                .py(px(10.))
                .text_size(px(12.))
                .text_color(p.muted)
                .child(i18n::label("noFlashPresets")),
        );
    }

    for (index, preset) in w.settings.flash_tools.clone().into_iter().enumerate() {
        let id = preset.id.clone();
        let edit_preset = preset.clone();
        let test_out = w.settings_ui.flash_probe_outputs.get(&id).cloned();
        let badges: Vec<&'static str> = [
            (preset.has_test(), "test"),
            (preset.has_list(), "list"),
            (preset.has_reboot(), "reboot"),
            (preset.has_flash(), "flash"),
        ]
        .into_iter()
        .filter_map(|(enabled, label)| enabled.then_some(label))
        .collect();
        let row = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .py(px(9.))
            .px(px(11.))
            .child(
                div()
                    .min_w(px(105.))
                    .font_weight(FontWeight(600.0))
                    .text_size(px(12.))
                    .text_color(p.text)
                    .child(SharedString::from(preset.name.clone())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(11.))
                            .font_family(MONO_FONT)
                            .text_color(p.muted)
                            .overflow_hidden()
                            .child(SharedString::from(preset.executable.clone())),
                    )
                    .child(div().flex().flex_shrink_0().gap(px(4.)).children(
                        badges.into_iter().map(|b| {
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(p.raised)
                                .border_1()
                                .border_color(p.line)
                                .text_size(px(10.))
                                .font_family(MONO_FONT)
                                .text_color(p.muted)
                                .child(b)
                        }),
                    )),
            )
            .when(preset.has_test(), |r| {
                r.child(
                    btn(
                        SharedString::from(format!("preset-test-{id}")),
                        i18n::label("flashProbeRun"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .flex_shrink_0()
                    .disabled(preset.executable.trim().is_empty())
                    .on_click(cx.listener({
                        let probe_id = id.clone();
                        let exe = preset.executable.clone();
                        let args = preset.test_args.clone();
                        move |this, _, _, cx| {
                            this.run_flash_preset_probe(&probe_id, &exe, &args);
                            cx.notify();
                        }
                    })),
                )
            })
            .child(
                icon_btn(format!("preset-edit-{}", preset.id), "pencil", p)
                    .tooltip(i18n::label("editFlashTool"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        open_flash_preset_dialog(this, Some(&edit_preset), p, window, cx);
                    })),
            )
            .child(
                icon_btn(
                    SharedString::from(format!("preset-del-{index}")),
                    "trash",
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = this.settings.clone();
                    if index < next.flash_tools.len() {
                        let removed = next.flash_tools.remove(index);
                        this.settings_ui.flash_probe_outputs.remove(&removed.id);
                        this.persist_settings(next);
                    }
                    cx.notify();
                })),
            );

        let mut card = div()
            .mt(px(8.))
            .rounded(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.bg)
            .child(row);

        if let Some(res) = test_out {
            let mut output = div()
                .border_t_1()
                .border_color(p.line)
                .p(px(11.))
                .text_size(px(12.));
            match res {
                Ok((exit_code, elapsed_ms, stdout, stderr)) => {
                    let code = exit_code.map_or_else(|| "—".to_owned(), |c| c.to_string());
                    output = output.child(i18n::message(
                        "flashProbeExit",
                        &[("code", &code), ("elapsed", &elapsed_ms.to_string())],
                    ));
                    let mut streams = div()
                        .id(SharedString::from(format!("preset-output-{}", preset.id)))
                        .mt(px(6.))
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .font_family(MONO_FONT);
                    for (name, stream) in [("stdout", stdout.as_str()), ("stderr", stderr.as_str())]
                    {
                        let trimmed = stream.trim_end();
                        if !trimmed.is_empty() {
                            streams =
                                streams.child(div().pb(px(6.)).child(format!("{name}\n{trimmed}")));
                        }
                    }
                    output = if stdout.trim().is_empty() && stderr.trim().is_empty() {
                        output.child(
                            div()
                                .mt(px(6.))
                                .text_color(p.muted)
                                .child(i18n::label("flashProbeNoOutput")),
                        )
                    } else {
                        output.child(streams)
                    };
                }
                Err(err) => {
                    output = output.child(
                        div()
                            .text_color(p.red)
                            .child(i18n::message("flashProbeFailed", &[("error", &err)])),
                    );
                }
            }
            card = card.child(output);
        }
        body = body.child(card);
    }

    let add = btn(
        "add-preset",
        i18n::label("addFlashTool"),
        BtnVariant::Tiny,
        p,
    )
    .on_click(cx.listener(move |this, _, window, cx| {
        open_flash_preset_dialog(this, None, p, window, cx);
    }));
    let header = panel_head("hard-drive", i18n::label("flashPresets"), p)
        .child(div().flex_none().child(add));
    settings_panel_with_header(header, body, p)
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn open_flash_preset_dialog(
    w: &mut Workbench,
    existing: Option<&FlashToolPreset>,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) {
    let editing_id = existing.map(|pr| pr.id.clone());
    w.settings_ui.preset_editor_id.clone_from(&editing_id);

    let init_name = existing.map_or_else(String::new, |pr| pr.name.clone());
    let init_exe = existing.map_or_else(String::new, |pr| pr.executable.clone());
    let init_test = existing.map_or_else(|| "--help".to_owned(), |pr| pr.test_args.clone());
    let init_list = existing.map_or_else(String::new, |pr| pr.list_args.clone());
    let init_reboot = existing.map_or_else(String::new, |pr| pr.reboot_args.clone());
    let init_flash = existing.map_or_else(String::new, |pr| pr.flash_args.clone());
    let init_target_sel = existing.map_or_else(String::new, |pr| pr.target_select_args.clone());
    let init_regex = existing.map_or_else(String::new, |pr| pr.list_parser.line_regex.clone());
    let init_loader =
        existing.map_or_else(String::new, |pr| pr.list_parser.loader_modes.join(", "));
    let init_maskrom =
        existing.map_or_else(String::new, |pr| pr.list_parser.maskrom_modes.join(", "));
    let init_exclude =
        existing.map_or_else(String::new, |pr| pr.list_parser.exclude_vid_pids.join(", "));
    let init_empty_serial = existing.is_some_and(|pr| pr.list_parser.maskrom_requires_empty_serial);
    let init_markers = existing.map_or_else(String::new, |pr| pr.no_device_markers.join(", "));

    let name_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("upgrade_tool")
            .default_value(init_name)
    });
    let exe_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("upgrade_tool")
            .default_value(init_exe)
    });
    let test_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("--help")
            .default_value(init_test)
    });
    let list_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("ld")
            .default_value(init_list)
    });
    let reboot_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("rd")
            .default_value(init_reboot)
    });
    let flash_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("uf {image}")
            .default_value(init_flash)
    });
    let target_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("-s {target}")
            .default_value(init_target_sel)
    });
    let regex_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("(?P<target>...) (?P<mode>...)")
            .default_value(init_regex)
    });
    let loader_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("loader")
            .default_value(init_loader)
    });
    let maskrom_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("maskrom")
            .default_value(init_maskrom)
    });
    let exclude_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("2207:5000")
            .default_value(init_exclude)
    });
    let markers_s = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder("no found any rockusb device")
            .default_value(init_markers)
    });
    let empty_serial_state = cx.new(|_| init_empty_serial);

    let title = i18n::label(if editing_id.is_some() {
        "editFlashTool"
    } else {
        "addFlashTool"
    });
    let view = cx.entity().downgrade();

    window.open_dialog(cx, move |dialog, _, cx| {
        let require_empty = *empty_serial_state.read(cx);
        let v_save = view.clone();
        let (ns, es, ts, ls, rs, fs, tgs, rgs, lds, mks, exs, mrs, ess) = (
            name_s.clone(),
            exe_s.clone(),
            test_s.clone(),
            list_s.clone(),
            reboot_s.clone(),
            flash_s.clone(),
            target_s.clone(),
            regex_s.clone(),
            loader_s.clone(),
            maskrom_s.clone(),
            exclude_s.clone(),
            markers_s.clone(),
            empty_serial_state.clone(),
        );
        let (
            fill_name,
            fill_exe,
            fill_test,
            fill_list,
            fill_reboot,
            fill_flash,
            fill_target,
            fill_regex,
            fill_loader,
            fill_maskrom,
            fill_exclude,
            fill_markers,
            fill_empty_serial,
        ) = (
            name_s.clone(),
            exe_s.clone(),
            test_s.clone(),
            list_s.clone(),
            reboot_s.clone(),
            flash_s.clone(),
            target_s.clone(),
            regex_s.clone(),
            loader_s.clone(),
            maskrom_s.clone(),
            exclude_s.clone(),
            markers_s.clone(),
            empty_serial_state.clone(),
        );
        let es_toggle = empty_serial_state.clone();

        dialog.width(px(620.)).child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(15.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            Button::new("preset-fill-upgrade-tool")
                                .compact()
                                .label(i18n::label("presetFillUpgradeTool"))
                                .on_click(move |_, w, c| {
                                    let d = FlashToolPreset::builtin_upgrade_tool();
                                    fill_name.update(c, |s, c| s.set_value(d.name, w, c));
                                    fill_exe.update(c, |s, c| s.set_value(d.executable, w, c));
                                    fill_test.update(c, |s, c| s.set_value(d.test_args, w, c));
                                    fill_list.update(c, |s, c| s.set_value(d.list_args, w, c));
                                    fill_reboot.update(c, |s, c| s.set_value(d.reboot_args, w, c));
                                    fill_flash.update(c, |s, c| s.set_value(d.flash_args, w, c));
                                    fill_target.update(c, |s, c| {
                                        s.set_value(d.target_select_args, w, c);
                                    });
                                    fill_regex.update(c, |s, c| {
                                        s.set_value(d.list_parser.line_regex, w, c);
                                    });
                                    fill_loader.update(c, |s, c| {
                                        s.set_value(d.list_parser.loader_modes.join(", "), w, c);
                                    });
                                    fill_maskrom.update(c, |s, c| {
                                        s.set_value(d.list_parser.maskrom_modes.join(", "), w, c);
                                    });
                                    fill_exclude.update(c, |s, c| {
                                        s.set_value(
                                            d.list_parser.exclude_vid_pids.join(", "),
                                            w,
                                            c,
                                        );
                                    });
                                    fill_markers.update(c, |s, c| {
                                        s.set_value(d.no_device_markers.join(", "), w, c);
                                    });
                                    fill_empty_serial.update(c, |v, c| {
                                        *v = d.list_parser.maskrom_requires_empty_serial;
                                        c.notify();
                                    });
                                }),
                        ),
                )
                .child(
                    div()
                        .id("flash-preset-dlg-scroll")
                        .max_h(px(480.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .pr(px(4.))
                        .child(
                            div()
                                .grid()
                                .grid_cols(2)
                                .gap(px(10.))
                                .child(field(
                                    i18n::label("presetName"),
                                    Input::new(&name_s).w_full(),
                                    None,
                                    p,
                                ))
                                .child(field(
                                    i18n::label("presetExe"),
                                    Input::new(&exe_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                )),
                        )
                        .child(subtle(i18n::label("presetCmdHint"), p))
                        .child(
                            div()
                                .grid()
                                .grid_cols(3)
                                .gap(px(10.))
                                .child(field(
                                    i18n::label("presetTestArgs"),
                                    Input::new(&test_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                ))
                                .child(field(
                                    i18n::label("presetListArgs"),
                                    Input::new(&list_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                ))
                                .child(field(
                                    i18n::label("presetRebootArgs"),
                                    Input::new(&reboot_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                )),
                        )
                        .child(
                            div()
                                .grid()
                                .grid_cols(2)
                                .gap(px(10.))
                                .child(field(
                                    i18n::label("presetFlashArgs"),
                                    Input::new(&flash_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                ))
                                .child(field(
                                    i18n::label("presetTargetSelectArgs"),
                                    Input::new(&target_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                )),
                        )
                        .child(
                            div()
                                .mt(px(4.))
                                .pt(px(8.))
                                .border_t_1()
                                .border_color(p.line)
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(i18n::label("presetParserSection")),
                                )
                                .child(field(
                                    i18n::label("presetLineRegex"),
                                    Input::new(&regex_s).w_full().font_family(MONO_FONT),
                                    None,
                                    p,
                                ))
                                .child(
                                    div()
                                        .grid()
                                        .grid_cols(2)
                                        .gap(px(10.))
                                        .child(field(
                                            i18n::label("presetLoaderModes"),
                                            Input::new(&loader_s).w_full().font_family(MONO_FONT),
                                            Some(i18n::label("presetListSepHint")),
                                            p,
                                        ))
                                        .child(field(
                                            i18n::label("presetMaskromModes"),
                                            Input::new(&maskrom_s).w_full().font_family(MONO_FONT),
                                            Some(i18n::label("presetListSepHint")),
                                            p,
                                        )),
                                )
                                .child(field(
                                    i18n::label("presetExcludeVidPids"),
                                    Input::new(&exclude_s).w_full().font_family(MONO_FONT),
                                    Some(i18n::label("presetListSepHint")),
                                    p,
                                ))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .py(px(2.))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(p.text)
                                                .child(i18n::label("presetMaskromEmptySerial")),
                                        )
                                        .child(
                                            Switch::new("preset-maskrom-empty-serial")
                                                .checked(require_empty)
                                                .on_click(move |checked, _, c| {
                                                    es_toggle.update(c, |v, c| {
                                                        *v = *checked;
                                                        c.notify();
                                                    });
                                                }),
                                        ),
                                )
                                .child(field(
                                    i18n::label("presetNoDeviceMarkers"),
                                    Input::new(&markers_s).w_full().font_family(MONO_FONT),
                                    Some(i18n::label("presetListSepHint")),
                                    p,
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .pt(px(6.))
                        .child(
                            Button::new("preset-dlg-cancel")
                                .label(i18n::label("cancel"))
                                .on_click(|_, w, c| w.close_dialog(c)),
                        )
                        .child(
                            Button::new("preset-dlg-save")
                                .primary()
                                .label(i18n::label("save"))
                                .on_click(move |_, w, c| {
                                    let draft = FlashToolPreset {
                                        id: String::new(),
                                        name: ns.read(c).value().trim().to_owned(),
                                        executable: es.read(c).value().trim().to_owned(),
                                        test_args: ts.read(c).value().trim().to_owned(),
                                        list_args: ls.read(c).value().trim().to_owned(),
                                        reboot_args: rs.read(c).value().trim().to_owned(),
                                        flash_args: fs.read(c).value().trim().to_owned(),
                                        target_select_args: tgs.read(c).value().trim().to_owned(),
                                        list_parser: FlashListParser {
                                            line_regex: rgs.read(c).value().trim().to_owned(),
                                            loader_modes: split_csv(&lds.read(c).value()),
                                            maskrom_modes: split_csv(&mks.read(c).value()),
                                            exclude_vid_pids: split_csv(&exs.read(c).value()),
                                            maskrom_requires_empty_serial: *ess.read(c),
                                        },
                                        no_device_markers: split_csv(&mrs.read(c).value()),
                                    };
                                    w.close_dialog(c);
                                    let _ = v_save.update(c, |this, c| {
                                        this.save_flash_preset(draft);
                                        c.notify();
                                    });
                                }),
                        ),
                ),
        )
    });
}

/// Render USB Debug tools configuration (ADB path + installer, HDC path).
pub fn render_usb_debug(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let adb_val = w.settings_input_value(In::AdbExe);
    let hdc_val = w.settings_input_value(In::HdcExe);
    let adb_input = w.settings_text_field(In::AdbExe, &adb_val, "adb", true, p, window, cx);
    let hdc_input = w.settings_text_field(In::HdcExe, &hdc_val, "hdc", true, p, window, cx);

    let adb_panel = settings_panel(
        "usb",
        "ADB",
        None,
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(field(
                i18n::label("debugExecutable"),
                adb_input,
                Some("adb devices -l"),
                p,
            ))
            .child(tool_install_controls(w, "adb", p, cx)),
        p,
    );
    let hdc_panel = settings_panel(
        "usb",
        "HDC",
        None,
        field(
            i18n::label("debugExecutable"),
            hdc_input,
            Some("hdc list targets"),
            p,
        ),
        p,
    );

    div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.))
        .mx_auto()
        .w_full()
        .pb(px(12.))
        .child(
            div().pb(px(8.)).child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight(650.0))
                    .text_color(p.text)
                    .child(i18n::label("usbDebugTitle")),
            ),
        )
        .child(adb_panel)
        .child(hdc_panel)
        .child(
            div().pt(px(10.)).flex().justify_end().child(
                btn(
                    "save-usb-tools",
                    i18n::label("saveDebugTools"),
                    BtnVariant::Primary,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.save_usb_tools();
                    cx.notify();
                })),
            ),
        )
}

/// Render standalone Tool Downloads page (`tools_download_panel` + `proxy_panel`).
pub fn render_tool_downloads(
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
                    .child(i18n::label("toolsDownload")),
            ),
        )
        .child(tools_download_panel(w, p, window, cx))
        .child(proxy_panel(w, p, window, cx))
}

fn static_tool_spec_id(id: &str) -> Option<&'static str> {
    match id {
        "adb" => Some("adb"),
        "ffmpeg" => Some("ffmpeg"),
        "goose" => Some("goose"),
        _ => None,
    }
}

fn tools_download_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut body = div().flex().flex_col();
    let rows: Vec<ToolStatusDto> = w.tools_status.clone();
    let total_rows = rows.len();

    if total_rows == 0 {
        body = body.child(subtle(
            "No downloadable tool catalog loaded from server.",
            p,
        ));
    }

    for (idx, row) in rows.iter().enumerate() {
        let last_row = idx + 1 == total_rows;
        let Some(spec_id) = static_tool_spec_id(&row.id) else {
            continue;
        };
        let live = w.settings_ui.tool_progress.get(spec_id).copied();
        let busy_here = row.installing || live.is_some();
        let (bytes, total) = live.unwrap_or((row.bytes_received, row.bytes_total));

        let mut status_color = p.muted;
        let status = if busy_here {
            status_color = p.accent;
            if let Some(pct) = progress_percent(bytes, total) {
                i18n::message("toolDownloading", &[("pct", &pct.to_string())])
            } else {
                i18n::message("toolDownloadingBytes", &[("bytes", &format_bytes(bytes))])
            }
        } else if row.installed {
            status_color = p.accent;
            if let Some(path) = row.effective_path.as_deref() {
                format!("{} · {path}", i18n::label("toolInstalled"))
            } else {
                i18n::label("toolInstalled").to_owned()
            }
        } else {
            i18n::label("toolStatusNotInstalled").to_owned()
        };

        let mut left = div().flex().flex_col().gap(px(3.)).min_w_0().flex_1();
        left = left
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight(600.0))
                    .font_family(MONO_FONT)
                    .text_color(p.text)
                    .child(SharedString::from(format!("{} ({})", row.id, row.version))),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(status_color)
                    .child(SharedString::from(status)),
            );
        if busy_here && let Some(pct) = progress_percent(bytes, total) {
            let bar_width = px(125.0);
            let fill_w = (bar_width * (f32::from(pct) / 100.0)).max(px(2.0));
            left = left.child(
                div()
                    .w(bar_width)
                    .h(px(4.0))
                    .mt(px(2.0))
                    .rounded(px(2.0))
                    .bg(p.raised)
                    .overflow_hidden()
                    .child(div().w(fill_w).h_full().rounded(px(2.0)).bg(p.accent)),
            );
        }

        let source_in = In::ToolDownloadUrl(spec_id);
        let source_val = w.settings_input_value(source_in);
        let source_field =
            w.settings_text_field(source_in, &source_val, "https://...", true, p, window, cx);
        let source = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(6.))
            .child(div().min_w_0().flex_1().child(source_field))
            .child(
                div().flex_none().child(
                    btn(
                        SharedString::from(format!("tool-save-url-{spec_id}")),
                        i18n::label("save"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.save_tool_download_url(spec_id);
                        cx.notify();
                    })),
                ),
            );

        let mut buttons = div().flex().flex_none().items_center().gap(px(6.0));
        if busy_here {
            buttons = buttons.child(
                btn(
                    SharedString::from(format!("tool-cancel-{spec_id}")),
                    i18n::label("toolBtnCancel"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.cancel_tool_install(spec_id);
                    cx.notify();
                })),
            );
        } else if row.installed {
            buttons = buttons
                .child(
                    btn(
                        SharedString::from(format!("tool-update-{spec_id}")),
                        i18n::label("toolBtnUpdate"),
                        BtnVariant::TinyPrimary,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.install_tool(spec_id, true);
                        cx.notify();
                    })),
                )
                .child(
                    btn(
                        SharedString::from(format!("tool-redownload-{spec_id}")),
                        i18n::label("toolBtnRedownload"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.install_tool(spec_id, true);
                        cx.notify();
                    })),
                );
        } else {
            buttons = buttons.child(
                btn(
                    SharedString::from(format!("tool-download-{spec_id}")),
                    i18n::label("toolBtnDownload"),
                    BtnVariant::TinyPrimary,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.install_tool(spec_id, false);
                    cx.notify();
                })),
            );
        }

        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(14.0))
                .py(px(12.0))
                .when(!last_row, |el| el.border_b_1().border_color(p.line))
                .child(left.flex_none().w(px(180.)))
                .child(source)
                .child(buttons),
        );
    }

    settings_panel("download", i18n::label("toolsDownload"), None, body, p)
}

fn proxy_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mode = w
        .settings_ui
        .tool_proxy_mode_draft
        .unwrap_or(w.settings.tools.download.proxy.mode);
    let options = vec![
        (i18n::label("proxyModeOff").to_owned(), 0),
        (i18n::label("proxyModeEnv").to_owned(), 1),
        (i18n::label("proxyModeCustom").to_owned(), 2),
    ];
    let selected = match mode {
        DownloadProxyMode::Off => 0,
        DownloadProxyMode::Env => 1,
        DownloadProxyMode::Custom => 2,
    };
    let select = w.settings_select_field(
        "tool-proxy-mode",
        options[selected].0.clone(),
        options,
        Some(selected),
        std::sync::Arc::new(|this, value, _, cx| {
            this.settings_ui.tool_proxy_mode_draft = Some(match value {
                0 => DownloadProxyMode::Off,
                1 => DownloadProxyMode::Env,
                _ => DownloadProxyMode::Custom,
            });
            cx.notify();
        }),
        p,
        cx,
    );

    let mut body = div().flex().flex_col().gap(px(8.)).child(setting_row(
        i18n::label("proxyMode"),
        "",
        div().flex_none().w(px(214.0)).child(select),
        p,
    ));

    if mode == DownloadProxyMode::Custom {
        let proxy_val = w.settings_input_value(In::ProxyUrl);
        let url_input = w.settings_text_field(
            In::ProxyUrl,
            &proxy_val,
            i18n::label("proxyUrlPlaceholder"),
            true,
            p,
            window,
            cx,
        );
        body = body.child(field(i18n::label("proxyUrlLabel"), url_input, None, p));
    }

    body = body.child(
        div().flex().items_center().pt(px(4.)).child(
            btn(
                "save-tool-proxy",
                i18n::label("saveProxy"),
                BtnVariant::TinyPrimary,
                p,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_tool_proxy();
                cx.notify();
            })),
        ),
    );
    settings_panel("network", i18n::label("proxyTitle"), None, body, p)
}

impl Workbench {
    pub(crate) fn cancel_tool_install(&mut self, tool_id: &str) {
        if !self.is_live() {
            return;
        }
        if let Err(err) = self.core.tools_cancel(tool_id) {
            self.status_toast = Some(format!("Cancel failed: {err}"));
        } else {
            self.settings_ui.tool_progress.remove(tool_id);
            self.refresh_tools_status();
        }
    }

    pub(crate) fn save_tool_download_url(&mut self, tool_id: &str) {
        let raw = self.settings_input_value(In::ToolDownloadUrl(match tool_id {
            "adb" => "adb",
            "ffmpeg" => "ffmpeg",
            "goose" => "goose",
            _ => return,
        }));
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with("http://")
            && !trimmed.starts_with("https://")
        {
            self.status_toast = Some("Custom download URL must use http:// or https://".to_owned());
            return;
        }
        let mut next = self.settings.clone();
        if trimmed.is_empty() {
            next.tools.download.urls.remove(tool_id);
        } else {
            next.tools
                .download
                .urls
                .insert(tool_id.to_owned(), trimmed.to_owned());
        }
        self.persist_settings(next);
        self.form.drafts.remove(&In::ToolDownloadUrl(match tool_id {
            "adb" => "adb",
            "ffmpeg" => "ffmpeg",
            _ => "goose",
        }));
        self.status_toast = Some(format!("Saved download source for {tool_id}"));
    }

    pub(crate) fn save_tool_proxy(&mut self) {
        let mode = self
            .settings_ui
            .tool_proxy_mode_draft
            .take()
            .unwrap_or(self.settings.tools.download.proxy.mode);
        let url = self.settings_input_value(In::ProxyUrl).trim().to_owned();
        if mode == DownloadProxyMode::Custom
            && !url.starts_with("http://")
            && !url.starts_with("https://")
            && !url.starts_with("socks5://")
            && !url.starts_with("socks5h://")
        {
            self.status_toast = Some(
                "Custom proxy URL must use http://, https://, socks5://, or socks5h://".to_owned(),
            );
            return;
        }
        let mut next = self.settings.clone();
        next.tools.download.proxy.mode = mode;
        if mode == DownloadProxyMode::Custom {
            next.tools.download.proxy.url = url;
        }
        self.persist_settings(next);
        self.form.drafts.remove(&In::ProxyUrl);
        self.status_toast = Some(i18n::label("proxySaved").to_owned());
    }

    pub(crate) fn save_usb_tools(&mut self) {
        let adb = self.settings_input_value(In::AdbExe).trim().to_owned();
        let hdc = self.settings_input_value(In::HdcExe).trim().to_owned();
        let mut next = self.settings.clone();
        next.tools.adb_executable = if adb.is_empty() {
            "adb".to_owned()
        } else {
            adb
        };
        next.tools.hdc_executable = if hdc.is_empty() {
            "hdc".to_owned()
        } else {
            hdc
        };
        self.persist_settings(next);
        self.form.drafts.remove(&In::AdbExe);
        self.form.drafts.remove(&In::HdcExe);
        self.refresh_tools_status();
        self.request_adb_refresh();
        self.status_toast = Some(i18n::label("debugToolsSaved").to_owned());
    }

    pub(crate) fn save_flash_preset(&mut self, mut draft: FlashToolPreset) {
        if draft.name.trim().is_empty() || draft.executable.trim().is_empty() {
            self.status_toast = Some("Preset name and executable cannot be empty".to_owned());
            return;
        }
        let mut next = self.settings.clone();
        if let Some(editing_id) = self.settings_ui.preset_editor_id.take()
            && let Some(existing) = next.flash_tools.iter_mut().find(|p| p.id == editing_id)
        {
            draft.id = editing_id;
            *existing = draft;
        } else {
            draft.id = format!("preset-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            next.flash_tools.push(draft);
        }
        self.persist_settings(next);
    }

    pub(crate) fn run_flash_preset_probe(&mut self, id: &str, executable: &str, test_args: &str) {
        if !self.is_live() {
            return;
        }
        let result = self
            .core
            .flash_test_preset(executable, test_args)
            .map(|r| (r.exit_code, u128::from(r.elapsed_ms), r.stdout, r.stderr))
            .map_err(|e| e.to_string());
        self.settings_ui
            .flash_probe_outputs
            .insert(id.to_owned(), result);
    }
}
