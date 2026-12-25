//! Serial port Settings page: prompt highlight rules CRUD + live preview,
//! keyboard enter/backspace mappings, cursor appearance/effects, text selection
//! behavior and colors, scrolling controls, and terminal scrollback buffer.

use duthub_core::model::{
    AGENT_COMMAND_MARKER, CursorBlinkSpeed, CursorShader, MAX_CURSOR_BLINK_INTERVAL_MS,
    MAX_CURSOR_THICKNESS, MAX_SCROLL_SPEED_MULTIPLIER, MIN_CURSOR_BLINK_INTERVAL_MS,
    MIN_CURSOR_THICKNESS, MIN_SCROLL_SPEED_MULTIPLIER, PromptRule, SerialBackspace,
    SerialEnterEnding, TerminalCursorStyle, is_valid_agent_command_marker,
};
use gpui_kit::component::color_picker::{ColorPickerEvent, ColorPickerState, ColorSelect};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement,
    Rgba, SharedString, StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::components::{BtnVariant, btn, chip, field, icon_btn, subtle, toggle};
use crate::highlight::{RowMatches, compile_prompt_rules, row_segments_with_selection};
use crate::i18n::{self, Lang};
use crate::inputs::In;
use crate::terminal_view::{resolve_selection_colors, terminal_selection_bg};
use crate::theme::{MONO_FONT, Palette, format_hex_rgba, parse_hex_color};
use crate::workbench::Workbench;

use super::{BoundColorPicker, BoundSlider, setting_row, settings_panel};

const FONT_FAMILIES: &[(&str, Option<&str>)] = &[
    ("Default", None),
    ("Cascadia Mono", Some("Cascadia Mono")),
    ("JetBrains Mono", Some("JetBrains Mono")),
    ("Consolas", Some("Consolas")),
];

/// Render the Terminal Settings page.
pub fn render_serial_settings(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let mut page = div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.))
        .mx_auto()
        .w_full()
        .pb(px(22.));
    page = page.child(
        div()
            .pb(px(10.))
            .child(
                div()
                    .text_size(px(21.))
                    .font_weight(FontWeight(650.0))
                    .text_color(p.text)
                    .child(i18n::label("terminalTitle")),
            )
            .child(
                div()
                    .mt(px(2.))
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .child(i18n::label("serialSub")),
            ),
    );

    div().child(page).child(
        div()
            .flex()
            .flex_col()
            .child(terminal_font_panel(w, p, cx))
            .child(prompt_rules_panel(w, p, window, cx))
            .child(keyboard_panel(w, p, cx))
            .child(cursor_panel(w, p, window, cx))
            .child(selection_panel(w, p, cx))
            .child(selection_colors_panel(w, p, window, cx))
            .child(scrolling_panel(w, p, window, cx))
            .child(buffer_panel(w, p, window, cx)),
    )
}

#[must_use]
pub fn default_prompt_rule_description(lang: Lang, regex: &str) -> &'static str {
    let key = match regex {
        PromptRule::USER_HOST_PATTERN => "promptRuleUserHost",
        PromptRule::ANDROID_HOST_PATTERN => "promptRuleAndroidHost",
        PromptRule::PATH_PATTERN => "promptRulePath",
        PromptRule::SUFFIX_PATTERN => "promptRuleSuffix",
        _ if PromptRule::is_builtin_agent_command_pattern(regex) => "promptRuleAgentCommand",
        _ => "promptRuleCustom",
    };
    i18n::t(lang, key)
}

fn rule_display_description(lang: Lang, rule: &PromptRule) -> &str {
    rule.description
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| default_prompt_rule_description(lang, &rule.regex))
}

