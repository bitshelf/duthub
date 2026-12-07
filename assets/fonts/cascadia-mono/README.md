# Cascadia Mono

Bundled terminal/monospace font for duthub.

| Field | Value |
| --- | --- |
| Upstream | https://github.com/microsoft/cascadia-code |
| Release | `v2407.24` (`CascadiaCode-2407.24.zip`) |
| Asset URL | https://github.com/microsoft/cascadia-code/releases/download/v2407.24/CascadiaCode-2407.24.zip |
| Downloaded | 2026-12-07 |
| License | SIL Open Font License 1.1 (`OFL.txt`) |
| Copyright | Copyright (c) 2019 - Present, Microsoft Corporation, with Reserved Font Name Cascadia Code. |

The two files below are the unmodified variable-font members
`ttf/CascadiaMono.ttf` and `ttf/CascadiaMonoItalic.ttf` of the release archive.
Both expose named instances at weights 200, 300, 350, 400, 600 and 700 (Bold),
so DirectWrite resolves regular and bold faces from the same files through
`IDWriteFontSetBuilder1::AddFontFile`. GPUI registers them at startup.

| File | SHA-256 |
| --- | --- |
| `CascadiaMono.ttf` | `08026f617eea315caca59898784e999f6cdb2d0c34d2040deeb042bcdc359fa2` |
| `CascadiaMonoItalic.ttf` | `d9d23dfb03c6844448a24cf0337a657ac99965262874d2e6fb5b82ac0ac08c4d` |
| Release archive | `e67a68ee3386db63f48b9054bd196ea752bc6a4ebb4df35adce6733da50c8474` |

`OFL.txt` is the upstream `LICENSE` file from the same tag. The license text is
also compiled into the executable and shown in the app under
Settings > About > Third-party licenses.

To refresh: download the archive from the release pinned above, verify the
archive hash, extract `ttf/CascadiaMono*.ttf` from `ttf/` (not `ttf/static/`),
update this table, and rerun the desktop tests.
