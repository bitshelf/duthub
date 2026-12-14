//! Serial port Settings page: prompt highlight rules CRUD + live preview,
//! keyboard enter/backspace mappings, mouse actions, and terminal scrollback buffer.

use duthub_core::model::{PromptRule, SerialBackspace, SerialEnterEnding, default_highlight_rules};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::components::{BtnVariant, btn, chip, field, icon_btn, subtle, toggle};
use crate::highlight::{RowMatches, compile_prompt_rules, row_segments_with_selection};
use crate::i18n::{self, Lang};
use crate::inputs::In;
use crate::theme::{MONO_FONT, Palette, parse_hex_color};
use crate::workbench::Workbench;

use super::{setting_row, settings_panel};

/// Render the Serial / Terminal Settings page.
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
                    .child(i18n::label("serialTitle")),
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
            .child(prompt_rules_panel(w, p, window, cx))
            .child(keyboard_panel(w, p, cx))
            .child(terminal_mouse_panel(w, p, cx))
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

fn prompt_rules_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let mut rules = w.settings.serial.highlight_rules.clone();
    if rules.is_empty() {
        rules = default_highlight_rules();
    }
    let selected = w
        .settings_ui
        .serial_rule_selected
        .min(rules.len().saturating_sub(1));

    let mut body = div().flex().flex_col();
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
            .child(regex_preview_block(&regex, &color, p))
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

fn regex_preview_block(regex: &str, color: &str, p: &'static Palette) -> Div {
    let preview_rule = PromptRule {
        regex: regex.to_owned(),
        description: None,
        color: color.to_owned(),
        enabled: true,
    };
    let compiled = compile_prompt_rules(std::slice::from_ref(&preview_rule));
    let samples = [
        "root@rk3576-evb:/data/local/tmp# dmesg | tail -n 5",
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

fn terminal_mouse_panel(
    w: &mut Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let paste = usize::from(w.settings.serial.paste_on_right_click);
    let choices = [i18n::label("terminalRightClickMenu"), i18n::label("paste")];
    let right_click = w.settings_select_field(
        "terminal-right-click",
        choices[paste].to_owned(),
        choices
            .iter()
            .enumerate()
            .map(|(i, name)| ((*name).to_owned(), i))
            .collect(),
        Some(paste),
        std::sync::Arc::new(|this, index, _, cx| {
            let mut next = this.settings.clone();
            next.serial.paste_on_right_click = index == 1;
            this.persist_settings(next);
            cx.notify();
        }),
        p,
        cx,
    );
    let copy = toggle(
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

    let body = div()
        .child(setting_row(
            i18n::label("terminalRightClick"),
            "",
            div().w(px(180.)).child(right_click),
            p,
        ))
        .child(setting_row(
            i18n::label("terminalCopyOnSelect"),
            "",
            copy,
            p,
        ));
    settings_panel("mouse", i18n::label("terminalMouseTitle"), None, body, p)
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
            default_highlight_rules()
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
            next.serial.highlight_rules = default_highlight_rules();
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
        rules.remove(index);
        let next_idx = self
            .settings_ui
            .serial_rule_selected
            .saturating_sub(usize::from(index < self.settings_ui.serial_rule_selected))
            .min(rules.len().saturating_sub(1));
        let mut next = self.settings.clone();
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