fn color_swatch(color: &str, p: &'static Palette) -> Div {
    let bg = parse_hex_color(color).unwrap_or(p.accent);
    div()
        .size(px(12.))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(p.border)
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

fn prompt_rules_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut rules = w.settings.serial.highlight_rules.clone();
    if rules.is_empty() {
        rules = w.settings.serial.default_highlight_rules();
    }
    let marker_val = w.settings_input_value(In::SerialAgentMarker);
    let marker_input = w.settings_text_field(
        In::SerialAgentMarker,
        &marker_val,
        AGENT_COMMAND_MARKER,
        true,
        p,
        window,
        cx,
    );
    let active_marker = w
        .settings
        .serial
        .effective_agent_command_marker()
        .to_owned();
    let selected = w
        .settings_ui
        .serial_rule_selected
        .min(rules.len().saturating_sub(1));

    let mut body = div().flex().flex_col().child(setting_row(
        i18n::label("agentCommandMarker"),
        i18n::label("agentCommandMarkerHint"),
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().w(px(160.)).child(marker_input))
            .child(
                btn(
                    "save-serial-agent-marker",
                    i18n::label("save"),
                    BtnVariant::Primary,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.save_serial_agent_marker();
                    cx.notify();
                })),
            ),
        p,
    ));
    if rules.is_empty() {
        body = body.child(
            div()
                .py(px(10.))
                .text_size(px(12.))
                .text_color(p.muted)
                .child(i18n::label("serialNoRules")),
        );
    }

    for (idx, rule) in rules.iter().enumerate() {
        let description = rule_display_description(w.lang, rule).to_owned();
        let active = idx == selected;
        let summary = if rule.regex.trim().is_empty() {
            i18n::label("serialEmptyRule").to_owned()
        } else {
            rule.regex.clone()
        };
        body = body.child(
            div()
                .id(SharedString::from(format!("serial-rule-row-{idx}")))
                .flex()
                .items_center()
                .gap(px(10.))
                .w_full()
                .py(px(8.))
                .px(px(10.))
                .rounded(px(8.))
                .when(active, |el| el.bg(p.hover))
                .hover(|s| s.bg(p.hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_serial_rule(idx);
                    cx.notify();
                }))
                .child(color_swatch(&rule.color, p))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_size(px(12.5))
                        .font_family(MONO_FONT)
                        .text_color(if rule.enabled { p.text } else { p.muted })
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(p.muted)
                                .child(description),
                        )
                        .child(SharedString::from(summary)),
                )
                .child(
                    Switch::new(SharedString::from(format!("serial-rule-en-{idx}")))
                        .checked(rule.enabled)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.set_serial_rule_enabled(idx, *checked);
                            cx.notify();
                        })),
                )
                .child(
                    icon_btn(SharedString::from(format!("serial-rule-del-{idx}")), "x", p)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.delete_serial_rule(idx);
                            cx.notify();
                        })),
                ),
        );
    }

    body = body.child(
        div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .pt(px(8.))
            .child(
                btn(
                    "serial-rule-add",
                    i18n::label("serialAddRule"),
                    BtnVariant::Normal,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.add_serial_rule();
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "serial-rule-reset",
                    i18n::label("restoreDefault"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.reset_highlight_rules();
                    this.settings_ui.serial_rule_selected = 0;
                    this.form.drafts.remove(&In::SerialRuleDescription);
                    this.form.drafts.remove(&In::SerialRuleRegex);
                    cx.notify();
                })),
            ),
    );

    if let Some(rule) = rules.get(selected).cloned() {
        let regex = rule.regex.clone();
        let color = rule.color.clone();
        let description = rule_display_description(w.lang, &rule).to_owned();
        let default_description = default_prompt_rule_description(w.lang, &regex);
        let desc_field = w.settings_text_field(
            In::SerialRuleDescription,
            &description,
            default_description,
            false,
            p,
            window,
            cx,
        );
        let regex_field = w.settings_text_field(
            In::SerialRuleRegex,
            &regex,
            r"(?i)(error|fail|panic)",
            true,
            p,
            window,
            cx,
        );
        body = body
            .child(field(i18n::label("regexDescription"), desc_field, None, p))
            .child(field(
                i18n::label("regexPattern"),
                regex_field,
                Some(i18n::label("regexHint")),
                p,
            ))
            .child(field(
                i18n::label("regexColor"),
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .items_center()
                    .child(color_swatch(&color, p))
                    .children(["#edbe7a", "#71ddbf", "#88b7ed", "#ec8291"].map(|c| {
                        chip(
                            SharedString::from(format!("serial-rule-color-{selected}-{c}")),
                            c,
                            p,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_serial_rule_color(c);
                            cx.notify();
                        }))
                    })),
                None,
                p,
            ))
            .child(regex_preview_block(&regex, &color, &active_marker, p))
            .child(
                div().flex().gap(px(8.)).mt(px(12.)).child(
                    btn(
                        "save-serial-rule",
                        i18n::label("save"),
                        BtnVariant::Primary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.save_selected_serial_rule();
                        cx.notify();
                    })),
                ),
            );
    }

    settings_panel("spark", i18n::label("regexTitle"), None, body, p)
}

fn regex_preview_block(regex: &str, color: &str, agent_marker: &str, p: &'static Palette) -> Div {
    let preview_rule = PromptRule {
        regex: regex.to_owned(),
        description: None,
        color: color.to_owned(),
        enabled: true,
    };
    let compiled = compile_prompt_rules(std::slice::from_ref(&preview_rule));
    let agent_linux_sample = format!("root@rk3576-evb:/data/local/tmp# uname -a {agent_marker}");
    let agent_uboot_sample = format!("=> printenv {agent_marker}");
    let samples = [
        "root@rk3576-evb:/data/local/tmp# dmesg | tail -n 5",
        agent_linux_sample.as_str(),
        agent_uboot_sample.as_str(),
        "[  12.345] ERROR: failed to probe sensor (ret=-5)",
        "console:/ # logcat -d | panic",
    ];
    let mut preview = div()
        .p(px(10.))
        .rounded(px(8.))
        .bg(p.term)
        .border_1()
        .border_color(p.border)
        .font_family(MONO_FONT)
        .flex()
        .flex_col()
        .gap(px(3.));

    for sample in samples {
        let segs =
            row_segments_with_selection(sample, &compiled, None, None, RowMatches::default());
        let mut line = div().flex().flex_row().items_center().min_w_0();
        for seg in segs {
            let fg = seg
                .color
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or(p.term_fg);
            line = line.child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(fg)
                    .child(SharedString::from(seg.text)),
            );
        }
        preview = preview.child(line);
    }

    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .mt(px(6.))
        .child(subtle(i18n::label("regexPreview"), p))
        .child(preview)
}

