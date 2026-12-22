//! Theme tokens and curated eye-friendly community color palettes.
//!
//! `const fn` replicates the semantics of `gpui_kit::rgb` (hexadecimal to `Rgba`
//! format, with alpha set to `1.0`).

use gpui_kit::Rgba;

/// Selectable visual themes; defaults to [`ThemeMode::CatppuccinMocha`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    CatppuccinMocha,
    TokyoNight,
    OneDark,
    Nord,
    CatppuccinLatte,
    GitHubLight,
}

impl ThemeMode {
    /// Ordered list displayed in the Settings theme selector.
    pub const ALL: [ThemeMode; 6] = [
        ThemeMode::CatppuccinMocha,
        ThemeMode::TokyoNight,
        ThemeMode::OneDark,
        ThemeMode::Nord,
        ThemeMode::CatppuccinLatte,
        ThemeMode::GitHubLight,
    ];

    /// Stable identifier persisted in `settings.json` under `appearance.theme`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            ThemeMode::CatppuccinMocha => "catppuccin-mocha",
            ThemeMode::TokyoNight => "tokyo-night",
            ThemeMode::OneDark => "one-dark",
            ThemeMode::Nord => "nord",
            ThemeMode::CatppuccinLatte => "catppuccin-latte",
            ThemeMode::GitHubLight => "github-light",
        }
    }

    /// Whether this theme uses dark surfaces (`KitThemeMode::Dark`).
    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(
            self,
            ThemeMode::CatppuccinMocha
                | ThemeMode::TokyoNight
                | ThemeMode::OneDark
                | ThemeMode::Nord
        )
    }

    /// Localization key passed to `crate::i18n::label`.
    #[must_use]
    pub const fn i18n_key(self) -> &'static str {
        match self {
            ThemeMode::CatppuccinMocha => "themeCatppuccinMocha",
            ThemeMode::TokyoNight => "themeTokyoNight",
            ThemeMode::OneDark => "themeOneDark",
            ThemeMode::Nord => "themeNord",
            ThemeMode::CatppuccinLatte => "themeCatppuccinLatte",
            ThemeMode::GitHubLight => "themeGitHubLight",
        }
    }

    /// Resolve a persisted `appearance.theme` string, preserving legacy
    /// `"dark"`, `"light"`, and `"system"` values.
    #[must_use]
    pub fn from_setting(value: &str) -> ThemeMode {
        match value.trim().to_ascii_lowercase().as_str() {
            "tokyo-night" => ThemeMode::TokyoNight,
            "one-dark" => ThemeMode::OneDark,
            "nord" => ThemeMode::Nord,
            "catppuccin-latte" | "light" => ThemeMode::CatppuccinLatte,
            "github-light" => ThemeMode::GitHubLight,
            // "catppuccin-mocha", "dark", "system", or unknown -> default dark community theme.
            _ => ThemeMode::CatppuccinMocha,
        }
    }
}

/// Community theme color palette shared by custom GPUI elements and `gpui-kit`.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub bg: Rgba,
    pub rail: Rgba,
    pub surface: Rgba,
    pub raised: Rgba,
    pub hover: Rgba,
    pub border: Rgba,
    pub line: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub faint: Rgba,
    pub accent: Rgba,
    pub accent_weak: Rgba,
    pub accent_contrast: Rgba,
    pub blue: Rgba,
    pub warn: Rgba,
    pub red: Rgba,
    pub term: Rgba,
    pub term_fg: Rgba,
    pub prompt: Rgba,
    pub match_: Rgba,
    pub match_fg: Rgba,
    pub current_match: Rgba,
    pub current_match_fg: Rgba,
    pub backdrop: Rgba,
    pub sidebar: Rgba,
}

const fn rgba_const(hex: u32) -> Rgba {
    rgba_alpha(hex, 1.0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "8-bit RGB channels (0..=255) are exact in f32"
)]
const fn rgba_alpha(hex: u32, a: f32) -> Rgba {
    let r = ((hex >> 16) & 0xff) as f32 / 255.0;
    let g = ((hex >> 8) & 0xff) as f32 / 255.0;
    let b = (hex & 0xff) as f32 / 255.0;
    Rgba { r, g, b, a }
}

