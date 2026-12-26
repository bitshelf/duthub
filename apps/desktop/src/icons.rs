//! Icon assets (ported from prototype SVG sprites in a 1:1 ratio) + gpui `AssetSource`.

use std::borrow::Cow;

use gpui_kit::{Svg, svg};

include!("icons_gen.rs");

/// App-specific icons kept outside the generated sprite table so `scripts/gen-icons.pl`
/// does not overwrite them. All use root `stroke="#000"` so GPUI tints them via `text_color`.
const EXTRA_ICONS: &[(&str, &str)] = &[
    (
        "maximize-2",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M15 3h6v6M21 3l-7 7M3 21l7-7M9 21H3v-6"/></svg>"##,
    ),
    (
        "shrink",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14 10l7-7M20 10h-6V4M3 21l7-7M4 14h6v6"/></svg>"##,
    ),
    (
        "chevron-down",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m6 9 6 6 6-6"/></svg>"##,
    ),
    (
        "chevron-right",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="m9 6 6 6-6 6"/></svg>"##,
    ),
    (
        "pin",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V6h1a2 2 0 0 0 0-4H8a2 2 0 0 0 0 4h1z"/></svg>"##,
    ),
    (
        "laptop",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M2 20h20"/></svg>"##,
    ),
    (
        "globe",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/></svg>"##,
    ),
    (
        "more-horizontal",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="6" cy="12" r="1"/><circle cx="12" cy="12" r="1"/><circle cx="18" cy="12" r="1"/></svg>"##,
    ),
    (
        "info",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><path d="M12 16v-4M12 8h.01"/></svg>"##,
    ),
    (
        "camera",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3l-2.5-3z"/><circle cx="12" cy="13" r="3"/></svg>"##,
    ),
    (
        "keyboard",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="5" width="20" height="14" rx="2"/><path d="M6 9h.01M10 9h.01M14 9h.01M18 9h.01M6 13h.01M10 13h.01M14 13h.01M18 13h.01M8 16h8"/></svg>"##,
    ),
    (
        "mouse",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="6" y="3" width="12" height="18" rx="6"/><path d="M12 7v4"/></svg>"##,
    ),
    (
        "layers",
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>"##,
    ),
];

/// `icon("menu")` → gpui svg element (color controlled by `.text_color()`, size controlled by
/// `.size()`).
#[must_use]
pub fn icon(name: &str) -> Svg {
    svg().path(format!("icons/{name}.svg"))
}

/// Kit Icon packaging: Uses the same sprite asset path as before (resolved through the global
/// `AssetSource`). This makes it suitable for use in containers like Kit Button.
#[must_use]
pub fn kit_icon(name: &str) -> gpui_kit::component::Icon {
    gpui_kit::component::Icon::empty().path(format!("icons/{name}.svg"))
}

/// GPUI `AssetSource`: Reads from the icon table embedded during compilation process (no dependency
/// on the file system).
#[derive(Debug)]
pub struct IconAssets;

impl gpui_kit::AssetSource for IconAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        // Bundled fonts are served through the same asset source as icons.
        if let Some((_, bytes)) = crate::fonts::FONT_ASSETS
            .iter()
            .find(|(asset_path, _)| *asset_path == path)
        {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        // Brand images shared with the Home page and window icon tooling.
        if path == "images/app-icon.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../../assets/images/app-icon.png"
            ))));
        }
        if path == "images/logo.png" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../../assets/images/logo.png"
            ))));
        }
        if path == "icons/tab-search.svg" {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../../assets/icons/tab-search.svg"
            ))));
        }
        let Some(name) = path
            .strip_prefix("icons/")
            .and_then(|p| p.strip_suffix(".svg"))
        else {
            return kit_fallback(path);
        };
        match lookup(name) {
            Some(doc) => Ok(Some(Cow::Borrowed(doc.as_bytes()))),
            // The kit includes embedded Lucide icons for use in TitleBar windows and other
            // purposes.
            None => kit_fallback(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        if path == crate::fonts::FONT_DIR {
            return Ok(crate::fonts::FONT_ASSETS
                .iter()
                .map(|(asset_path, _)| gpui_kit::SharedString::from(*asset_path))
                .collect());
        }
        Ok(ICONS
            .iter()
            .chain(EXTRA_ICONS.iter())
            .map(|(name, _)| gpui_kit::SharedString::from(format!("icons/{name}.svg")))
            .chain(std::iter::once("icons/tab-search.svg".into()))
            .collect())
    }
}

fn lookup(name: &str) -> Option<&'static str> {
    EXTRA_ICONS
        .iter()
        .chain(ICONS.iter())
        .find(|(n, _)| *n == name)
        .map(|(_, doc)| *doc)
}

/// Kit includes embedded assets for rollback purposes (complete set of Lucide components for
/// gpui-kit-assets).
fn kit_fallback(path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
    gpui_kit::AssetSource::load(&gpui_kit::assets::Assets, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_sprite_icons_resolve() {
        assert!(ICONS.len() >= 40);
        assert!(lookup("menu").is_some());
        assert!(lookup("spark").is_some());
        assert!(lookup("panel-right").is_some());
        assert!(lookup("maximize-2").is_some());
        assert!(lookup("shrink").is_some());
        assert!(lookup("chevron-down").is_some());
        assert!(lookup("chevron-right").is_some());
        assert!(lookup("pin").is_some());
        assert!(lookup("keyboard").is_some());
        assert!(lookup("mouse").is_some());
        assert!(lookup("not-exist").is_none());
        // Every SVG carries a root stroke so GPUI can tint it via text_color.
        for (name, doc) in ICONS.iter().chain(EXTRA_ICONS.iter()) {
            assert!(
                doc.contains("stroke=\"#000\""),
                "The icon {name} lacks a root stroke element."
            );
        }
    }
}