fn keyboard_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let enter_idx = match w.settings.serial.enter_ending {
        None | Some(SerialEnterEnding::Cr) => 0,
        Some(SerialEnterEnding::Lf) => 1,
        Some(SerialEnterEnding::Crlf) => 2,
    };
    let enter_choices = ["CR (\\r)", "LF (\\n)", "CRLF (\\r\\n)"];
    let enter_select = w.settings_select_field(
        "serial-enter-ending",
        enter_choices[enter_idx].to_owned(),
        enter_choices
            .iter()
            .enumerate()
            .map(|(i, s)| ((*s).to_owned(), i))
            .collect(),
        Some(enter_idx),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.enter_ending = match index {
                1 => Some(SerialEnterEnding::Lf),
                2 => Some(SerialEnterEnding::Crlf),
                _ => Some(SerialEnterEnding::Cr),
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let bs_idx = usize::from(matches!(
        w.settings.serial.backspace,
        Some(SerialBackspace::CtrlH)
    ));
    let bs_choices = ["DEL (0x7F)", "Backspace / Ctrl+H (0x08)"];
    let bs_select = w.settings_select_field(
        "serial-backspace",
        bs_choices[bs_idx].to_owned(),
        bs_choices
            .iter()
            .enumerate()
            .map(|(i, s)| ((*s).to_owned(), i))
            .collect(),
        Some(bs_idx),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.backspace = if index == 1 {
                Some(SerialBackspace::CtrlH)
            } else {
                Some(SerialBackspace::Del)
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let body = div()
        .child(setting_row(
            i18n::label("serialEnterEnding"),
            i18n::label("serialEnterEndingHint"),
            div().w(px(190.)).child(enter_select),
            p,
        ))
        .child(setting_row(
            i18n::label("serialBackspace"),
            i18n::label("serialBackspaceHint"),
            div().w(px(230.)).child(bs_select),
            p,
        ));
    settings_panel("keyboard", i18n::label("serialKeysTitle"), None, body, p)
}

#[derive(Clone, Copy)]
enum SelectionColorSlot {
    Foreground,
    Background,
}

#[derive(Clone, Copy)]
enum SerialSliderSlot {
    BlinkInterval,
    CursorThickness,
    ScrollSpeed,
}

#[derive(Clone, Copy)]
struct SliderRange {
    min: f32,
    max: f32,
    step: f32,
}

fn ensure_selection_color_picker(
    w: &mut Workbench,
    slot: SelectionColorSlot,
    current_hex: &str,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> gpui_kit::Entity<ColorPickerState> {
    let existing = match slot {
        SelectionColorSlot::Foreground => &mut w.settings_ui.selection_fg_picker,
        SelectionColorSlot::Background => &mut w.settings_ui.selection_bg_picker,
    };
    if let Some(bound) = existing.as_mut() {
        if bound.synced_hex.as_deref() != Some(current_hex) {
            if let Some(rgba) = parse_hex_color(current_hex) {
                let hsla = Hsla::from(rgba);
                bound
                    .state
                    .update(cx, |state, cx| state.set_value(hsla, window, cx));
            }
            bound.synced_hex = Some(current_hex.to_owned());
        }
        return bound.state.clone();
    }
    let initial = parse_hex_color(current_hex).map(Hsla::from);
    let state = cx.new(|cx| {
        let s = ColorPickerState::new(window, cx);
        if let Some(color) = initial {
            s.default_value(color)
        } else {
            s
        }
    });
    let subscription = cx.subscribe(&state, move |this, _, event: &ColorPickerEvent, cx| {
        let ColorPickerEvent::Change(maybe_color) = event;
        let Some(hsla) = *maybe_color else {
            return;
        };
        let hex = format_hex_rgba(Rgba::from(hsla));
        let mut next = this.settings.clone();
        match slot {
            SelectionColorSlot::Foreground => {
                if let Some(bound) = this.settings_ui.selection_fg_picker.as_mut() {
                    bound.synced_hex = Some(hex.clone());
                }
                next.serial.selection_foreground = Some(hex);
            }
            SelectionColorSlot::Background => {
                if let Some(bound) = this.settings_ui.selection_bg_picker.as_mut() {
                    bound.synced_hex = Some(hex.clone());
                }
                next.serial.selection_background = Some(hex);
            }
        }
        this.persist_settings(next);
        cx.notify();
    });
    let bound = BoundColorPicker::new(state.clone(), Some(current_hex.to_owned()), subscription);
    match slot {
        SelectionColorSlot::Foreground => w.settings_ui.selection_fg_picker = Some(bound),
        SelectionColorSlot::Background => w.settings_ui.selection_bg_picker = Some(bound),
    }
    state
}

fn ensure_serial_slider(
    w: &mut Workbench,
    slot: SerialSliderSlot,
    range: SliderRange,
    value: f32,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> gpui_kit::Entity<SliderState> {
    let clamped = if value.is_finite() {
        value.clamp(range.min, range.max)
    } else {
        range.min
    };
    let existing = match slot {
        SerialSliderSlot::BlinkInterval => &mut w.settings_ui.cursor_blink_slider,
        SerialSliderSlot::CursorThickness => &mut w.settings_ui.cursor_thickness_slider,
        SerialSliderSlot::ScrollSpeed => &mut w.settings_ui.scroll_speed_slider,
    };
    if let Some(bound) = existing.as_mut() {
        if (bound.synced_value - clamped).abs() > 0.0001 {
            bound
                .state
                .update(cx, |state, cx| state.set_value(clamped, window, cx));
            bound.synced_value = clamped;
        }
        return bound.state.clone();
    }
    let state = cx.new(|_| {
        SliderState::new()
            .min(range.min)
            .max(range.max)
            .step(range.step)
            .default_value(clamped)
    });
    let subscription = cx.subscribe(&state, move |this, _, event: &SliderEvent, cx| {
        let (raw_val, commit) = match event {
            SliderEvent::Change(v) => (v.start(), false),
            SliderEvent::Release(v) => (v.start(), true),
        };
        let slider_val = if raw_val.is_finite() {
            raw_val.clamp(range.min, range.max)
        } else {
            range.min
        };
        let apply = |settings: &mut duthub_core::model::SerialSettings| match slot {
            SerialSliderSlot::BlinkInterval => {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped within MIN_CURSOR_BLINK_INTERVAL_MS..=MAX_CURSOR_BLINK_INTERVAL_MS"
                )]
                let ms = (slider_val.round() as u32)
                    .clamp(MIN_CURSOR_BLINK_INTERVAL_MS, MAX_CURSOR_BLINK_INTERVAL_MS);
                settings.cursor_blink_interval_ms = ms;
                settings.cursor_blink_speed = CursorBlinkSpeed::Custom;
                f32::from(u16::try_from(ms).unwrap_or(500))
            }
            SerialSliderSlot::CursorThickness => {
                let v = (slider_val * 100.0).round() / 100.0;
                let v = v.clamp(MIN_CURSOR_THICKNESS, MAX_CURSOR_THICKNESS);
                settings.cursor_thickness = v;
                v
            }
            SerialSliderSlot::ScrollSpeed => {
                let v = (slider_val * 10.0).round() / 10.0;
                let v = v.clamp(MIN_SCROLL_SPEED_MULTIPLIER, MAX_SCROLL_SPEED_MULTIPLIER);
                settings.scroll_speed_multiplier = v;
                v
            }
        };
        if commit {
            let mut next = this.settings.clone();
            let normalized = apply(&mut next.serial);
            match slot {
                SerialSliderSlot::BlinkInterval => {
                    if let Some(bound) = this.settings_ui.cursor_blink_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
                SerialSliderSlot::CursorThickness => {
                    if let Some(bound) = this.settings_ui.cursor_thickness_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
                SerialSliderSlot::ScrollSpeed => {
                    if let Some(bound) = this.settings_ui.scroll_speed_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
            }
            this.persist_settings(next);
        } else {
            let normalized = apply(&mut this.settings.serial);
            match slot {
                SerialSliderSlot::BlinkInterval => {
                    if let Some(bound) = this.settings_ui.cursor_blink_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
                SerialSliderSlot::CursorThickness => {
                    if let Some(bound) = this.settings_ui.cursor_thickness_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
                SerialSliderSlot::ScrollSpeed => {
                    if let Some(bound) = this.settings_ui.scroll_speed_slider.as_mut() {
                        bound.synced_value = normalized;
                    }
                }
            }
        }
        cx.notify();
    });
    let bound = BoundSlider::new(state.clone(), clamped, subscription);
    match slot {
        SerialSliderSlot::BlinkInterval => w.settings_ui.cursor_blink_slider = Some(bound),
        SerialSliderSlot::CursorThickness => w.settings_ui.cursor_thickness_slider = Some(bound),
        SerialSliderSlot::ScrollSpeed => w.settings_ui.scroll_speed_slider = Some(bound),
    }
    state
}

fn slider_row_control(
    readout: String,
    slider: &gpui_kit::Entity<SliderState>,
    p: &'static Palette,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .w(px(44.))
                .text_right()
                .font_family(MONO_FONT)
                .text_size(px(12.))
                .text_color(p.muted)
                .child(SharedString::from(readout)),
        )
        .child(div().w(px(160.)).child(Slider::new(slider)))
}

fn cursor_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let style_choices = [
        i18n::label("cursorStyleBlock"),
        i18n::label("cursorStyleUnderline"),
        i18n::label("cursorStyleBar"),
        i18n::label("cursorStyleHollow"),
    ];
    let style_idx = match w.settings.serial.cursor_style {
        TerminalCursorStyle::Block => 0,
        TerminalCursorStyle::Underline => 1,
        TerminalCursorStyle::Bar => 2,
        TerminalCursorStyle::Hollow => 3,
    };
    let style_select = w.settings_select_field(
        "serial-cursor-style",
        style_choices[style_idx].to_owned(),
        style_choices
            .iter()
            .enumerate()
            .map(|(i, s)| ((*s).to_owned(), i))
            .collect(),
        Some(style_idx),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.cursor_style = match index {
                1 => TerminalCursorStyle::Underline,
                2 => TerminalCursorStyle::Bar,
                3 => TerminalCursorStyle::Hollow,
                _ => TerminalCursorStyle::Block,
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let force_style = toggle(
        "serial-cursor-force-style",
        w.settings.serial.cursor_force_style,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.cursor_force_style = *checked;
        this.persist_settings(next);
        cx.notify();
    }));

    let blink = toggle("serial-cursor-blink", w.settings.serial.cursor_blink, p).on_click(
        cx.listener(|this, checked: &bool, _, cx| {
            let mut next = this.settings.clone();
            next.serial.cursor_blink = *checked;
            this.persist_settings(next);
            cx.notify();
        }),
    );

    let speed_choices = [
        i18n::label("cursorBlinkSystem"),
        i18n::label("cursorBlinkSlow"),
        i18n::label("cursorBlinkNormal"),
        i18n::label("cursorBlinkFast"),
        i18n::label("cursorBlinkCustom"),
    ];
    let speed_idx = match w.settings.serial.cursor_blink_speed {
        CursorBlinkSpeed::System => 0,
        CursorBlinkSpeed::Slow => 1,
        CursorBlinkSpeed::Normal => 2,
        CursorBlinkSpeed::Fast => 3,
        CursorBlinkSpeed::Custom => 4,
    };
    let speed_select = w.settings_select_field(
        "serial-cursor-blink-speed",
        speed_choices[speed_idx].to_owned(),
        speed_choices
            .iter()
            .enumerate()
            .map(|(i, s)| ((*s).to_owned(), i))
            .collect(),
        Some(speed_idx),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            let speed = match index {
                1 => CursorBlinkSpeed::Slow,
                2 => CursorBlinkSpeed::Normal,
                3 => CursorBlinkSpeed::Fast,
                4 => CursorBlinkSpeed::Custom,
                _ => CursorBlinkSpeed::System,
            };
            next.serial.cursor_blink_speed = speed;
            if let Some(ms) = speed.preset_interval_ms() {
                next.serial.cursor_blink_interval_ms = ms;
            }
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let interval_ms = w.settings.serial.effective_cursor_blink_interval_ms();
    let interval_slider = ensure_serial_slider(
        w,
        SerialSliderSlot::BlinkInterval,
        SliderRange {
            min: f32::from(u16::try_from(MIN_CURSOR_BLINK_INTERVAL_MS).unwrap_or(100)),
            max: f32::from(u16::try_from(MAX_CURSOR_BLINK_INTERVAL_MS).unwrap_or(2_000)),
            step: 50.0,
        },
        f32::from(u16::try_from(interval_ms).unwrap_or(500)),
        window,
        cx,
    );

    let thickness = w.settings.serial.effective_cursor_thickness();
    let thickness_slider = ensure_serial_slider(
        w,
        SerialSliderSlot::CursorThickness,
        SliderRange {
            min: MIN_CURSOR_THICKNESS,
            max: MAX_CURSOR_THICKNESS,
            step: 0.05,
        },
        thickness,
        window,
        cx,
    );

    let rounded = toggle(
        "serial-cursor-rounded",
        w.settings.serial.cursor_rounded_corners,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.cursor_rounded_corners = *checked;
        this.persist_settings(next);
        cx.notify();
    }));

    let shader_choices = [
        i18n::label("cursorShaderOff"),
        i18n::label("cursorShaderGlow"),
        i18n::label("cursorShaderPulse"),
        i18n::label("cursorShaderSmoothFade"),
    ];
    let shader_idx = match w.settings.serial.cursor_shader {
        CursorShader::Off => 0,
        CursorShader::Glow => 1,
        CursorShader::Pulse => 2,
        CursorShader::SmoothFade => 3,
    };
    let shader_select = w.settings_select_field(
        "serial-cursor-shader",
        shader_choices[shader_idx].to_owned(),
        shader_choices
            .iter()
            .enumerate()
            .map(|(i, s)| ((*s).to_owned(), i))
            .collect(),
        Some(shader_idx),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.cursor_shader = match index {
                1 => CursorShader::Glow,
                2 => CursorShader::Pulse,
                3 => CursorShader::SmoothFade,
                _ => CursorShader::Off,
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let hide_mouse = toggle(
        "serial-hide-mouse-typing",
        w.settings.serial.hide_mouse_while_typing,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.hide_mouse_while_typing = *checked;
        this.persist_settings(next);
        this.sync_cursor_hide_mode(cx);
        cx.notify();
    }));

    let body = div()
        .child(setting_row(
            i18n::label("cursorStyle"),
            "",
            div().w(px(180.)).child(style_select),
            p,
        ))
        .child(setting_row(
            i18n::label("cursorForceStyle"),
            "",
            force_style,
            p,
        ))
        .child(setting_row(i18n::label("cursorBlink"), "", blink, p))
        .child(setting_row(
            i18n::label("cursorBlinkSpeed"),
            "",
            div().w(px(180.)).child(speed_select),
            p,
        ))
        .child(setting_row(
            i18n::label("cursorBlinkInterval"),
            "",
            slider_row_control(interval_ms.to_string(), &interval_slider, p),
            p,
        ))
        .child(setting_row(
            i18n::label("cursorThickness"),
            "",
            slider_row_control(format!("{thickness:.2}"), &thickness_slider, p),
            p,
        ))
        .child(setting_row(
            i18n::label("cursorRoundedCorners"),
            "",
            rounded,
            p,
        ))
        .child(setting_row(
            i18n::label("cursorShader"),
            "",
            div().w(px(180.)).child(shader_select),
            p,
        ))
        .child(setting_row(
            i18n::label("hideMouseWhileTyping"),
            "",
            hide_mouse,
            p,
        ));
    settings_panel("terminal", i18n::label("cursorTitle"), None, body, p)
}

fn selection_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let copy_on_select = toggle(
        "terminal-copy-on-select",
        w.settings.serial.copy_on_select,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.copy_on_select = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let play_anim = toggle(
        "terminal-copy-animation",
        w.settings.serial.play_animation_on_copy,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.play_animation_on_copy = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let paste_right = toggle(
        "terminal-paste-right-click",
        w.settings.serial.paste_on_right_click,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.paste_on_right_click = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let paste_middle = toggle(
        "terminal-paste-middle-click",
        w.settings.serial.paste_on_middle_click,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.paste_on_middle_click = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let trim_paste = toggle(
        "terminal-paste-trim-whitespace",
        w.settings.serial.trim_trailing_whitespace_on_paste,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.trim_trailing_whitespace_on_paste = *checked;
        this.persist_settings(next);
        cx.notify();
    }));

    let body = div()
        .child(setting_row(
            i18n::label("terminalCopyOnSelect"),
            "",
            copy_on_select,
            p,
        ))
        .child(setting_row(
            i18n::label("terminalPlayAnimationOnCopy"),
            "",
            play_anim,
            p,
        ))
        .child(setting_row(
            i18n::label("terminalPasteOnRightClick"),
            i18n::label("terminalPasteOnRightClickHint"),
            paste_right,
            p,
        ))
        .child(setting_row(
            i18n::label("terminalPasteOnMiddleClick"),
            "",
            paste_middle,
            p,
        ))
        .child(setting_row(
            i18n::label("terminalTrimTrailingWhitespaceOnPaste"),
            "",
            trim_paste,
            p,
        ));
    settings_panel("mouse", i18n::label("selectionTitle"), None, body, p)
}

fn selection_colors_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let colors = resolve_selection_colors(&w.settings.serial, p, w.theme_mode);
    let preview = div()
        .id("selection-colors-preview")
        .test_support()
        .w_full()
        .px(px(14.))
        .py(px(12.))
        .mb(px(6.))
        .rounded(px(8.))
        .bg(p.term)
        .border_1()
        .border_color(p.border)
        .font_family(MONO_FONT)
        .text_size(px(13.))
        .flex()
        .items_center()
        .child(div().text_color(p.term_fg).child("On branch "))
        .child(
            div()
                .bg(colors.bg)
                .text_color(colors.fg.unwrap_or(p.term_fg))
                .child("feature/tabs"),
        );

    let mode_choices = [
        i18n::label("selectionColorTheme"),
        i18n::label("selectionColorCustom"),
    ];
    let fg_custom = w.settings.serial.selection_foreground.clone();
    let fg_mode_idx = usize::from(fg_custom.is_some());
    let fg_mode_select = w.settings_select_field(
        "terminal-selection-fg-mode",
        mode_choices[fg_mode_idx].to_owned(),
        mode_choices
            .iter()
            .enumerate()
            .map(|(i, name)| ((*name).to_owned(), i))
            .collect(),
        Some(fg_mode_idx),
        std::sync::Arc::new(move |this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.selection_foreground = if index == 1 {
                Some(
                    next.serial
                        .selection_foreground
                        .unwrap_or_else(|| format_hex_rgba(this.palette().term_fg)),
                )
            } else {
                None
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let mut fg_controls = div().flex().items_center().gap(px(8.));
    if let Some(hex) = fg_custom.as_deref() {
        let picker =
            ensure_selection_color_picker(w, SelectionColorSlot::Foreground, hex, window, cx);
        fg_controls = fg_controls.child(
            div()
                .w(px(132.))
                .child(ColorSelect::new(&picker).accessibility_id("terminal-selection-fg-color")),
        );
    }
    fg_controls = fg_controls.child(div().w(px(160.)).child(fg_mode_select));

    let bg_custom = w.settings.serial.selection_background.clone();
    let bg_mode_idx = usize::from(bg_custom.is_some());
    let bg_mode_select = w.settings_select_field(
        "terminal-selection-bg-mode",
        mode_choices[bg_mode_idx].to_owned(),
        mode_choices
            .iter()
            .enumerate()
            .map(|(i, name)| ((*name).to_owned(), i))
            .collect(),
        Some(bg_mode_idx),
        std::sync::Arc::new(move |this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.selection_background = if index == 1 {
                Some(next.serial.selection_background.unwrap_or_else(|| {
                    format_hex_rgba(terminal_selection_bg(this.palette(), this.theme_mode))
                }))
            } else {
                None
            };
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );

    let mut bg_controls = div().flex().items_center().gap(px(8.));
    if let Some(hex) = bg_custom.as_deref() {
        let picker =
            ensure_selection_color_picker(w, SelectionColorSlot::Background, hex, window, cx);
        bg_controls = bg_controls.child(
            div()
                .w(px(132.))
                .child(ColorSelect::new(&picker).accessibility_id("terminal-selection-bg-color")),
        );
    }
    bg_controls = bg_controls.child(div().w(px(160.)).child(bg_mode_select));

    let body = div()
        .child(preview)
        .child(setting_row(
            i18n::label("selectionForeground"),
            "",
            fg_controls,
            p,
        ))
        .child(setting_row(
            i18n::label("selectionBackground"),
            "",
            bg_controls,
            p,
        ));
    settings_panel("spark", i18n::label("selectionColorsTitle"), None, body, p)
}

fn scrolling_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let smooth = toggle(
        "serial-smooth-scrolling",
        w.settings.serial.smooth_scrolling,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.smooth_scrolling = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let mult = w.settings.serial.effective_scroll_speed_multiplier();
    let speed_slider = ensure_serial_slider(
        w,
        SerialSliderSlot::ScrollSpeed,
        SliderRange {
            min: MIN_SCROLL_SPEED_MULTIPLIER,
            max: MAX_SCROLL_SPEED_MULTIPLIER,
            step: 0.1,
        },
        mult,
        window,
        cx,
    );
    let wheel_click = toggle(
        "serial-scroll-wheel-click",
        w.settings.serial.scroll_with_wheel_click,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.scroll_with_wheel_click = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let ctrl_scroll = toggle(
        "serial-ctrl-scroll-font-size",
        w.settings.serial.ctrl_scroll_changes_font_size,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.serial.ctrl_scroll_changes_font_size = *checked;
        this.persist_settings(next);
        cx.notify();
    }));

    let body = div()
        .child(setting_row(i18n::label("smoothScrolling"), "", smooth, p))
        .child(setting_row(
            i18n::label("scrollSpeedMultiplier"),
            "",
            slider_row_control(format!("{mult:.1}"), &speed_slider, p),
            p,
        ))
        .child(setting_row(
            i18n::label("scrollWithWheelClick"),
            "",
            wheel_click,
            p,
        ))
        .child(setting_row(
            i18n::label("ctrlScrollChangesFontSize"),
            "",
            ctrl_scroll,
            p,
        ));
    settings_panel("list", i18n::label("scrollingTitle"), None, body, p)
}

fn buffer_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let scroll_on_output = toggle(
        "opt-scroll-on-output",
        w.settings.terminal.scroll_on_output,
        p,
    )
    .on_click(cx.listener(|this, checked: &bool, _, cx| {
        let mut next = this.settings.clone();
        next.terminal.scroll_on_output = *checked;
        this.persist_settings(next);
        cx.notify();
    }));
    let scroll_on_key = toggle("opt-jump", w.settings.terminal.jump_to_latest, p).on_click(
        cx.listener(|this, checked: &bool, _, cx| {
            let mut next = this.settings.clone();
            next.terminal.jump_to_latest = *checked;
            this.persist_settings(next);
            cx.notify();
        }),
    );
    let sb_val = w.settings_input_value(In::SerialScrollback);
    let sb_input =
        w.settings_text_field(In::SerialScrollback, &sb_val, "500000", true, p, window, cx);
    let body = div()
        .child(setting_row(
            i18n::label("scrollOnOutput"),
            i18n::label("scrollOnOutputHint"),
            scroll_on_output,
            p,
        ))
        .child(setting_row(
            i18n::label("jumpLatest"),
            i18n::label("jumpHint"),
            scroll_on_key,
            p,
        ))
        .child(setting_row(
            i18n::label("serialScrollback"),
            i18n::label("serialScrollbackHint"),
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().w(px(125.)).child(sb_input))
                .child(
                    btn(
                        "save-serial-buffer",
                        i18n::label("save"),
                        BtnVariant::Primary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.save_serial_scrollback();
                        cx.notify();
                    })),
                ),
            p,
        ));
    settings_panel("list", i18n::label("serialBufferTitle"), None, body, p)
}

impl Workbench {
    fn editable_highlight_rules(&mut self) -> Vec<PromptRule> {
        if self.settings.serial.highlight_rules.is_empty() {
            self.settings.serial.default_highlight_rules()
        } else {
            self.settings.serial.highlight_rules.clone()
        }
    }

    pub(crate) fn select_serial_rule(&mut self, index: usize) {
        self.settings_ui.serial_rule_selected = index;
        self.form.drafts.remove(&In::SerialRuleDescription);
        self.form.drafts.remove(&In::SerialRuleRegex);
    }

    pub(crate) fn add_serial_rule(&mut self) {
        let mut next = self.settings.clone();
        if next.serial.highlight_rules.is_empty() {
            next.serial.highlight_rules = next.serial.default_highlight_rules();
        }
        next.serial.highlight_rules.push(PromptRule {
            regex: String::new(),
            description: None,
            color: "#edbe7a".to_owned(),
            enabled: true,
        });
        let new_idx = next.serial.highlight_rules.len().saturating_sub(1);
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
        self.select_serial_rule(new_idx);
    }

    pub(crate) fn delete_serial_rule(&mut self, index: usize) {
        let mut rules = self.editable_highlight_rules();
        if index >= rules.len() {
            return;
        }
        let removed = rules.remove(index);
        let next_idx = self
            .settings_ui
            .serial_rule_selected
            .saturating_sub(usize::from(index < self.settings_ui.serial_rule_selected))
            .min(rules.len().saturating_sub(1));
        let mut next = self.settings.clone();
        if PromptRule::is_builtin_agent_command_pattern(&removed.regex) {
            next.serial.agent_rule_dismissed = true;
        }
        next.serial.highlight_rules = rules;
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
        self.select_serial_rule(next_idx);
    }

    pub(crate) fn set_serial_rule_enabled(&mut self, index: usize, enabled: bool) {
        let mut rules = self.editable_highlight_rules();
        if let Some(rule) = rules.get_mut(index) {
            rule.enabled = enabled;
        }
        let mut next = self.settings.clone();
        next.serial.highlight_rules = rules;
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
    }

    pub(crate) fn set_serial_rule_color(&mut self, color: &str) {
        let mut rules = self.editable_highlight_rules();
        let idx = self
            .settings_ui
            .serial_rule_selected
            .min(rules.len().saturating_sub(1));
        if let Some(rule) = rules.get_mut(idx) {
            color.clone_into(&mut rule.color);
            let mut next = self.settings.clone();
            next.serial.highlight_rules = rules;
            self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
            self.persist_settings(next);
        }
    }

    pub(crate) fn save_selected_serial_rule(&mut self) {
        let mut rules = self.editable_highlight_rules();
        let idx = self
            .settings_ui
            .serial_rule_selected
            .min(rules.len().saturating_sub(1));
        let Some(rule) = rules.get_mut(idx) else {
            return;
        };
        let desc = self.settings_input_value(In::SerialRuleDescription);
        let regex = self.settings_input_value(In::SerialRuleRegex);
        rule.description = if desc.trim().is_empty() {
            None
        } else {
            Some(desc.trim().to_owned())
        };
        rule.regex = regex;
        let mut next = self.settings.clone();
        next.serial.highlight_rules = rules;
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
        self.form.drafts.remove(&In::SerialRuleDescription);
        self.form.drafts.remove(&In::SerialRuleRegex);
        self.status_toast = Some(i18n::label("regexSaved").to_owned());
    }

    pub(crate) fn save_serial_agent_marker(&mut self) {
        let raw = self.settings_input_value(In::SerialAgentMarker);
        let trimmed = raw.trim();
        let next_marker = if trimmed.is_empty() {
            None
        } else if !is_valid_agent_command_marker(trimmed) {
            self.status_toast = Some(i18n::label("agentCommandMarkerInvalid").to_owned());
            return;
        } else if trimmed == AGENT_COMMAND_MARKER {
            None
        } else {
            Some(trimmed.to_owned())
        };

        let mut next = self.settings.clone();
        next.serial.agent_command_marker = next_marker;
        let effective = next.serial.effective_agent_command_marker().to_owned();
        if next.serial.highlight_rules.is_empty() {
            next.serial.highlight_rules = next.serial.default_highlight_rules();
        } else {
            let synced_pattern = PromptRule::agent_command_pattern_for(&effective);
            for rule in &mut next.serial.highlight_rules {
                if PromptRule::is_builtin_agent_command_pattern(&rule.regex) {
                    rule.regex.clone_from(&synced_pattern);
                }
            }
        }
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
        self.form.drafts.remove(&In::SerialAgentMarker);
        self.form.drafts.remove(&In::SerialRuleRegex);
        self.form.reset_field(In::SerialAgentMarker);
        self.form.reset_field(In::SerialRuleRegex);
        self.status_toast = Some(i18n::label("agentCommandMarkerSaved").to_owned());
    }

    pub(crate) fn save_serial_scrollback(&mut self) {
        let raw = self.settings_input_value(In::SerialScrollback);
        if let Some(clamped) = clamp_scrollback_rows(&raw) {
            let mut next = self.settings.clone();
            next.serial.scrollback_rows = Some(clamped);
            self.persist_settings(next);
            self.form.drafts.remove(&In::SerialScrollback);
            self.form.reset_field(In::SerialScrollback);
            self.status_toast = Some(format!("Scrollback rows -> {clamped}"));
        } else {
            self.status_toast = Some(format!(
                "Invalid scrollback row count ({}..={})",
                duthub_core::model::MIN_SCROLLBACK_ROWS,
                duthub_core::model::MAX_SCROLLBACK_ROWS
            ));
        }
    }
}

fn clamp_scrollback_rows(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok().map(|parsed| {
        parsed.clamp(
            duthub_core::model::MIN_SCROLLBACK_ROWS,
            duthub_core::model::MAX_SCROLLBACK_ROWS,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollback_rows_accepts_default_and_clamps_bounds() {
        assert_eq!(clamp_scrollback_rows("500000"), Some(500_000));
        assert_eq!(clamp_scrollback_rows(" 500000 "), Some(500_000));
        assert_eq!(clamp_scrollback_rows("10"), Some(100));
        assert_eq!(clamp_scrollback_rows("20000000"), Some(10_000_000));
        assert_eq!(clamp_scrollback_rows("abc"), None);
    }
}