/// The 0xRRGGBB of the terminal grid snapshot is converted to Rgba (used for serial screen color
/// rendering).
#[must_use]
pub fn rgba_hex(hex: u32) -> Rgba {
    rgba_alpha(hex, 1.0)
}

/// Parse a `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` CSS hex color string into [`Rgba`].
#[must_use]
pub fn parse_hex_color(raw: &str) -> Option<Rgba> {
    let hex = raw.trim().strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let (width, has_alpha) = match hex.len() {
        3 => (1, false),
        4 => (1, true),
        6 => (2, false),
        8 => (2, true),
        _ => return None,
    };
    let channel = |idx: usize| -> Option<f32> {
        let start = idx * width;
        let val = u8::from_str_radix(&hex[start..start + width], 16).ok()?;
        let expanded = if width == 1 { val * 0x11 } else { val };
        Some(f32::from(expanded) / 255.0)
    };
    Some(Rgba {
        r: channel(0)?,
        g: channel(1)?,
        b: channel(2)?,
        a: if has_alpha { channel(3)? } else { 1.0 },
    })
}

/// Format an [`Rgba`] color as `#RRGGBB` when opaque, or `#RRGGBBAA` when translucent.
#[must_use]
pub fn format_hex_rgba(color: Rgba) -> String {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "channel values are clamped to 0.0..=1.0 before scaling to 0..=255"
    )]
    let channel = |v: f32| {
        if v.is_finite() {
            (v.clamp(0.0, 1.0) * 255.0).round() as u8
        } else {
            0
        }
    };
    let r = channel(color.r);
    let g = channel(color.g);
    let b = channel(color.b);
    let a = channel(color.a);
    if a == u8::MAX {
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        format!("#{r:02X}{g:02X}{b:02X}{a:02X}")
    }
}

pub const CATPPUCCIN_MOCHA: Palette = Palette {
    bg: rgba_const(0x1e_1e_2e),
    rail: rgba_const(0x18_18_25),
    surface: rgba_const(0x24_24_36),
    raised: rgba_const(0x31_32_44),
    hover: rgba_const(0x45_47_5a),
    border: rgba_const(0x45_47_5a),
    line: rgba_const(0x31_32_44),
    text: rgba_const(0xcd_d6_f4),
    muted: rgba_const(0xa6_ad_c8),
    faint: rgba_const(0x88_8d_a6),
    accent: rgba_const(0x94_e2_d5),
    accent_weak: rgba_const(0x22_38_3a),
    accent_contrast: rgba_const(0x11_11_1b),
    blue: rgba_const(0x89_b4_fa),
    warn: rgba_const(0xf9_e2_af),
    red: rgba_const(0xf3_8b_a8),
    term: rgba_const(0x18_18_25),
    term_fg: rgba_const(0xcd_d6_f4),
    prompt: rgba_const(0xa6_e3_a1),
    match_: rgba_const(0x4a_4332),
    match_fg: rgba_const(0xf9_e2_af),
    current_match: rgba_const(0xf9_e2_af),
    current_match_fg: rgba_const(0x1e_1e_2e),
    backdrop: rgba_alpha(0x11_11_1b, 0.72),
    sidebar: rgba_const(0x18_18_25),
};

pub const TOKYO_NIGHT: Palette = Palette {
    bg: rgba_const(0x1a_1b_26),
    rail: rgba_const(0x16_16_1e),
    surface: rgba_const(0x22_25_36),
    raised: rgba_const(0x29_2e_42),
    hover: rgba_const(0x34_3b_58),
    border: rgba_const(0x3b_42_61),
    line: rgba_const(0x29_2e_42),
    text: rgba_const(0xc0_ca_f5),
    muted: rgba_const(0x9a_a5_ce),
    faint: rgba_const(0x7a_83_ad),
    accent: rgba_const(0x73_da_ca),
    accent_weak: rgba_const(0x1e_34_3a),
    accent_contrast: rgba_const(0x16_16_1e),
    blue: rgba_const(0x7a_a2_f7),
    warn: rgba_const(0xe0_af_68),
    red: rgba_const(0xf7_76_8e),
    term: rgba_const(0x16_16_1e),
    term_fg: rgba_const(0xc0_ca_f5),
    prompt: rgba_const(0x9e_ce_6a),
    match_: rgba_const(0x46_3c_29),
    match_fg: rgba_const(0xfc_e0_94),
    current_match: rgba_const(0xe0_af_68),
    current_match_fg: rgba_const(0x16_16_1e),
    backdrop: rgba_alpha(0x0f_1016, 0.72),
    sidebar: rgba_const(0x16_16_1e),
};

