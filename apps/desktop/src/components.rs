//! Shared UI components matching the legacy desktop dimensions, radii, and colors.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::{
    App, Div, InteractiveElement, IntoElement, ParentElement, SharedString, Stateful, Styled, div,
    px,
};

use crate::icons::{icon, kit_icon};
use crate::theme::Palette;

/// `.icon-btn`: 32px icon-based button used in titlebar/tabbar tool areas.
pub fn icon_btn(id: impl Into<SharedString>, name: &str, p: &Palette) -> Button {
    let id: SharedString = id.into();
    Button::new(id)
        .ghost()
        .icon(
            kit_icon(name)
                .size(px(17.0))
                .text_color(gpui_kit::Hsla::from(p.muted)),
        )
        .w(px(32.))
        .h(px(32.))
        .rounded(px(7.))
}

/// `.btn`: Raised action button variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtnVariant {
    Normal,
    Primary,
    Tiny,
    TinyPrimary,
}

pub fn btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    variant: BtnVariant,
    _p: &Palette,
) -> Button {
    let id: SharedString = id.into();
    let mut b = Button::new(id).label(label);
    b = match variant {
        BtnVariant::Primary | BtnVariant::TinyPrimary => b.primary(),
        BtnVariant::Normal | BtnVariant::Tiny => b.secondary(),
    };
    if matches!(variant, BtnVariant::Tiny | BtnVariant::TinyPrimary) {
        b = b.compact();
    }
    b
}

/// `.panel-head`: Panel header row (icon + title + caller-provided trailing slot).
#[must_use]
pub fn panel_head(icon_name: &str, title: &str, p: &Palette) -> Div {
    panel_header_row(p).child(
        div()
            .flex()
            .items_center()
            .gap(px(9.))
            .text_size(px(13.))
            .font_weight(gpui_kit::FontWeight(670.0))
            .text_color(p.text)
            .child(icon(icon_name).size(px(17.)).text_color(p.accent))
            .child(SharedString::from(title.to_string())),
    )
}

pub(crate) fn panel_header_row(p: &Palette) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .px(px(18.))
        .pt(px(15.))
        .pb(px(14.))
        .border_b_1()
        .border_color(p.line)
}

/// `.field`: Vertical form field containing a label, control, and optional help text.
pub fn field(label: &str, control: impl IntoElement, help: Option<&str>, p: &Palette) -> Div {
    let mut col = div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .min_w_0()
        .mb(px(14.))
        .child(
            div()
                .text_size(px(12.))
                .text_color(p.muted)
                .font_weight(gpui_kit::FontWeight(550.0))
                .child(SharedString::from(label.to_string())),
        )
        .child(control);
    if let Some(help) = help {
        col = col.child(
            div()
                .text_size(px(11.))
                .text_color(p.faint)
                .child(SharedString::from(help.to_string())),
        );
    }
    col
}

/// `.chip`: Compact clickable monospace badge button.
pub fn chip(id: impl Into<SharedString>, label: &str, p: &Palette) -> Stateful<Div> {
    let id: SharedString = id.into();
    div()
        .id(id)
        .px(px(9.))
        .py(px(4.))
        .rounded(px(7.))
        .bg(p.raised)
        .border_1()
        .border_color(p.border)
        .text_size(px(11.))
        .font_family(crate::theme::MONO_FONT)
        .text_color(p.muted)
        .hover(|s| s.text_color(p.text).bg(p.hover))
        .child(SharedString::from(label.to_string()))
}

/// Controlled switch helper.
#[must_use]
pub fn toggle(id: impl Into<SharedString>, on: bool, p: &Palette) -> Switch {
    Switch::new(id.into())
        .checked(on)
        .color(gpui_kit::Hsla::from(p.accent))
}

/// `.subtle` secondary helper label.
#[must_use]
pub fn subtle(text: &str, p: &Palette) -> Div {
    div()
        .text_size(px(11.))
        .text_color(p.muted)
        .child(SharedString::from(text.to_string()))
}

/// `.pill` monospace tag badge.
#[must_use]
pub fn pill(label: &str, p: &Palette) -> Div {
    div()
        .px(px(7.))
        .py(px(3.))
        .rounded(px(6.))
        .bg(p.raised)
        .border_1()
        .border_color(p.border)
        .text_size(px(10.))
        .font_family(crate::theme::MONO_FONT)
        .text_color(p.muted)
        .child(SharedString::from(label.to_string()))
}

/// Write plain UTF-8 text to the OS clipboard.
pub fn copy_text(cx: &App, text: &str) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.to_string()));
}
