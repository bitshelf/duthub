# Bundled fonts

Font files are compiled into the desktop binaries with `include_bytes!` and
registered with GPUI at startup (`apps/desktop/src/fonts.rs`). The asset source
also serves them under the `fonts/` prefix.

## Layout

- `fonts/<family>/` — font binaries plus the upstream license text.
- `icons/` — UI SVG glyphs served through the `icons/` asset prefix.
- `images/` — brand raster images; `app-icon.ico` is embedded as Windows
  resource ID 1 and is used for the window, taskbar and tray icon.
- `licenses/` — third-party notices for assets embedded in the executable
  (currently the Lucide icon set).

## Licensing

Brand images and icons are part of duthub and covered by the repository
`LICENSE` (Apache-2.0). Bundled third-party assets keep their upstream
licenses, and their complete notices are compiled into the executable:

- `fonts/cascadia-mono/` — Cascadia Mono, SIL Open Font License 1.1. See
  `OFL.txt` in that directory and the "Third-party font" section in `NOTICE`.
- `licenses/lucide.txt` — Lucide icon set (ISC; Feather-derived icons MIT),
  copied verbatim from `gpui-kit-assets` 0.12.0 `LICENSE-LUCIDE` and bundled
  through that crate. See the "Third-party icons" section in `NOTICE`.