pub const ONE_DARK: Palette = Palette {
    bg: rgba_const(0x28_2c_34),
    rail: rgba_const(0x21_25_2b),
    surface: rgba_const(0x2c_31_3c),
    raised: rgba_const(0x33_38_44),
    hover: rgba_const(0x3e_44_51),
    border: rgba_const(0x45_4c_59),
    line: rgba_const(0x35_3b_45),
    text: rgba_const(0xc8_ce_d8),
    muted: rgba_const(0x9a_a2_b1),
    faint: rgba_const(0x85_8d_9c),
    accent: rgba_const(0x98_c3_79),
    accent_weak: rgba_const(0x2a_3a_2c),
    accent_contrast: rgba_const(0x1b_22_1a),
    blue: rgba_const(0x61_af_ef),
    warn: rgba_const(0xe5_c0_7b),
    red: rgba_const(0xe8_7d_86),
    term: rgba_const(0x21_25_2b),
    term_fg: rgba_const(0xc8_ce_d8),
    prompt: rgba_const(0x98_c3_79),
    match_: rgba_const(0x48_3e_2c),
    match_fg: rgba_const(0xe5_c0_7b),
    current_match: rgba_const(0xe5_c0_7b),
    current_match_fg: rgba_const(0x21_25_2b),
    backdrop: rgba_alpha(0x18_1a_1f, 0.72),
    sidebar: rgba_const(0x21_25_2b),
};

pub const NORD: Palette = Palette {
    bg: rgba_const(0x2e_34_40),
    rail: rgba_const(0x24_29_33),
    surface: rgba_const(0x35_3c_4a),
    raised: rgba_const(0x3b_42_52),
    hover: rgba_const(0x43_4c_5e),
    border: rgba_const(0x4c_56_6a),
    line: rgba_const(0x3b_42_52),
    text: rgba_const(0xec_ef_f4),
    muted: rgba_const(0xb8_c2_d4),
    faint: rgba_const(0x8f_9b_b3),
    accent: rgba_const(0x88_c0_d0),
    accent_weak: rgba_const(0x2d_44_4d),
    accent_contrast: rgba_const(0x1e_24_2b),
    blue: rgba_const(0x88_ad_d0),
    warn: rgba_const(0xeb_cb_8b),
    red: rgba_const(0xec_89_93),
    term: rgba_const(0x24_29_33),
    term_fg: rgba_const(0xe5_e9_f0),
    prompt: rgba_const(0xa3_be_8c),
    match_: rgba_const(0x4c_44_34),
    match_fg: rgba_const(0xeb_cb_8b),
    current_match: rgba_const(0xeb_cb_8b),
    current_match_fg: rgba_const(0x24_29_33),
    backdrop: rgba_alpha(0x1b_1f_27, 0.72),
    sidebar: rgba_const(0x24_29_33),
};

pub const CATPPUCCIN_LATTE: Palette = Palette {
    bg: rgba_const(0xef_f1_f5),
    rail: rgba_const(0xe6_e9_ef),
    surface: rgba_const(0xff_ff_ff),
    raised: rgba_const(0xe6_e9_ef),
    hover: rgba_const(0xdc_e0_e8),
    border: rgba_const(0xcc_d0_da),
    line: rgba_const(0xdc_e0_e8),
    text: rgba_const(0x4c_4f_69),
    muted: rgba_const(0x5c_5f_77),
    faint: rgba_const(0x6e_71_89),
    accent: rgba_const(0x0c_71_77),
    accent_weak: rgba_const(0xdc_f3_f4),
    accent_contrast: rgba_const(0xff_ff_ff),
    blue: rgba_const(0x1a_5e_e6),
    warn: rgba_const(0x9a_5b_04),
    red: rgba_const(0xd2_0f_39),
    term: rgba_const(0xf8_f9_fc),
    term_fg: rgba_const(0x4c_4f_69),
    prompt: rgba_const(0x2f_7d_1e),
    match_: rgba_const(0xf7_e7_c4),
    match_fg: rgba_const(0x4c_37_10),
    current_match: rgba_const(0x9b_5b_0a),
    current_match_fg: rgba_const(0xff_f8_ec),
    backdrop: rgba_alpha(0x1e_1e_2e, 0.45),
    sidebar: rgba_const(0xe6_e9_ef),
};

