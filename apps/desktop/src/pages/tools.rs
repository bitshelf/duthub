//! Built-in tool downloads (live byte progress & proxy policy), Flash tool presets,
//! and USB Debug (ADB / HDC) executable settings.

use duthub_core::model::{DownloadProxyMode, FlashDriverKind, FlashToolPreset};
use duthub_proto::dto::ToolStatusDto;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{Disableable, WindowExt};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::components::{BtnVariant, btn, field, subtle};
use crate::i18n;
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::{setting_row, settings_panel};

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

/// Localized display label for a built-in [`FlashDriverKind`].
fn flash_driver_label(kind: FlashDriverKind) -> String {
    match kind {
        FlashDriverKind::RockchipUpgradeTool => {
            i18n::label("flashDriverRockchipUpgradeTool").to_owned()
        }
        // `FlashDriverKind` is non-exhaustive; show future variants by id.
        _ => kind.id().to_owned(),
    }
}

/// Render Flash Tool presets page (`Flash` tab in Settings) using a Master-Detail layout.
pub fn render_flash_tools(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let preset_count = w.settings.flash_tools.len();
    if preset_count > 0 && w.settings_ui.flash_preset_selected >= preset_count {
        w.settings_ui.flash_preset_selected = preset_count - 1;
        w.settings_ui.flash_preset_draft = None;
    }
    let saved_preset = w
        .settings
        .flash_tools
        .get(w.settings_ui.flash_preset_selected)
        .cloned();
    let edit_preset = match (&w.settings_ui.flash_preset_draft, &saved_preset) {
        (Some(draft), Some(saved)) if draft.id == saved.id => Some(draft.clone()),
        _ => saved_preset.clone(),
    };
    let dirty = matches!((&edit_preset, &saved_preset), (Some(a), Some(b)) if a != b);
    let saved_id = saved_preset.as_ref().map(|pr| pr.id.clone());

    let mut list = div().flex().flex_col().w(px(220.)).flex_none().child(
        div()
            .px(px(10.))
            .pb(px(6.))
            .text_size(px(10.5))
            .font_family(MONO_FONT)
            .text_color(p.faint)
            .child(i18n::label("flashPresets")),
    );
    for (index, preset) in w.settings.flash_tools.iter().enumerate() {
        let active = index == w.settings_ui.flash_preset_selected;
        let here_dirty = active && dirty;
        let subtitle = if preset.executable.trim().is_empty() {
            preset.driver.soc_vendor().to_owned()
        } else {
            format!("{} · {}", preset.driver.soc_vendor(), preset.executable)
        };
        list = list.child(
            div()
                .id(SharedString::from(format!("flash-preset-row-{index}")))
                .test_support()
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
                    if this.settings_ui.flash_preset_selected != index {
                        this.settings_ui.flash_preset_selected = index;
                        this.settings_ui.flash_preset_draft = None;
                        this.form.reset_field(In::FlashPresetName);
                        this.form.reset_field(In::FlashPresetExe);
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
                                .child(SharedString::from(preset.name.clone())),
                        )
                        .when(here_dirty, |row| {
                            row.child(div().flex_none().size(px(6.)).rounded(px(3.)).bg(p.accent))
                        }),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(MONO_FONT)
                        .text_color(p.faint)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(SharedString::from(subtitle)),
                ),
        );
    }
    list = list.child(
        div()
            .id("flash-preset-add")
            .test_support()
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
                let mut next = this.settings.clone();
                let short_id = &uuid::Uuid::new_v4().simple().to_string()[..8];
                let mut preset = FlashToolPreset::for_driver(FlashDriverKind::RockchipUpgradeTool);
                preset.id = format!("preset-{short_id}");
                next.flash_tools.push(preset);
                let new_index = next.flash_tools.len() - 1;
                if this.try_persist_settings(next).is_ok() {
                    this.settings_ui.flash_preset_selected = new_index;
                    this.settings_ui.flash_preset_draft = None;
                    this.form.reset_field(In::FlashPresetName);
                    this.form.reset_field(In::FlashPresetExe);
                }
                cx.notify();
            }))
            .child(
                crate::icons::icon("plus")
                    .size(px(14.))
                    .text_color(p.accent),
            )
            .child(i18n::label("addFlashTool")),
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

    if let Some(edit) = edit_preset {
        let name_input = w.conn_text_field(
            In::FlashPresetName,
            &edit.name,
            "upgrade_tool",
            false,
            p,
            window,
            cx,
        );
        let exe_input = w.conn_text_field(
            In::FlashPresetExe,
            &edit.executable,
            edit.driver.default_executable(),
            true,
            p,
            window,
            cx,
        );
        let driver_label = flash_driver_label(edit.driver);
        let driver_options: Vec<(String, usize)> = FlashDriverKind::ALL
            .iter()
            .copied()
            .enumerate()
            .map(|(index, kind)| (flash_driver_label(kind), index))
            .collect();
        let driver_selected = FlashDriverKind::ALL
            .iter()
            .position(|kind| *kind == edit.driver);
        let driver_select = w.conn_select_field(
            "flash-preset-driver",
            driver_label,
            driver_options,
            driver_selected,
            std::sync::Arc::new(|this, index, _, cx| {
                if let Some(kind) = FlashDriverKind::ALL.get(index).copied()
                    && let Some(saved) = this
                        .settings
                        .flash_tools
                        .get(this.settings_ui.flash_preset_selected)
                        .cloned()
                {
                    let draft = match &mut this.settings_ui.flash_preset_draft {
                        Some(existing) if existing.id == saved.id => existing,
                        slot => slot.insert(saved),
                    };
                    draft.driver = kind;
                }
                cx.notify();
            }),
            p,
            cx,
        );

        let extensions = edit.driver.allowed_image_extensions().join(", ");
        let soc_vendor = edit.driver.soc_vendor();
        let probe_id = edit.id.clone();
        let probe_driver = edit.driver;
        let probe_exe = edit.executable.clone();
        let list_id = edit.id.clone();
        let list_driver = edit.driver;
        let list_exe = edit.executable.clone();
        let can_run = !edit.executable.trim().is_empty() && w.is_live();
        let probe_out = w.settings_ui.flash_probe_outputs.get(&edit.id).cloned();

        detail = detail
            .child(setting_row(
                i18n::label("presetName"),
                "",
                div().w(px(280.)).child(name_input),
                p,
            ))
            .child(setting_row(
                i18n::label("flashDriver"),
                i18n::label("flashDriverHint"),
                div().w(px(280.)).child(driver_select),
                p,
            ))
            .child(
                div()
                    .my(px(6.))
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .text_color(p.muted)
                                    .child(i18n::label("flashDriverExtensions")),
                            )
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_color(p.text)
                                    .child(SharedString::from(extensions)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.5))
                            .child(
                                div()
                                    .text_color(p.muted)
                                    .child(i18n::label("flashDriverVendor")),
                            )
                            .child(
                                div()
                                    .font_family(MONO_FONT)
                                    .text_color(p.text)
                                    .child(SharedString::from(soc_vendor)),
                            ),
                    ),
            )
            .child(setting_row(
                i18n::label("presetExe"),
                i18n::label("flashExeHint"),
                div()
                    .w(px(280.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(exe_input)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                btn(
                                    "flash-preset-probe-btn",
                                    i18n::label("flashProbeRun"),
                                    BtnVariant::Tiny,
                                    p,
                                )
                                .disabled(!can_run)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.run_flash_preset_probe(
                                            &probe_id,
                                            probe_driver,
                                            &probe_exe,
                                        );
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                btn(
                                    "flash-preset-list-btn",
                                    i18n::label("flashListAction"),
                                    BtnVariant::Tiny,
                                    p,
                                )
                                .disabled(!can_run)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.run_flash_preset_list(
                                            &list_id,
                                            list_driver,
                                            &list_exe,
                                        );
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
                p,
            ));

        if let Some(res) = probe_out {
            let mut output = div()
                .mt(px(8.))
                .rounded(px(8.))
                .border_1()
                .border_color(p.line)
                .bg(p.term)
                .p(px(11.))
                .text_size(px(11.5));
            match res {
                Ok((exit_code, elapsed_ms, stdout, stderr)) => {
                    let code = exit_code.map_or_else(|| "—".to_owned(), |c| c.to_string());
                    output = output.child(div().text_color(p.muted).child(i18n::message(
                        "flashProbeExit",
                        &[("code", &code), ("elapsed", &elapsed_ms.to_string())],
                    )));
                    let mut streams = div()
                        .id(SharedString::from(format!("preset-output-{}", edit.id)))
                        .mt(px(6.))
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .font_family(MONO_FONT)
                        .text_color(p.text);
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
            detail = detail.child(output);
        }

        detail = detail.child(
            div()
                .pt(px(16.))
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .id("flash-preset-delete")
                        .test_support()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(6.))
                        .text_size(px(12.))
                        .text_color(p.red)
                        .cursor_pointer()
                        .hover(|el| el.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(id) = saved_id.clone() {
                                if let Some(dut) = this
                                    .duts_file
                                    .duts
                                    .iter()
                                    .find(|dut| dut.flash.preset_id.as_deref() == Some(id.as_str()))
                                {
                                    this.status_toast = Some(i18n::message(
                                        "flashToolInUse",
                                        &[("dut", dut.name.as_str())],
                                    ));
                                    cx.notify();
                                    return;
                                }
                                let view = cx.entity().downgrade();
                                window.open_dialog(cx, move |dialog, _, _| {
                                    let v = view.clone();
                                    let del = id.clone();
                                    dialog.width(px(380.)).child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(12.))
                                            .child(i18n::label("deleteFlashTool"))
                                            .child(
                                                div()
                                                    .flex()
                                                    .justify_end()
                                                    .gap(px(8.))
                                                    .child(
                                                        Button::new("fp-del-cancel")
                                                            .label(i18n::label("cancel"))
                                                            .on_click(|_, w, c| w.close_dialog(c)),
                                                    )
                                                    .child(
                                                        Button::new("fp-del-ok")
                                                            .danger()
                                                            .label(i18n::label("delete"))
                                                            .on_click(move |_, w, c| {
                                                                w.close_dialog(c);
                                                                // Ignore Err if the workbench entity was already dropped.
                                                                let _ = v.update(c, |this, c| {
                                                                    let mut next =
                                                                        this.settings.clone();
                                                                    next.flash_tools
                                                                        .retain(|pr| pr.id != del);
                                                                    if this
                                                                        .try_persist_settings(next)
                                                                        .is_ok()
                                                                    {
                                                                        this.settings_ui
                                                                            .flash_probe_outputs
                                                                            .remove(&del);
                                                                        this.settings_ui
                                                                            .flash_preset_draft =
                                                                            None;
                                                                        if this
                                                                            .settings_ui
                                                                            .flash_preset_selected
                                                                            >= this
                                                                                .settings
                                                                                .flash_tools
                                                                                .len()
                                                                        {
                                                                            this.settings_ui
                                                                                .flash_preset_selected =
                                                                                this.settings
                                                                                    .flash_tools
                                                                                    .len()
                                                                                    .saturating_sub(
                                                                                        1,
                                                                                    );
                                                                        }
                                                                        this.form.reset_field(
                                                                            In::FlashPresetName,
                                                                        );
                                                                        this.form.reset_field(
                                                                            In::FlashPresetExe,
                                                                        );
                                                                    }
                                                                    c.notify();
                                                                });
                                                            }),
                                                    ),
                                            ),
                                    )
                                });
                            }
                        }))
                        .child(i18n::label("deleteFlashTool")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("flash-preset-revert")
                                .test_support()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(6.))
                                .text_size(px(12.))
                                .text_color(if dirty { p.muted } else { p.faint })
                                .cursor_pointer()
                                .when(dirty, |el| el.hover(|s| s.bg(p.hover).text_color(p.text)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.settings_ui.flash_preset_draft = None;
                                    this.form.reset_field(In::FlashPresetName);
                                    this.form.reset_field(In::FlashPresetExe);
                                    cx.notify();
                                }))
                                .child(i18n::label("revertChanges")),
                        )
                        .child(
                            btn(
                                "flash-preset-save",
                                i18n::label("saveFlashTool"),
                                BtnVariant::Primary,
                                p,
                            )
                            .disabled(!dirty)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_active_flash_preset();
                                cx.notify();
                            })),
                        ),
                ),
        );
    } else {
        detail = detail.child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .py(px(24.))
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.muted)
                        .child(i18n::label("noFlashPresets")),
                )
                .child(subtle(i18n::label("addAFlashToolToBind"), p)),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(14.))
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
        )
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(16.))
                .child(list)
                .child(detail),
        )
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

    pub(crate) fn save_active_flash_preset(&mut self) {
        let Some(draft) = self.settings_ui.flash_preset_draft.as_ref() else {
            return;
        };
        let draft_id = draft.id.clone();
        let name = draft.name.trim().to_owned();
        let executable = draft.executable.trim().to_owned();
        let driver = draft.driver;
        if name.is_empty() || executable.is_empty() {
            self.status_toast = Some(i18n::label("flashToolIncomplete").to_owned());
            return;
        }
        let mut next = self.settings.clone();
        let Some(slot) = next.flash_tools.iter_mut().find(|pr| pr.id == draft_id) else {
            self.settings_ui.flash_preset_draft = None;
            return;
        };
        slot.name = name;
        slot.executable = executable;
        slot.driver = driver;
        if self.try_persist_settings(next).is_ok() {
            self.settings_ui.flash_preset_draft = None;
            self.status_toast = Some(i18n::label("saved").to_owned());
        }
    }

    pub(crate) fn run_flash_preset_probe(
        &mut self,
        id: &str,
        driver: FlashDriverKind,
        executable: &str,
    ) {
        if !self.is_live() {
            return;
        }
        let result = self
            .core
            .flash_test_preset(driver, executable)
            .map(|r| (r.exit_code, u128::from(r.elapsed_ms), r.stdout, r.stderr))
            .map_err(|e| e.to_string());
        self.settings_ui
            .flash_probe_outputs
            .insert(id.to_owned(), result);
    }

    pub(crate) fn run_flash_preset_list(
        &mut self,
        id: &str,
        driver: FlashDriverKind,
        executable: &str,
    ) {
        if !self.is_live() {
            return;
        }
        let result = self
            .core
            .flash_list_driver(driver, executable)
            .map(|r| (r.exit_code, u128::from(r.elapsed_ms), r.stdout, r.stderr))
            .map_err(|e| e.to_string());
        self.settings_ui
            .flash_probe_outputs
            .insert(id.to_owned(), result);
    }
}
