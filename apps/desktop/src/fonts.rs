//! Bundled fonts registered with GPUI at startup.
//!
//! Includes the unmodified Cascadia Mono variable fonts from
//! `assets/fonts/cascadia-mono/` (SIL Open Font License 1.1) and the unmodified
//! `SymbolsNerdFont-Regular.ttf` icon fallback font from
//! `assets/fonts/nerd-fonts/` (MIT + attributed upstream glyph sets). Startup
//! follows zed's embedded font loading: enumerate the `fonts` asset directory,
//! read every TTF through the asset source, then hand the bytes to
//! `TextSystem::add_fonts`.

use std::borrow::Cow;

/// Family name exposed by the bundled Cascadia Mono faces.
pub const BUNDLED_MONO_FAMILY: &str = "Cascadia Mono";

/// Family name exposed by the bundled Symbols Nerd Font icon fallback face.
pub const BUNDLED_ICON_FALLBACK_FAMILY: &str = "Symbols Nerd Font";

/// Asset directory served by [`crate::icons::IconAssets`] for font files.
pub const FONT_DIR: &str = "fonts";

/// Every bundled font file, addressed by the path reported through
/// `AssetSource::list`.
pub const FONT_ASSETS: &[(&str, &[u8])] = &[
    (
        "fonts/cascadia-mono/CascadiaMono.ttf",
        include_bytes!("../../../assets/fonts/cascadia-mono/CascadiaMono.ttf"),
    ),
    (
        "fonts/cascadia-mono/CascadiaMonoItalic.ttf",
        include_bytes!("../../../assets/fonts/cascadia-mono/CascadiaMonoItalic.ttf"),
    ),
    (
        "fonts/nerd-fonts/SymbolsNerdFont-Regular.ttf",
        include_bytes!("../../../assets/fonts/nerd-fonts/SymbolsNerdFont-Regular.ttf"),
    ),
];

/// Registers the bundled fonts with the GPUI text system.
///
/// Missing or unreadable font data is reported and skipped, so the theme's
/// families resolve through GPUI's fallback stack instead of aborting startup.
pub fn load_embedded_fonts(cx: &gpui_kit::App) {
    let asset_source = cx.asset_source();
    let Ok(paths) = asset_source.list(FONT_DIR) else {
        tracing::warn!("failed to enumerate bundled fonts");
        return;
    };
    let mut fonts: Vec<Cow<'static, [u8]>> = Vec::with_capacity(paths.len());
    for path in paths {
        if !path.ends_with(".ttf") {
            continue;
        }
        match asset_source.load(&path) {
            Ok(Some(bytes)) => fonts.push(bytes),
            Ok(None) => tracing::warn!(path = %path, "bundled font missing from asset source"),
            Err(error) => tracing::warn!(path = %path, %error, "failed to read bundled font"),
        }
    }
    let registered = fonts.len();
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        tracing::warn!(%error, "failed to register bundled fonts");
        return;
    }
    let all_names = cx.text_system().all_font_names();
    let available = all_names
        .iter()
        .any(|name| name.eq_ignore_ascii_case(BUNDLED_MONO_FAMILY));
    let icon_fallback_available = all_names
        .iter()
        .any(|name| name.eq_ignore_ascii_case(BUNDLED_ICON_FALLBACK_FAMILY));
    tracing::info!(
        registered,
        available,
        family = BUNDLED_MONO_FAMILY,
        icon_fallback_available,
        icon_fallback_family = BUNDLED_ICON_FALLBACK_FAMILY,
        "bundled fonts registered"
    );
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;

    use super::*;

    #[test]
    fn bundled_fonts_are_true_type() {
        for (path, bytes) in FONT_ASSETS {
            assert!(bytes.len() > 1024, "{path} is unexpectedly small");
            assert!(
                bytes.starts_with(&[0x00, 0x01, 0x00, 0x00])
                    || bytes.starts_with(b"true")
                    || bytes.starts_with(b"OTTO"),
                "{path} is not a TrueType/OpenType font"
            );
        }
    }

    #[test]
    fn asset_source_serves_bundled_fonts() {
        let assets = crate::icons::IconAssets;
        let paths = assets.list(FONT_DIR).expect("list fonts");
        assert_eq!(paths.len(), FONT_ASSETS.len());
        for (expected_path, expected_bytes) in FONT_ASSETS {
            let bytes = assets
                .load(expected_path)
                .expect("load font")
                .expect("font present");
            assert_eq!(bytes.as_ref(), *expected_bytes);
        }
    }
}