pub const GITHUB_LIGHT: Palette = Palette {
    bg: rgba_const(0xf6_f8_fa),
    rail: rgba_const(0xee_f2_f6),
    surface: rgba_const(0xff_ff_ff),
    raised: rgba_const(0xef_f2_f5),
    hover: rgba_const(0xe6_eb_f0),
    border: rgba_const(0xd0_d7_de),
    line: rgba_const(0xe1_e6_ec),
    text: rgba_const(0x1f_23_28),
    muted: rgba_const(0x59_63_6e),
    faint: rgba_const(0x6b_74_80),
    accent: rgba_const(0x1a_7f_37),
    accent_weak: rgba_const(0xe2_f7_e8),
    accent_contrast: rgba_const(0xff_ff_ff),
    blue: rgba_const(0x09_69_da),
    warn: rgba_const(0x9a_67_00),
    red: rgba_const(0xcf_22_2e),
    term: rgba_const(0xff_ff_ff),
    term_fg: rgba_const(0x1f_23_28),
    prompt: rgba_const(0x1a_7f_37),
    match_: rgba_const(0xff_f3_c4),
    match_fg: rgba_const(0x4d_38_00),
    current_match: rgba_const(0x8c_53_00),
    current_match_fg: rgba_const(0xff_f9_eb),
    backdrop: rgba_alpha(0x1b_1f_24, 0.42),
    sidebar: rgba_const(0xf0_f3_f6),
};

impl ThemeMode {
    #[must_use]
    pub const fn palette(self) -> &'static Palette {
        match self {
            ThemeMode::CatppuccinMocha => &CATPPUCCIN_MOCHA,
            ThemeMode::TokyoNight => &TOKYO_NIGHT,
            ThemeMode::OneDark => &ONE_DARK,
            ThemeMode::Nord => &NORD,
            ThemeMode::CatppuccinLatte => &CATPPUCCIN_LATTE,
            ThemeMode::GitHubLight => &GITHUB_LIGHT,
        }
    }
}

/// Default monospace family; bundled via `assets/fonts/cascadia-mono` and
/// registered at startup by [`crate::fonts::load_embedded_fonts`].
pub const MONO_FONT: &str = crate::fonts::BUNDLED_MONO_FAMILY;
pub const UI_FONT: &str = "Segoe UI";

use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::component::theme::ThemeMode as KitThemeMode;
use gpui_kit::component::theme::ThemeTokens as KitThemeTokens;
use gpui_kit::px;

fn mix_rgba(base: Rgba, target: Rgba, weight: f32) -> Rgba {
    let t = weight.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    Rgba {
        r: base.r * inv + target.r * t,
        g: base.g * inv + target.g * t,
        b: base.b * inv + target.b * t,
        a: base.a,
    }
}

fn hover_tone(color: Rgba, is_dark: bool) -> gpui_kit::Hsla {
    let target = if is_dark {
        rgba_const(0xff_ff_ff)
    } else {
        rgba_const(0x00_00_00)
    };
    mix_rgba(color, target, 0.10).into()
}

fn active_tone(color: Rgba, is_dark: bool) -> gpui_kit::Hsla {
    let weight = if is_dark { 0.14 } else { 0.18 };
    mix_rgba(color, rgba_const(0x00_00_00), weight).into()
}

/// Apply the selected community palette to `gpui-kit`'s global theme tokens.
///
/// Must be called after `gpui_kit::init`, and re-invoked whenever the active
/// `ThemeMode` changes (Settings selection, `settings.json` import, or daemon
/// config sync).
pub fn apply_brand(cx: &mut gpui_kit::App, mode: ThemeMode) {
    let p = mode.palette();
    let is_dark = mode.is_dark();
    let kit_mode = if is_dark {
        KitThemeMode::Dark
    } else {
        KitThemeMode::Light
    };
    KitTheme::change(kit_mode, None, cx);
    KitTheme::update(cx, |t| {
        t.mode = kit_mode;
        t.font_family = UI_FONT.into();
        t.mono_font_family = MONO_FONT.into();
        t.font_size = px(13.0);
        t.mono_font_size = px(12.5);
        t.radius = px(6.0);
        t.radius_lg = px(10.0);
        t.window_radius = px(8.0);

        let c = &mut t.colors;
        // Base surfaces and typography
        c.background = p.bg.into();
        c.foreground = p.text.into();
        c.border = p.border.into();
        c.input = p.raised.into();
        c.ring = p.accent.into();
        c.overlay = p.backdrop.into();
        c.window_border = p.border.into();
        c.selection = p.accent_weak.into();
        // Primary button & links
        c.primary = p.accent.into();
        c.primary_foreground = p.accent_contrast.into();
        c.primary_hover = hover_tone(p.accent, is_dark);
        c.primary_active = active_tone(p.accent, is_dark);
        c.link = p.blue.into();
        c.link_hover = hover_tone(p.blue, is_dark);
        c.link_active = active_tone(p.blue, is_dark);
        // Secondary and hover states
        c.secondary = p.raised.into();
        c.secondary_foreground = p.text.into();
        c.secondary_hover = p.hover.into();
        c.secondary_active = p.hover.into();
        c.muted = p.hover.into();
        c.muted_foreground = p.muted.into();
        c.accent = p.accent_weak.into();
        c.accent_foreground = p.text.into();
        // Button variants
        c.button = p.raised.into();
        c.button_foreground = p.text.into();
        c.button_hover = p.hover.into();
        c.button_active = p.hover.into();
        c.button_primary = p.accent.into();
        c.button_primary_foreground = p.accent_contrast.into();
        c.button_primary_hover = hover_tone(p.accent, is_dark);
        c.button_primary_active = active_tone(p.accent, is_dark);
        c.button_secondary = p.raised.into();
        c.button_secondary_foreground = p.text.into();
        c.button_secondary_hover = p.hover.into();
        c.button_secondary_active = p.hover.into();
        c.button_danger = p.red.into();
        c.button_danger_foreground = p.accent_contrast.into();
        c.button_danger_hover = hover_tone(p.red, is_dark);
        c.button_danger_active = active_tone(p.red, is_dark);
        c.button_info = p.blue.into();
        c.button_info_foreground = p.accent_contrast.into();
        c.button_info_hover = hover_tone(p.blue, is_dark);
        c.button_info_active = active_tone(p.blue, is_dark);
        c.button_warning = p.warn.into();
        c.button_warning_foreground = p.accent_contrast.into();
        c.button_warning_hover = hover_tone(p.warn, is_dark);
        c.button_warning_active = active_tone(p.warn, is_dark);
        c.button_success = p.accent.into();
        c.button_success_foreground = p.accent_contrast.into();
        c.button_success_hover = hover_tone(p.accent, is_dark);
        c.button_success_active = active_tone(p.accent, is_dark);
        // Semantic status colors
        c.danger = p.red.into();
        c.danger_foreground = p.accent_contrast.into();
        c.danger_hover = hover_tone(p.red, is_dark);
        c.danger_active = active_tone(p.red, is_dark);
        c.warning = p.warn.into();
        c.warning_foreground = p.accent_contrast.into();
        c.warning_hover = hover_tone(p.warn, is_dark);
        c.warning_active = active_tone(p.warn, is_dark);
        c.success = p.accent.into();
        c.success_foreground = p.accent_contrast.into();
        c.success_hover = hover_tone(p.accent, is_dark);
        c.success_active = active_tone(p.accent, is_dark);
        c.info = p.blue.into();
        c.info_foreground = p.accent_contrast.into();
        c.info_hover = hover_tone(p.blue, is_dark);
        c.info_active = active_tone(p.blue, is_dark);
        // Popovers / Cards
        c.popover = p.surface.into();
        c.popover_foreground = p.text.into();
        // Title Bar / Sidebar
        c.title_bar = p.rail.into();
        c.title_bar_border = p.line.into();
        c.sidebar = p.sidebar.into();
        c.sidebar_border = p.line.into();
        c.sidebar_foreground = p.muted.into();
        c.sidebar_accent = p.hover.into();
        c.sidebar_accent_foreground = p.text.into();
        c.sidebar_primary = p.accent.into();
        c.sidebar_primary_foreground = p.accent_contrast.into();
        // Tabs
        c.tab = p.surface.into();
        c.tab_bar = p.surface.into();
        c.tab_bar_segmented = p.raised.into();
        c.tab_active = p.term.into();
        c.tab_foreground = p.muted.into();
        c.tab_active_foreground = p.text.into();
        // Lists / Tables
        c.list = p.surface.into();
        c.list_hover = p.hover.into();
        c.list_active = p.hover.into();
        c.list_active_border = p.border.into();
        c.list_even = p.bg.into();
        c.list_head = p.raised.into();
        c.list_highlight_foreground = p.accent.into();
        c.table = p.surface.into();
        c.table_head = p.raised.into();
        c.table_head_foreground = p.muted.into();
        c.table_even = p.bg.into();
        c.table_hover = p.hover.into();
        c.table_active = p.hover.into();
        c.table_active_border = p.border.into();
        c.table_row_border = p.line.into();
        c.table_foot = p.surface.into();
        c.table_foot_foreground = p.muted.into();
        // Controls
        c.switch = p.faint.into();
        c.switch_thumb = p.accent_contrast.into();
        c.progress_bar = p.accent.into();
        c.skeleton = p.hover.into();
        c.caret = p.prompt.into();
        c.slider_bar = p.hover.into();
        c.slider_thumb = p.accent.into();
        c.accordion = p.surface.into();
        c.group_box = p.surface.into();
        c.group_box_foreground = p.muted.into();
        c.description_list_label = p.muted.into();
        c.description_list_label_foreground = p.text.into();
        c.status_bar = p.rail.into();
        c.status_bar_border = p.line.into();
        c.drag_border = p.border.into();
        c.drop_target = p.accent_weak.into();
        c.scrollbar = p.line.into();
        c.scrollbar_thumb = p.faint.into();
        c.scrollbar_thumb_hover = p.muted.into();
        // Base hue slots
        c.red = p.red.into();
        c.red_light = p.red.into();
        c.blue = p.blue.into();
        c.blue_light = p.blue.into();
        c.green = p.accent.into();
        c.green_light = p.accent.into();

        // Synchronize all legacy `ThemeTokens` slots (and `gpui_base` via `Theme::update`)
        // from the updated `ThemeColor` palette so components such as Dialog/Notification/Button
        // never inherit stale Light-mode tokens.
        t.tokens = KitThemeTokens::from(t.colors);
    });
}

#[cfg(test)]
mod search_tests {
    use std::collections::HashSet;

    use super::{Rgba, ThemeMode};

    fn luminance(color: Rgba) -> f32 {
        let linear = |c: f32| {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
    }

    fn contrast_ratio(fg: Rgba, bg: Rgba) -> f32 {
        let (a, b) = (luminance(fg), luminance(bg));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn search_and_text_are_legible_in_all_community_themes() {
        for mode in ThemeMode::ALL {
            let p = mode.palette();
            for (name, fg, bg) in [
                ("match", p.match_fg, p.match_),
                ("current_match", p.current_match_fg, p.current_match),
                ("text/bg", p.text, p.bg),
                ("text/surface", p.text, p.surface),
                ("text/raised", p.text, p.raised),
                ("text/hover", p.text, p.hover),
                ("term_fg/term", p.term_fg, p.term),
                ("muted/bg", p.muted, p.bg),
                ("muted/surface", p.muted, p.surface),
                ("muted/rail", p.muted, p.rail),
                ("muted/sidebar", p.muted, p.sidebar),
                ("muted/raised", p.muted, p.raised),
                ("accent_contrast/accent", p.accent_contrast, p.accent),
                ("accent_contrast/red", p.accent_contrast, p.red),
                ("accent_contrast/warn", p.accent_contrast, p.warn),
                ("accent_contrast/blue", p.accent_contrast, p.blue),
                ("accent/bg", p.accent, p.bg),
                ("accent/surface", p.accent, p.surface),
                ("accent/term", p.accent, p.term),
                ("accent/accent_weak", p.accent, p.accent_weak),
                ("red/bg", p.red, p.bg),
                ("red/surface", p.red, p.surface),
                ("red/term", p.red, p.term),
                ("warn/bg", p.warn, p.bg),
                ("warn/surface", p.warn, p.surface),
                ("warn/term", p.warn, p.term),
                ("blue/bg", p.blue, p.bg),
                ("blue/surface", p.blue, p.surface),
                ("prompt/term", p.prompt, p.term),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= 4.5,
                    "theme {mode:?} pair {name} contrast ratio {ratio:.2} below WCAG AA (4.5)",
                );
            }
            for (name, bg) in [("faint/bg", p.bg), ("faint/surface", p.surface)] {
                let ratio = contrast_ratio(p.faint, bg);
                assert!(
                    ratio >= 3.5,
                    "theme {mode:?} pair {name} contrast ratio {ratio:.2} below 3.5",
                );
            }
        }
    }

    #[test]
    fn theme_setting_round_trips_and_keeps_legacy_aliases() {
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        for mode in ThemeMode::ALL {
            assert!(ids.insert(mode.id()), "duplicate id {}", mode.id());
            assert!(
                keys.insert(mode.i18n_key()),
                "duplicate i18n key {}",
                mode.i18n_key()
            );
            assert_eq!(ThemeMode::from_setting(mode.id()), mode);
        }
        assert_eq!(ThemeMode::from_setting("dark"), ThemeMode::CatppuccinMocha);
        assert_eq!(ThemeMode::from_setting("Dark"), ThemeMode::CatppuccinMocha);
        assert_eq!(
            ThemeMode::from_setting("system"),
            ThemeMode::CatppuccinMocha
        );
        assert_eq!(ThemeMode::from_setting("light"), ThemeMode::CatppuccinLatte);
        assert_eq!(ThemeMode::from_setting("LIGHT"), ThemeMode::CatppuccinLatte);
        assert_eq!(
            ThemeMode::from_setting("Tokyo-Night"),
            ThemeMode::TokyoNight
        );
        assert_eq!(ThemeMode::from_setting("  NORD  "), ThemeMode::Nord);
        assert_eq!(
            ThemeMode::from_setting("unknown"),
            ThemeMode::CatppuccinMocha
        );
        assert_eq!(ThemeMode::default(), ThemeMode::CatppuccinMocha);
        assert!(ThemeMode::default().is_dark());
    }

    #[test]
    fn hex_color_parsing_and_formatting_support_alpha() {
        use super::{format_hex_rgba, parse_hex_color};

        let opaque = parse_hex_color("#1a2b3c").expect("6-digit hex");
        assert_eq!(format_hex_rgba(opaque), "#1A2B3C");
        assert!((opaque.a - 1.0).abs() < f32::EPSILON);

        let short = parse_hex_color("#0f8").expect("3-digit hex");
        assert_eq!(format_hex_rgba(short), "#00FF88");

        let short_alpha = parse_hex_color("#0f80").expect("4-digit hex");
        assert_eq!(format_hex_rgba(short_alpha), "#00FF8800");

        let with_alpha = parse_hex_color("#89B4FA5C").expect("8-digit hex");
        assert_eq!(format_hex_rgba(with_alpha), "#89B4FA5C");
        assert!((with_alpha.a - (f32::from(0x5c_u8) / 255.0)).abs() < 0.005);

        assert!(parse_hex_color("#12345").is_none());
        assert!(parse_hex_color("#+12345").is_none());
        assert!(parse_hex_color("89B4FA").is_none());
        assert!(parse_hex_color("#gggggg").is_none());

        assert_eq!(
            format_hex_rgba(gpui_kit::Rgba {
                r: f32::NAN,
                g: f32::INFINITY,
                b: f32::NEG_INFINITY,
                a: 1.0,
            }),
            "#000000"
        );
    }
}
