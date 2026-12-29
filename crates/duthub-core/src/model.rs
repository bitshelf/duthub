//! v1 configuration schema (`settings.json` / `duts.json`).
//!
//! Field shapes match the prototype `settingsFile()` / `dutsFile()` JSON output; see
//! `.specify/specs/002-data-model-persistence/spec.md` for semantics. Unknown fields are tolerated by `serde` for forward
//! compatibility, and optional fields carry defaults.

use serde::{Deserialize, Serialize};

/// Root object of `settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsFile {
    pub version: u32,
    pub appearance: Appearance,
    #[serde(default)]
    pub terminal: TerminalSettings,
    #[serde(default)]
    pub commands: Vec<QuickCommand>,
    #[serde(default, rename = "flashTools")]
    pub flash_tools: Vec<FlashToolPreset>,
    #[serde(default)]
    pub agent: AgentSettings,
    #[serde(default)]
    pub tools: ToolsSettings,
    /// A2A interconnection settings (the `a2a` section; tokens never touch disk and live in the
    /// OS keyring).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a: Option<A2aConfig>,
    /// Working directory root for logs, captures, exports, and runtime data.
    /// `None` defaults to the executable's directory; CLI flags can override this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dut_storage_gib: Option<u32>,
    /// Global pop-up alert settings: only the per-source suppression list.
    /// The legacy global on/off switch has been removed; an old
    /// `enabled` key is ignored by serde and every DUT defaults to enabled
    /// unless its `alertsByDut` entry disables it. The section is omitted from
    /// disk when empty (docs/examples/settings.json roundtrip stays lossless).
    #[serde(default, skip_serializing_if = "global_alerts_is_default")]
    pub alerts: GlobalAlertSettings,
    /// Unified Agent access authentication and exclusive control settings (`.specify/specs/004-security-sandbox/spec.md`):
    /// credentials, grants, auth toggle, MCP port, and lease TTL.
    /// Legacy `settings.json` files without this section deserialize to the default (auth off, no
    /// credentials), and the section is omitted on serialize when equal to the default so
    /// `roundtrip.rs` stays unchanged.
    #[serde(
        default,
        skip_serializing_if = "crate::agent_access::agent_access_is_default"
    )]
    pub agent_access: crate::agent_access::AgentAccessSettings,
    /// Serial terminal settings (top-level `serial` section alongside control devices): prompt
    /// highlight rules, key mappings, scrollback buffer, and session log options.
    /// Legacy `settings.json` files without this section deserialize to defaults, and the section
    /// is omitted on serialize when equal to the default so `roundtrip.rs` stays unchanged.
    #[serde(default, skip_serializing_if = "serial_is_default")]
    pub serial: SerialSettings,
}

impl SettingsFile {
    #[must_use]
    pub fn dut_storage_gib(&self) -> u32 {
        self.dut_storage_gib
            .filter(|limit| *limit > 0)
            .unwrap_or(crate::dut_quota::DEFAULT_DUT_STORAGE_GIB)
    }
}

/// Per-DUT pop-up alert settings (`duts.json` `alertsByDut`):
/// `suppressedSources` stores stable source keys (`heartbeat` / `serial` /
/// `serialGarbled` / `control` / `agent`, see the desktop alerts module).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertSettings {
    #[serde(default = "default_alerts_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub suppressed_sources: Vec<String>,
}

/// Global pop-up alert settings (`settings.json` `alerts`): per-source
/// suppression list and taskbar/tray notification mute toggle. There is
/// deliberately no global on/off switch any more; a DUT is silenced by
/// `duts.json` `alertsByDut.<id>.enabled = false`, and non-DUT subjects (relay
/// boards, generic agent notices) can only be silenced by suppressing a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalAlertSettings {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed_sources: Vec<String>,
    /// Suppress taskbar button flashing and tray balloon/icon alerts while hidden or minimized.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mute_taskbar_alerts: bool,
}

fn global_alerts_is_default(alerts: &GlobalAlertSettings) -> bool {
    alerts == &GlobalAlertSettings::default()
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self {
            enabled: default_alerts_enabled(),
            suppressed_sources: Vec::new(),
        }
    }
}

fn default_alerts_enabled() -> bool {
    true
}

/// Local A2A metadata and remote peer directory (tokens live in the OS keyring).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct A2aConfig {
    #[serde(default = "default_a2a_agent_name")]
    pub agent_name: String,
    #[serde(default = "default_a2a_port")]
    pub port: u16,
    #[serde(default)]
    pub peers: Vec<A2aPeer>,
}

impl Default for A2aConfig {
    fn default() -> Self {
        Self {
            agent_name: default_a2a_agent_name(),
            port: default_a2a_port(),
            peers: Vec::new(),
        }
    }
}

fn default_a2a_agent_name() -> String {
    "Duthub Agent".into()
}
fn default_a2a_port() -> u16 {
    8790
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct A2aPeer {
    pub id: String,
    pub name: String,
    pub card_url: String,
}

/// Per-DUT A2A pre-configuration (runtime lives in `duthub-a2a`; tokens live in the OS keyring at
/// `a2a/<dut_id>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DutA2aConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_a2a_port")]
    pub port: u16,
    /// When omitted, the UI falls back to the DUT name.
    #[serde(default)]
    pub agent_name: String,
    /// Listener bind address; `None` / omitted defaults to `127.0.0.1` (loopback only).
    /// Non-loopback or other bind values are classified as `NeedsProductSignoff` at runtime and
    /// rejected (ADR-2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bind_addr: Option<String>,
}

impl Default for DutA2aConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: default_a2a_port(),
            agent_name: String::new(),
            bind_addr: None,
        }
    }
}

fn dut_a2a_is_default(config: &DutA2aConfig) -> bool {
    config == &DutA2aConfig::default()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Appearance {
    pub theme: String,
    pub language: String,
    pub platform: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat JSON settings schema preserved for settings.json compatibility"
)]
pub struct TerminalSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f32>,
    /// Scroll back to the bottom whenever new terminal output arrives.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scroll_on_output: bool,
    /// Scroll back to the bottom when typing or pasting into the terminal.
    #[serde(default)]
    pub jump_to_latest: bool,
    #[serde(default)]
    pub show_command_bar: bool,
    #[serde(default)]
    pub tab_numbers: bool,
    #[serde(default)]
    pub tab_status_icons: bool,
    #[serde(default)]
    pub include_ansi: bool,
}

fn default_match_color() -> String {
    "#edbe7a".into()
}

/// Visual shape of the terminal cursor cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TerminalCursorStyle {
    #[default]
    Block,
    Underline,
    Bar,
    Hollow,
}

/// Cursor blink cadence preset in serial terminal settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CursorBlinkSpeed {
    #[default]
    System,
    Slow,
    Normal,
    Fast,
    Custom,
}

impl CursorBlinkSpeed {
    /// Preset blink half-period in milliseconds (`None` for `System` and `Custom`).
    #[must_use]
    pub const fn preset_interval_ms(self) -> Option<u32> {
        match self {
            Self::Slow => Some(800),
            Self::Normal => Some(500),
            Self::Fast => Some(250),
            Self::System | Self::Custom => None,
        }
    }
}

/// Optional GPU shadow/animation effect applied to the terminal cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CursorShader {
    #[default]
    Off,
    Glow,
    Pulse,
    SmoothFade,
}

/// Serial terminal settings (top-level `serial` section).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat JSON serial settings schema matches settings.json compatibility contract"
)]
pub struct SerialSettings {
    /// Prompt regex highlight rules: applied in order, first-match wins without overlap. Legacy
    /// `terminal.promptHighlight` (single rule, never wired to rendering) is seeded first on load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlight_rules: Vec<PromptRule>,
    /// Keyboard backspace byte (`None` = `0x7f` DEL; `CtrlH` = `0x08` for shells/tools that expect it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backspace: Option<SerialBackspace>,
    /// Keyboard Enter line ending (`None` = CR; `Lf` / `Crlf` optional; keyboard path only, MCP
    /// line endings are configured separately).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enter_ending: Option<SerialEnterEnding>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub paste_on_right_click: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub copy_on_select: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub play_animation_on_copy: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub paste_on_middle_click: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub trim_trailing_whitespace_on_paste: bool,
    /// Custom selection foreground color (`#RRGGBB` / `#RRGGBBAA`); `None` follows active theme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_foreground: Option<String>,
    /// Custom selection background color (`#RRGGBB` / `#RRGGBBAA`); `None` follows active theme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_background: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_cursor_style")]
    pub cursor_style: TerminalCursorStyle,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_force_style: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub cursor_blink: bool,
    #[serde(default, skip_serializing_if = "is_default_blink_speed")]
    pub cursor_blink_speed: CursorBlinkSpeed,
    #[serde(
        default = "default_blink_interval_ms",
        skip_serializing_if = "is_default_blink_interval_ms"
    )]
    pub cursor_blink_interval_ms: u32,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_one_f32"
    )]
    pub cursor_thickness: f32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cursor_rounded_corners: bool,
    #[serde(default, skip_serializing_if = "is_default_cursor_shader")]
    pub cursor_shader: CursorShader,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub hide_mouse_while_typing: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub smooth_scrolling: bool,
    #[serde(
        default = "default_one_f32",
        skip_serializing_if = "is_default_one_f32"
    )]
    pub scroll_speed_multiplier: f32,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub scroll_with_wheel_click: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub ctrl_scroll_changes_font_size: bool,
    /// Terminal scrollback buffer size in rows (`None` = [`DEFAULT_SCROLLBACK_ROWS`], allocated lazily on demand).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_rows: Option<u32>,
    /// Optional custom shell-comment marker appended to single-line MCP Agent commands
    /// (`None` uses [`AGENT_COMMAND_MARKER`], `# [agent]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_command_marker: Option<String>,
    /// Whether the operator explicitly deleted the built-in Agent command highlight rule
    /// so automatic seeding/upgrade does not re-add it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_rule_dismissed: bool,
}

impl Default for SerialSettings {
    fn default() -> Self {
        Self {
            highlight_rules: Vec::new(),
            backspace: None,
            enter_ending: None,
            paste_on_right_click: false,
            copy_on_select: true,
            play_animation_on_copy: true,
            paste_on_middle_click: true,
            trim_trailing_whitespace_on_paste: true,
            selection_foreground: None,
            selection_background: None,
            cursor_style: TerminalCursorStyle::Block,
            cursor_force_style: false,
            cursor_blink: true,
            cursor_blink_speed: CursorBlinkSpeed::System,
            cursor_blink_interval_ms: DEFAULT_CURSOR_BLINK_INTERVAL_MS,
            cursor_thickness: DEFAULT_CURSOR_THICKNESS,
            cursor_rounded_corners: false,
            cursor_shader: CursorShader::Off,
            hide_mouse_while_typing: true,
            smooth_scrolling: true,
            scroll_speed_multiplier: DEFAULT_SCROLL_SPEED_MULTIPLIER,
            scroll_with_wheel_click: true,
            ctrl_scroll_changes_font_size: true,
            scrollback_rows: None,
            agent_command_marker: None,
            agent_rule_dismissed: false,
        }
    }
}

impl SerialSettings {
    /// Return the cursor blink half-period clamped to the supported range.
    #[must_use]
    pub fn effective_cursor_blink_interval_ms(&self) -> u32 {
        self.cursor_blink_interval_ms
            .clamp(MIN_CURSOR_BLINK_INTERVAL_MS, MAX_CURSOR_BLINK_INTERVAL_MS)
    }

    /// Return a finite cursor thickness multiplier clamped to the supported range.
    #[must_use]
    pub fn effective_cursor_thickness(&self) -> f32 {
        if self.cursor_thickness.is_finite() {
            self.cursor_thickness
                .clamp(MIN_CURSOR_THICKNESS, MAX_CURSOR_THICKNESS)
        } else {
            DEFAULT_CURSOR_THICKNESS
        }
    }

    /// Return a finite scroll speed multiplier clamped to the supported range.
    #[must_use]
    pub fn effective_scroll_speed_multiplier(&self) -> f32 {
        if self.scroll_speed_multiplier.is_finite() {
            self.scroll_speed_multiplier
                .clamp(MIN_SCROLL_SPEED_MULTIPLIER, MAX_SCROLL_SPEED_MULTIPLIER)
        } else {
            DEFAULT_SCROLL_SPEED_MULTIPLIER
        }
    }

    /// Return the validated shell-comment marker used for MCP Agent command tagging.
    #[must_use]
    pub fn effective_agent_command_marker(&self) -> &str {
        self.agent_command_marker
            .as_deref()
            .map(str::trim)
            .filter(|marker| is_valid_agent_command_marker(marker))
            .unwrap_or(AGENT_COMMAND_MARKER)
    }

    /// Build the default prompt highlight rule set using the active Agent command marker.
    #[must_use]
    pub fn default_highlight_rules(&self) -> Vec<PromptRule> {
        default_highlight_rules_for_marker(self.effective_agent_command_marker())
    }
}

/// Default shell-comment marker appended to single-line MCP Agent commands.
pub const AGENT_COMMAND_MARKER: &str = "# [agent]";
/// Default highlight foreground color for MCP Agent commands (warm amber).
pub const AGENT_COMMAND_COLOR: &str = "#edbe7a";
/// Maximum allowed character length for a customized Agent command marker.
pub const MAX_AGENT_COMMAND_MARKER_CHARS: usize = 64;

/// Validate a customizable shell-comment marker for MCP Agent command tagging.
///
/// The trimmed marker must be non-empty, at most [`MAX_AGENT_COMMAND_MARKER_CHARS`]
/// characters long, and free of ASCII control characters (including CR, LF, tab, ESC, and DEL).
#[must_use]
pub fn is_valid_agent_command_marker(marker: &str) -> bool {
    let trimmed = marker.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_AGENT_COMMAND_MARKER_CHARS
        && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// Escape regex metacharacters so a literal marker embeds safely in a `PromptRule` pattern.
fn escape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Reverse [`escape_regex_literal`] escapes for a built-in Agent command marker.
fn unescape_regex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
            continue;
        }
        out.push(ch);
    }
    out
}

/// Scan a single line (outside a heredoc) tracking POSIX quote state across lines.
/// Stops at an unquoted word-start `#` shell comment so comments do not affect quotes
/// or backslash continuations. Returns `(ends_with_unescaped_backslash, saw_heredoc)`.
fn scan_posix_line_state(line: &str, in_single: &mut bool, in_double: &mut bool) -> (bool, bool) {
    let mut iter = line.chars().peekable();
    let mut escaped = false;
    let mut prev: Option<char> = None;
    let mut saw_heredoc = false;
    while let Some(ch) = iter.next() {
        if escaped {
            escaped = false;
            prev = Some(ch);
            continue;
        }
        if *in_single {
            if ch == '\'' {
                *in_single = false;
            }
            prev = Some(ch);
            continue;
        }
        if *in_double {
            match ch {
                '\\' => escaped = true,
                '"' => *in_double = false,
                _ => {}
            }
            prev = Some(ch);
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' => *in_single = true,
            '"' => *in_double = true,
            '<' if prev != Some('<') && iter.peek() == Some(&'<') => {
                let mut lookahead = iter.clone();
                let _ = lookahead.next();
                if lookahead.peek() != Some(&'<') {
                    saw_heredoc = true;
                }
            }
            '#' if prev.is_none_or(|p| {
                p.is_ascii_whitespace() || matches!(p, ';' | '&' | '|' | '(' | ')')
            }) =>
            {
                break;
            }
            _ => {}
        }
        prev = Some(ch);
    }
    (escaped && !*in_single, saw_heredoc)
}

fn split_physical_lines(text: &str) -> Vec<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            let end = if bytes.get(i + 1) == Some(&b'\n') {
                i + 2
            } else {
                i + 1
            };
            lines.push((&text[start..i], &text[i..end]));
            start = end;
            i = end;
        } else if bytes[i] == b'\n' {
            lines.push((&text[start..i], &text[i..=i]));
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    if start < bytes.len() {
        lines.push((&text[start..], ""));
    }
    lines
}

/// Append a shell-comment marker to safe single-line and non-heredoc multi-line Agent commands.
///
/// Leaves empty/whitespace inputs, heredocs (`<<`, excluding here-strings `<<<`), inputs with
/// unsupported control characters, dangling trailing line continuations (`\`), unclosed POSIX
/// quotes, invalid markers, and already-tagged lines untouched. On multi-line inputs, only
/// complete statement lines and closing continuation lines receive the marker so quoted strings
/// and backslash continuations remain syntactically intact.
///
/// Marker mode targets POSIX shells (appending a `#` comment); non-POSIX consoles such as
/// U-Boot or RTOS shells receiving multi-line commands should disable highlighting per DUT via
/// `serial_exec(commandTag=false)` or `SerialConfig.highlight_agent_commands = false`.
#[must_use]
pub fn append_agent_command_marker<'a>(text: &'a str, marker: &str) -> std::borrow::Cow<'a, str> {
    let marker = marker.trim();
    if !is_valid_agent_command_marker(marker) {
        return std::borrow::Cow::Borrowed(text);
    }
    let (body, ending) = if let Some(stripped) = text.strip_suffix("\r\n") {
        (stripped, "\r\n")
    } else if let Some(stripped) = text.strip_suffix('\r') {
        (stripped, "\r")
    } else if let Some(stripped) = text.strip_suffix('\n') {
        (stripped, "\n")
    } else {
        (text, "")
    };
    if body.trim().is_empty() {
        return std::borrow::Cow::Borrowed(text);
    }
    if body
        .bytes()
        .any(|b| (b < 0x20 && !matches!(b, b'\t' | b'\r' | b'\n')) || b == 0x7f)
    {
        return std::borrow::Cow::Borrowed(text);
    }
    if !body.contains(['\r', '\n']) {
        let trimmed_end = body.trim_end();
        if trimmed_end.ends_with(marker) {
            return std::borrow::Cow::Borrowed(text);
        }
        let trailing_backslashes = trimmed_end
            .bytes()
            .rev()
            .take_while(|&b| b == b'\\')
            .count();
        if trailing_backslashes % 2 == 1 {
            return std::borrow::Cow::Borrowed(text);
        }
        let mut in_single = false;
        let mut in_double = false;
        let (escaped, saw_heredoc) = scan_posix_line_state(body, &mut in_single, &mut in_double);
        if in_single || in_double || escaped || saw_heredoc {
            return std::borrow::Cow::Borrowed(text);
        }
        let clean_body = body.trim_end_matches([' ', '\t']);
        return std::borrow::Cow::Owned(format!("{clean_body} {marker}{ending}"));
    }

    // Multi-line command path: reject heredocs, unclosed quotes, and dangling continuations.
    let lines = split_physical_lines(text);
    let mut in_single = false;
    let mut in_double = false;
    let mut dangling_continuation = false;
    let mut taggable = Vec::with_capacity(lines.len());
    let mut taggable_count = 0usize;
    for &(line_body, _) in &lines {
        let (ends_with_bs, saw_heredoc) =
            scan_posix_line_state(line_body, &mut in_single, &mut in_double);
        if saw_heredoc {
            return std::borrow::Cow::Borrowed(text);
        }
        let can_tag = !line_body.trim().is_empty()
            && !line_body.trim_end().ends_with(marker)
            && !in_single
            && !in_double
            && !ends_with_bs;
        if can_tag {
            taggable_count = taggable_count.saturating_add(1);
        }
        taggable.push(can_tag);
        dangling_continuation = ends_with_bs;
    }
    if in_single || in_double || dangling_continuation || taggable_count == 0 {
        return std::borrow::Cow::Borrowed(text);
    }
    let extra = taggable_count
        .checked_mul(marker.len().saturating_add(1))
        .unwrap_or(0);
    let cap = text.len().checked_add(extra).unwrap_or(text.len());
    let mut out = String::with_capacity(cap);
    for ((line_body, line_ending), should_tag) in lines.into_iter().zip(taggable) {
        if should_tag {
            out.push_str(line_body.trim_end_matches([' ', '\t']));
            out.push(' ');
            out.push_str(marker);
            out.push_str(line_ending);
        } else {
            out.push_str(line_body);
            out.push_str(line_ending);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Default cursor blink half-period in milliseconds.
pub const DEFAULT_CURSOR_BLINK_INTERVAL_MS: u32 = 500;
/// Minimum configurable cursor blink half-period in milliseconds.
pub const MIN_CURSOR_BLINK_INTERVAL_MS: u32 = 100;
/// Maximum configurable cursor blink half-period in milliseconds.
pub const MAX_CURSOR_BLINK_INTERVAL_MS: u32 = 2_000;
/// Default cursor thickness multiplier.
pub const DEFAULT_CURSOR_THICKNESS: f32 = 1.0;
/// Minimum configurable cursor thickness multiplier.
pub const MIN_CURSOR_THICKNESS: f32 = 0.5;
/// Maximum configurable cursor thickness multiplier.
pub const MAX_CURSOR_THICKNESS: f32 = 3.0;
/// Default terminal scroll speed multiplier.
pub const DEFAULT_SCROLL_SPEED_MULTIPLIER: f32 = 1.0;
/// Minimum configurable terminal scroll speed multiplier.
pub const MIN_SCROLL_SPEED_MULTIPLIER: f32 = 0.2;
/// Maximum configurable terminal scroll speed multiplier.
pub const MAX_SCROLL_SPEED_MULTIPLIER: f32 = 5.0;

/// Default terminal scrollback buffer size in rows (allocated lazily on demand).
pub const DEFAULT_SCROLLBACK_ROWS: u32 = 500_000;
/// Minimum configurable terminal scrollback buffer size in rows.
pub const MIN_SCROLLBACK_ROWS: u32 = 100;
/// Maximum configurable terminal scrollback buffer size in rows.
pub const MAX_SCROLLBACK_ROWS: u32 = 10_000_000;

fn serial_is_default(serial: &SerialSettings) -> bool {
    serial == &SerialSettings::default()
}

const fn default_blink_interval_ms() -> u32 {
    DEFAULT_CURSOR_BLINK_INTERVAL_MS
}

const fn default_one_f32() -> f32 {
    1.0
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_default_cursor_style(value: &TerminalCursorStyle) -> bool {
    *value == TerminalCursorStyle::Block
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_default_blink_speed(value: &CursorBlinkSpeed) -> bool {
    *value == CursorBlinkSpeed::System
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_default_blink_interval_ms(value: &u32) -> bool {
    *value == DEFAULT_CURSOR_BLINK_INTERVAL_MS
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_default_one_f32(value: &f32) -> bool {
    (*value - 1.0).abs() < f32::EPSILON
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_default_cursor_shader(value: &CursorShader) -> bool {
    *value == CursorShader::Off
}

/// Single prompt regex highlight rule (render-time overlay only; does not alter the byte stream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRule {
    #[serde(default)]
    pub regex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default = "default_match_color")]
    pub color: String,
    #[serde(default = "default_rule_enabled")]
    pub enabled: bool,
}

impl PromptRule {
    pub(crate) const OLD_USER_HOST_PATTERN: &str = r"[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+";
    pub const USER_HOST_PATTERN: &str = r"^(?:\([^)\s]+\)[ \t]+)?\[?(?P<highlight>[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+)(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)[$#](?:\s|$)";
    pub(crate) const OLD_ANDROID_HOST_PATTERN: &str = r"^[0-9]+\|[A-Za-z0-9_.-]+";
    pub(crate) const OLD_ANDROID_HOST_PATTERN_V2: &str =
        r"^(?P<highlight>(?:[0-9]+\|)?[A-Za-z0-9_.-]+):[~/][^\s$#]*[ \t]*[$#](?:\s|$)";
    pub const ANDROID_HOST_PATTERN: &str = r"^(?P<highlight>(?:[0-9]+\|)?[A-Za-z0-9_.-]+):(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*[$#](?:\s|$)";
    pub(crate) const OLD_PATH_PATTERN: &str = r":[~/][^\s$#]*";
    pub const PATH_PATTERN: &str = r"^(?:\([^)\s]+\)[ \t]+)?\[?(?:[A-Za-z0-9_.-]+@|[0-9]+\|)?[A-Za-z0-9_.-]+(?P<highlight>:(?:~[^\s\]$#]*|/(?:[^/\s\]$#][^\s\]$#]*)?))\]?[ \t]*[$#](?:\s|$)";
    pub(crate) const OLD_SUFFIX_PATTERN: &str = r"[$#]\s*$";
    pub const SUFFIX_PATTERN: &str = concat!(
        r"^(?:",
        r"(?:\([^)\s]+\)[ \t]+)?\[?[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)",
        r"|(?:[0-9]+\|)?[A-Za-z0-9_.-]+:(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*",
        r"|(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*",
        r"|[A-Za-z0-9_.-]+[ \t]*",
        r")?(?P<highlight>[$#])[ \t]*$"
    );
    const V1_AGENT_COMMAND_PROMPT_PREFIX: &str = concat!(
        r"^(?:",
        r"(?:\([^)\s]+\)[ \t]+)?\[?[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)[$#][ \t]+",
        r"|(?:[0-9]+\|)?[A-Za-z0-9_.-]+:(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*[$#][ \t]+",
        r"|[A-Za-z0-9_.-]+[$#][ \t]+",
        r"|[$#][ \t]+",
        r"|=>[ \t]+",
        r")?"
    );
    const V1_AGENT_COMMAND_HIGHLIGHT_OPEN: &str = r"(?P<highlight>[^\r\n]*?[ \t]";
    const V1_AGENT_COMMAND_HIGHLIGHT_CLOSE: &str = r"(?:\\[rn])*[ \t]*)$";
    const AGENT_COMMAND_PROMPT_PREFIX: &str = concat!(
        r"^(?:",
        r"(?:\([^)\s]+\)[ \t]+)?\[?[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)[$#][ \t]+",
        r"|(?:[0-9]+\|)?[A-Za-z0-9_.-]+:(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*[$#][ \t]+",
        r"|(?:~[^\s$#]*|/(?:[^\s$#]*)?)[ \t]*[$#][ \t]+",
        r"|[A-Za-z0-9_.-]+[$#][ \t]+",
        r"|[$#][ \t]+",
        r"|=>[ \t]+",
        r")?"
    );
    const AGENT_COMMAND_HIGHLIGHT_OPEN: &str = r"(?P<highlight>(?:[^\r\n]*?[ \t])?";
    const AGENT_COMMAND_HIGHLIGHT_CLOSE: &str = r"[^\r\n]*)$";
    /// Default regex pattern highlighting commands tagged with [`AGENT_COMMAND_MARKER`].
    pub const AGENT_COMMAND_PATTERN: &str = concat!(
        r"^(?:",
        r"(?:\([^)\s]+\)[ \t]+)?\[?[A-Za-z0-9_.-]+@[A-Za-z0-9_.-]+(?::[~/][^\s\]$#]*\]?[ \t]*|:[^\s\]$#]+\]?|[ \t]+[^\s\]$#]+\][ \t]*|\]?)[$#][ \t]+",
        r"|(?:[0-9]+\|)?[A-Za-z0-9_.-]+:(?:~[^\s$#]*|/(?:[^/\s$#][^\s$#]*)?)[ \t]*[$#][ \t]+",
        r"|(?:~[^\s$#]*|/(?:[^\s$#]*)?)[ \t]*[$#][ \t]+",
        r"|[A-Za-z0-9_.-]+[$#][ \t]+",
        r"|[$#][ \t]+",
        r"|=>[ \t]+",
        r")?(?P<highlight>(?:[^\r\n]*?[ \t])?# \[agent\][^\r\n]*)$"
    );

    /// Build the non-overlapping highlight pattern for a shell-comment marker.
    ///
    /// Falls back to [`AGENT_COMMAND_MARKER`] when `marker` fails validation.
    #[must_use]
    pub fn agent_command_pattern_for(marker: &str) -> String {
        let trimmed = marker.trim();
        let effective = if is_valid_agent_command_marker(trimmed) {
            trimmed
        } else {
            AGENT_COMMAND_MARKER
        };
        format!(
            "{}{}{}{}",
            Self::AGENT_COMMAND_PROMPT_PREFIX,
            Self::AGENT_COMMAND_HIGHLIGHT_OPEN,
            escape_regex_literal(effective),
            Self::AGENT_COMMAND_HIGHLIGHT_CLOSE
        )
    }

    /// Return `true` when `regex` matches the built-in Agent command highlight template
    /// (current v2 or superseded v1).
    #[must_use]
    pub fn is_builtin_agent_command_pattern(regex: &str) -> bool {
        regex == Self::AGENT_COMMAND_PATTERN
            || (regex.starts_with(Self::AGENT_COMMAND_PROMPT_PREFIX)
                && regex.contains(Self::AGENT_COMMAND_HIGHLIGHT_OPEN)
                && regex.ends_with(Self::AGENT_COMMAND_HIGHLIGHT_CLOSE))
            || Self::is_legacy_builtin_agent_command_pattern(regex)
    }

    /// Return `true` when `regex` matches the superseded v1 built-in Agent command template.
    #[must_use]
    pub(crate) fn is_legacy_builtin_agent_command_pattern(regex: &str) -> bool {
        Self::extract_v1_agent_escaped_marker(regex).is_some()
    }

    fn extract_v1_agent_escaped_marker(regex: &str) -> Option<&str> {
        let rest = regex
            .strip_prefix(Self::V1_AGENT_COMMAND_PROMPT_PREFIX)?
            .strip_prefix(Self::V1_AGENT_COMMAND_HIGHLIGHT_OPEN)?
            .strip_suffix(Self::V1_AGENT_COMMAND_HIGHLIGHT_CLOSE)?;
        (!rest.is_empty()).then_some(rest)
    }

    /// Extract the unescaped literal marker from a built-in Agent command highlight pattern
    /// (current v2 or superseded v1).
    #[must_use]
    pub fn extract_builtin_agent_marker(regex: &str) -> Option<String> {
        let escaped = regex
            .strip_prefix(Self::AGENT_COMMAND_PROMPT_PREFIX)
            .and_then(|rest| rest.strip_prefix(Self::AGENT_COMMAND_HIGHLIGHT_OPEN))
            .and_then(|rest| rest.strip_suffix(Self::AGENT_COMMAND_HIGHLIGHT_CLOSE))
            .filter(|rest| !rest.is_empty())
            .or_else(|| Self::extract_v1_agent_escaped_marker(regex))?;
        let marker = unescape_regex_literal(escaped);
        is_valid_agent_command_marker(&marker).then_some(marker)
    }

    /// Upgrade a superseded v1 built-in Agent command pattern to v2 while preserving its marker.
    #[must_use]
    pub(crate) fn upgrade_legacy_agent_command_pattern(regex: &str) -> Option<String> {
        let escaped_marker = Self::extract_v1_agent_escaped_marker(regex)?;
        Some(format!(
            "{}{}{}{}",
            Self::AGENT_COMMAND_PROMPT_PREFIX,
            Self::AGENT_COMMAND_HIGHLIGHT_OPEN,
            escaped_marker,
            Self::AGENT_COMMAND_HIGHLIGHT_CLOSE
        ))
    }

    /// Construct the default built-in highlight rule for the supplied Agent marker.
    #[must_use]
    pub fn default_agent_command_rule_for(marker: &str) -> Self {
        Self {
            regex: Self::agent_command_pattern_for(marker),
            description: None,
            color: AGENT_COMMAND_COLOR.into(),
            enabled: true,
        }
    }
}

impl Default for PromptRule {
    fn default() -> Self {
        Self {
            regex: String::new(),
            description: None,
            color: default_match_color(),
            enabled: default_rule_enabled(),
        }
    }
}

/// Built-in prompt highlight rules, modelled on sermcp's semantic overlay:
/// `user@host` green, Android `status|host` green, the prompt path blue,
/// MCP-tagged Agent commands amber, and the trailing `$`/`#` sigil near-white.
/// The Agent command rule is ordered before [`PromptRule::SUFFIX_PATTERN`] so
/// custom markers ending in `#` or `$` keep their amber highlight.
#[must_use]
pub fn default_highlight_rules() -> Vec<PromptRule> {
    default_highlight_rules_for_marker(AGENT_COMMAND_MARKER)
}

/// Build the built-in prompt highlight rules parameterized by a custom Agent marker.
#[must_use]
pub fn default_highlight_rules_for_marker(marker: &str) -> Vec<PromptRule> {
    vec![
        PromptRule {
            regex: PromptRule::USER_HOST_PATTERN.into(),
            description: None,
            color: "#7ec699".into(),
            enabled: true,
        },
        PromptRule {
            regex: PromptRule::ANDROID_HOST_PATTERN.into(),
            description: None,
            color: "#7ec699".into(),
            enabled: true,
        },
        PromptRule {
            regex: PromptRule::PATH_PATTERN.into(),
            description: None,
            color: "#56a8f5".into(),
            enabled: true,
        },
        PromptRule::default_agent_command_rule_for(marker),
        PromptRule {
            regex: PromptRule::SUFFIX_PATTERN.into(),
            description: None,
            color: "#c8ccd4".into(),
            enabled: true,
        },
    ]
}

fn default_rule_enabled() -> bool {
    true
}

/// Keyboard backspace byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SerialBackspace {
    /// `0x7f` (DEL, default erase byte for most Linux shells).
    Del,
    /// `0x08` (Ctrl-H, needed by some BSP shells and legacy tools).
    CtrlH,
}

/// Keyboard Enter line ending (keyboard path only; MCP/heartbeat writes use their own session
/// line-ending policy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SerialEnterEnding {
    /// `\r` (default).
    Cr,
    /// `\n`.
    Lf,
    /// `\r\n`.
    Crlf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuickCommand {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub icon: String,
}

/// Built-in flashing tool driver identifier persisted in `settings.json`.
///
/// Each variant maps to a code-isolated `FlashDriver` implementation in `duthub-flash`
/// (paralleling [`RelayDriverKind`] for relay boards). Adding a new `SoC` family (Allwinner,
/// NXP, `SpacemiT` RISC-V, D-Robotics, etc.) requires adding a variant here and a driver
/// module in `duthub-flash/src/drivers/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum FlashDriverKind {
    /// Rockchip `upgrade_tool` (`rkdeveloptool`-compatible CLI).
    #[default]
    #[serde(rename = "rockchip_upgrade_tool")]
    RockchipUpgradeTool,
}

impl FlashDriverKind {
    /// Every implemented flash tool driver, in settings display order.
    pub const ALL: &'static [Self] = &[Self::RockchipUpgradeTool];

    /// Canonical id written to `settings.json`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::RockchipUpgradeTool => "rockchip_upgrade_tool",
        }
    }

    /// `SoC` vendor display label for this driver.
    #[must_use]
    pub const fn soc_vendor(self) -> &'static str {
        match self {
            Self::RockchipUpgradeTool => "Rockchip",
        }
    }

    /// Default preset display name when creating a new entry for this driver.
    #[must_use]
    pub const fn default_name(self) -> &'static str {
        match self {
            Self::RockchipUpgradeTool => "upgrade_tool",
        }
    }

    /// Default bare executable name resolved from tool storage or `PATH`.
    #[must_use]
    pub const fn default_executable(self) -> &'static str {
        match self {
            Self::RockchipUpgradeTool => "upgrade_tool",
        }
    }

    /// Lowercase firmware image extensions accepted by this driver (without leading dots).
    #[must_use]
    pub const fn allowed_image_extensions(self) -> &'static [&'static str] {
        match self {
            Self::RockchipUpgradeTool => &["img", "bin"],
        }
    }

    /// Whether this driver accepts an explicit target selector when multiple boards are attached.
    #[must_use]
    pub const fn supports_target_select(self) -> bool {
        match self {
            Self::RockchipUpgradeTool => true,
        }
    }

    /// Resolve a saved driver id or legacy executable alias.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        let trimmed = id.trim();
        if trimmed.eq_ignore_ascii_case("rockchip_upgrade_tool")
            || trimmed.eq_ignore_ascii_case("upgrade_tool")
        {
            Some(Self::RockchipUpgradeTool)
        } else {
            None
        }
    }
}

/// Settings-level flashing tool entry bound to a code-defined [`FlashDriverKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashToolPreset {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub driver: FlashDriverKind,
    pub executable: String,
}

impl FlashToolPreset {
    /// Construct a default preset entry for the given built-in driver.
    #[must_use]
    pub fn for_driver(driver: FlashDriverKind) -> Self {
        Self {
            id: format!("preset-{}", driver.default_executable()),
            name: driver.default_name().into(),
            driver,
            executable: driver.default_executable().into(),
        }
    }

    /// Built-in default preset for Rockchip `upgrade_tool` (extensionless across Windows and Linux).
    #[must_use]
    pub fn builtin_rockchip_upgrade_tool() -> Self {
        Self::for_driver(FlashDriverKind::RockchipUpgradeTool)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSettings {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ModelProvider>,
    /// Explicitly selected provider id from the Agent model catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_provider_id: Option<String>,
    /// Explicitly selected model id paired with [`AgentSettings::active_provider_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub protocol: crate::llm::Provider,
    pub enabled: bool,
    #[serde(default)]
    pub models: Vec<ProviderModel>,
}

fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn is_true(value: &bool) -> bool {
    *value
}

/// Supported input modalities for a configured LLM model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "four independent LLM input modality checkboxes persisted in settings.json"
)]
pub struct ModelInputModalities {
    /// Text input is always enabled.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub text: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub image: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub video: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pdf: bool,
}

impl Default for ModelInputModalities {
    fn default() -> Self {
        Self {
            text: true,
            image: false,
            video: false,
            pdf: false,
        }
    }
}

impl ModelInputModalities {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// True when the model accepts visual inputs (images or video).
    #[must_use]
    pub fn supports_vision(&self) -> bool {
        self.image || self.video
    }
}

/// Optional model feature flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    #[serde(default, skip_serializing_if = "is_false")]
    pub structured_output: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub web_search: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mid_conversation_system: bool,
}

impl ModelCapabilities {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModel {
    pub id: String,
    pub enabled: bool,
    /// Context window size in tokens (e.g. `1_000_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Maximum output tokens per response (e.g. `128_000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "ModelInputModalities::is_default")]
    pub input_modalities: ModelInputModalities,
    #[serde(default, skip_serializing_if = "ModelCapabilities::is_default")]
    pub capabilities: ModelCapabilities,
    /// Reasoning effort levels from low to high (e.g. `["low", "high", "max"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    /// Optional JSON object mapping reasoning parameters for the provider API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_params: Option<serde_json::Value>,
}

impl ProviderModel {
    #[must_use]
    pub fn new(id: impl Into<String>, enabled: bool) -> Self {
        Self {
            id: id.into(),
            enabled,
            ..Self::default()
        }
    }
}

fn default_debug_tool() -> String {
    "adb".into()
}

fn default_hdc() -> String {
    "hdc".into()
}

/// Skip serializing the default value so example round-trips remain semantically identical
/// (legacy `settings.json` has no `hdcExecutable` key).
fn is_default_hdc(tool: &str) -> bool {
    tool == "hdc"
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsSettings {
    #[serde(default = "default_adb")]
    pub adb_executable: String,
    /// `OpenHarmony` `hdc` executable (PATH command name or absolute path).
    #[serde(default = "default_hdc", skip_serializing_if = "is_default_hdc")]
    pub hdc_executable: String,
    #[serde(default, skip_serializing_if = "capture_is_empty")]
    pub capture: CaptureSettings,
    /// Download kernel (`duthub-tooldown`) settings: proxy policy for fetching
    /// external tools (adb/ffmpeg …) into `<config>/tools/`.
    /// Old settings.json has no such section → default (follow env proxy); the
    /// section is omitted on serialize when it equals the default
    /// (roundtrip.rs stays green, pitfalls #19/#24).
    #[serde(default, skip_serializing_if = "tool_download_is_default")]
    pub download: ToolDownloadSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureSettings {
    pub ffmpeg: String,
    pub ffplay: String,
    pub listen_ip: String,
    /// Idle seconds before an Agent-opened ephemeral capture is reclaimed.
    /// `None` = the desktop default (60s); hand-edited out-of-range values fall
    /// back to that default at read time (`capture_backend::effective_idle`).
    /// The key is skipped when absent so the default section still serializes
    /// to nothing (`capture_is_empty`, pitfalls #19/#24).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u32>,
    /// Keep the capture device and preview sampler alive for `idle_secs` after
    /// the desktop closes the monitor panel (OBS-style persistent source).
    /// Default `false`: closing the panel releases the device at once. Skipped
    /// when `false` so the default section still serializes to nothing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub keep_warm_on_close: bool,
    /// Open the active DUT's first bound capture source when the desktop
    /// connects (and when the active DUT changes) so the first monitor click
    /// reuses an already-locked device. Default `false`. The capture stays open
    /// until the monitor takes it over, the DUT or target changes, or the app
    /// exits. Skipped when `false` so the default section serializes to nothing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pre_warm_on_start: bool,
}

fn capture_is_empty(capture: &CaptureSettings) -> bool {
    capture == &CaptureSettings::default()
}

/// The `tools.download` section: download preferences for the install kernel
/// (duthub-tooldown). Configuration only — the desktop side maps `mode`/`url`
/// onto the kernel's proxy config (this crate does not depend on it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDownloadSettings {
    #[serde(default, skip_serializing_if = "download_proxy_is_default")]
    pub proxy: DownloadProxySettings,
    /// User overrides for the built-in tools' archive URLs.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub urls: std::collections::BTreeMap<String, String>,
}

fn tool_download_is_default(download: &ToolDownloadSettings) -> bool {
    download == &ToolDownloadSettings::default()
}

/// Download proxy policy: `off` ignores proxy environment variables
/// (direct connection), `env` follows HTTP(S)_PROXY and friends (default),
/// `custom` forces `url` (http/https/socks5, see duthub-tooldown's
/// `ProxyConfig`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProxySettings {
    #[serde(default, skip_serializing_if = "proxy_mode_is_default")]
    pub mode: DownloadProxyMode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

fn download_proxy_is_default(proxy: &DownloadProxySettings) -> bool {
    proxy == &DownloadProxySettings::default()
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires &T"
)]
fn proxy_mode_is_default(mode: &DownloadProxyMode) -> bool {
    *mode == DownloadProxyMode::default()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadProxyMode {
    /// Direct connection: ignore proxy environment variables entirely.
    Off,
    /// Follow the standard proxy environment variables (`HTTP_PROXY` etc.).
    #[default]
    Env,
    /// Force the configured proxy URL (http/https/socks5).
    Custom,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DutMediaConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub hdmi: CaptureInput,
    pub camera: CaptureInput,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<CaptureDevice>,
}

impl DutMediaConfig {
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled != Some(false)
            && (self.hdmi != CaptureInput::default()
                || self.camera != CaptureInput::default()
                || !self.devices.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureDevice {
    pub id: u32,
    #[serde(flatten)]
    pub input: CaptureInput,
}

pub const DEFAULT_HDMI_CAPTURE_DESC: &str =
    "HDMI video/audio capture stream from the DUT display output";
pub const DEFAULT_CAMERA_CAPTURE_DESC: &str =
    "External camera monitoring the DUT hardware or screen";
pub const DEFAULT_AUX_CAPTURE_DESC: &str = "Auxiliary video/audio capture stream for the DUT";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureInput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Older configurations enable an input by specifying a video device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub video: String,
    pub audio: String,
    pub video_size: String,
    pub frame_rate: String,
    /// Empty or zero selects an available port.
    pub port: String,
}

impl CaptureInput {
    #[must_use]
    pub fn effective_description<'a>(&'a self, default_desc: &'a str) -> &'a str {
        let trimmed = self.description.trim();
        if trimmed.is_empty() {
            default_desc
        } else {
            trimmed
        }
    }
    #[must_use]
    pub fn same_capture(&self, other: &Self) -> bool {
        self.is_enabled() == other.is_enabled()
            && self.video == other.video
            && self.audio == other.audio
            && self.video_size == other.video_size
            && self.frame_rate == other.frame_rate
            && self.port == other.port
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
            .unwrap_or_else(|| !self.video.trim().is_empty())
    }

    #[must_use]
    pub fn has_video(&self) -> bool {
        self.is_enabled() && !self.video.trim().is_empty()
    }
}

fn default_adb() -> String {
    "adb".into()
}

/// Root object of `duts.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DutsFile {
    pub version: u32,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relay_boards: Vec<RelayBoard>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub alerts_by_dut: std::collections::BTreeMap<String, AlertSettings>,
    /// Saved DUTs whose dedicated MCP listener is disabled.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub disabled_mcp_duts: std::collections::BTreeSet<String>,
    /// Saved DUTs whose dedicated MCP listener binds loopback only. An absent
    /// entry means the listener is reachable from the local network while the
    /// global `agentAccess.lanAccess` master switch is enabled.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub mcp_loopback_only_duts: std::collections::BTreeSet<String>,
    /// Saved custom DUT domains (hierarchical cgroup-like tree rooted at built-in `"root"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<crate::domain::DutDomain>,
    /// Saved custom domains whose dedicated MCP listener is disabled.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub disabled_mcp_domains: std::collections::BTreeSet<String>,
    /// Saved custom domains whose dedicated MCP listener binds loopback only.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub mcp_loopback_only_domains: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub duts: Vec<DutConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayBoard {
    pub id: String,
    pub name: String,
    pub host: String,
    pub node: String,
    pub driver: String,
    #[serde(default = "default_relay_channels")]
    pub channel_count: u8,
}

fn default_relay_channels() -> u8 {
    8
}

/// Relay driver ids accepted for USB serial relay boards.
///
/// The persisted `driver` field stays a string for backward compatibility.
/// Empty values and the legacy `usb-serial-relay` fallback resolve to CH340,
/// the only protocol implemented today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RelayDriverKind {
    /// CH340-class USB serial relay using the 4-byte `0xA0` protocol.
    Ch340,
}

impl RelayDriverKind {
    /// Every implemented relay driver, in settings display order.
    pub const ALL: &'static [Self] = &[Self::Ch340];

    /// Canonical id written to `duts.json`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Ch340 => "CH340",
        }
    }

    /// Resolve a saved driver id.
    ///
    /// Empty values and the legacy `usb-serial-relay` fallback resolve to
    /// CH340 because those configs could only have driven this backend.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim();
        if id.is_empty()
            || id.eq_ignore_ascii_case("CH340")
            || id.eq_ignore_ascii_case("usb-serial-relay")
        {
            Some(Self::Ch340)
        } else {
            None
        }
    }
}

impl DutsFile {
    /// Consolidate duplicated legacy USB serial relay definitions into shared relay boards while
    /// preserving original channel assignments.
    pub fn migrate_usb_relays(&mut self) {
        for dut in &mut self.duts {
            let RelayConfig::UsbSerial {
                host,
                node,
                driver,
                channels,
            } = &dut.relay
            else {
                continue;
            };
            let channel_count = channels
                .assigned()
                .max()
                .unwrap_or(0)
                .max(default_relay_channels());
            let Some(board_id) = (!node.trim().is_empty()).then(|| {
                if let Some(board) = self.relay_boards.iter_mut().find(|board| {
                    board.host == *host
                        && (board.node == *node
                            || (cfg!(windows) && board.node.eq_ignore_ascii_case(node)))
                }) {
                    board.channel_count = board.channel_count.max(channel_count);
                    board.id.clone()
                } else {
                    let id = format!("relay-{}", uuid::Uuid::new_v4());
                    self.relay_boards.push(RelayBoard {
                        id: id.clone(),
                        name: node.clone(),
                        host: host.clone(),
                        node: node.clone(),
                        driver: driver.clone(),
                        channel_count,
                    });
                    id
                }
            }) else {
                continue;
            };
            dut.relay = RelayConfig::UsbBoard {
                board_id,
                channels: channels.clone(),
            };
        }
    }

    #[must_use]
    pub fn resolve_relay(&self, relay: &RelayConfig) -> RelayConfig {
        let RelayConfig::UsbBoard { board_id, channels } = relay else {
            return relay.clone();
        };
        self.relay_boards
            .iter()
            .find(|board| board.id == *board_id)
            .map_or(RelayConfig::Disabled, |board| RelayConfig::UsbSerial {
                host: board.host.clone(),
                node: board.node.clone(),
                driver: board.driver.clone(),
                channels: channels.clone(),
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConfig {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub ports: Vec<PortInfo>,
    #[serde(default)]
    pub adb_devices: Vec<AdbDeviceInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortInfo {
    pub id: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub vid: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbDeviceInfo {
    pub id: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DutConfig {
    pub id: String,
    pub name: String,
    /// Owning custom domain ID (`None` or `Some("root")` places the DUT directly in `root`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_id: Option<String>,
    pub serial: SerialConfig,
    #[serde(default)]
    pub adb: AdbConfig,
    #[serde(default = "RelayConfig::disabled")]
    pub relay: RelayConfig,
    #[serde(default = "McpConfig::default_http")]
    pub mcp: McpConfig,
    /// Per-DUT A2A pre-configuration (omitted when default to keep legacy `duts.json` round-trips
    /// unchanged).
    #[serde(default, skip_serializing_if = "dut_a2a_is_default")]
    pub a2a: DutA2aConfig,
    #[serde(default)]
    pub flash: FlashConfig,
    #[serde(default, skip_serializing_if = "media_is_empty")]
    pub media: DutMediaConfig,
    /// Session heartbeat (omitted when default = disabled; agents may update via `heartbeat.set`).
    #[serde(default, skip_serializing_if = "heartbeat_is_default")]
    pub heartbeat: crate::heartbeat::HeartbeatConfig,
    /// Optional `OpenOCD` probe binding (omitted when default to keep legacy `duts.json` unchanged).
    #[serde(default, skip_serializing_if = "OpenOcdConfig::is_default")]
    pub openocd: OpenOcdConfig,
    /// Optional HID injection device binding (omitted when default to keep legacy `duts.json` unchanged).
    #[serde(default, skip_serializing_if = "HidConfig::is_default")]
    pub hid: HidConfig,
}

/// Per-DUT `OpenOCD` probe binding persisted inside `duts.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenOcdConfig {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    /// Interface adapter config (e.g. `cmsis-dap`, `ftdi/ft2232h`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub adapter: String,
    /// Optional USB probe serial number for multi-probe benches.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub probe_serial: String,
    /// Debug transport (`swd` | `jtag`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transport: String,
    /// Target script (e.g. `stm32f4x`, `rk3576`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub target: String,
    /// Optional adapter clock speed in kHz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_khz: Option<u32>,
    /// Optional explicit `OpenOCD` executable path (falls back to `PATH`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub executable: String,
    /// Additional `OpenOCD` command-line arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

impl OpenOcdConfig {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Per-DUT HID input injection binding persisted inside `duts.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HidConfig {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product_id: Option<u16>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_page: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<u16>,
}

impl HidConfig {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

fn media_is_empty(media: &DutMediaConfig) -> bool {
    media == &DutMediaConfig::default()
}

fn heartbeat_is_default(heartbeat: &crate::heartbeat::HeartbeatConfig) -> bool {
    heartbeat.is_default()
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "persisted camelCase JSON flags for independent per-DUT serial options"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SerialConfig {
    pub host: String,
    pub port: String,
    #[serde(default = "default_baud")]
    pub baud: u32,
    #[serde(default = "default_format")]
    pub format: String,
    /// Skip persisting serial logs to disk for this DUT (default `false`: logs persist to disk).
    #[serde(default, skip_serializing_if = "is_false")]
    pub disable_log_persistence: bool,
    /// Optional reference capture used to locate the beginning of the next boot cycle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_log: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub split_logs: bool,
    /// Minimum pairwise similarity required when learning a boot reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_similarity: Option<u8>,
    /// Highlight MCP Agent commands on the terminal: uses native OSC 3008 / OSC 133 semantic
    /// spans when available, falling back to appending the configured shell-comment marker
    /// (default `# [agent]`) on legacy POSIX shells. Non-POSIX consoles (such as U-Boot/RTOS)
    /// receiving multi-line commands should disable this per DUT (`serial_exec(commandTag=false)`
    /// or `false` here). Defaults to `true` (omitted on serialize when `true`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub highlight_agent_commands: bool,
    /// Protect disk serial logs, VT terminal, and boot learning from garbled RX
    /// caused by baud-rate mismatches. Defaults to `true` (omitted when `true`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub garble_guard: bool,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            host: "local".into(),
            port: String::new(),
            baud: default_baud(),
            format: default_format(),
            disable_log_persistence: false,
            reference_log: None,
            split_logs: false,
            reference_similarity: None,
            highlight_agent_commands: true,
            garble_guard: true,
        }
    }
}

/// Minimum supported serial baud rate.
pub const MIN_SERIAL_BAUD: u32 = 1;
/// Maximum supported serial baud rate.
pub const MAX_SERIAL_BAUD: u32 = 10_000_000;
/// Default TTL for temporary MCP Agent baud-rate overrides (seconds).
pub const DEFAULT_BAUD_OVERRIDE_TTL_SECS: u64 = 180;
/// Minimum allowed TTL for temporary MCP Agent baud-rate overrides (seconds).
pub const MIN_BAUD_OVERRIDE_TTL_SECS: u64 = 15;
/// Maximum allowed TTL for temporary MCP Agent baud-rate overrides (seconds).
pub const MAX_BAUD_OVERRIDE_TTL_SECS: u64 = 600;
/// Default passive RX verification window after `serial_set_baud` (ms).
pub const DEFAULT_BAUD_VERIFY_MS: u64 = 300;
/// Maximum passive RX verification window after `serial_set_baud` (ms).
pub const MAX_BAUD_VERIFY_MS: u64 = 3_000;

/// Return `true` when `baud` is within the supported serial baud-rate range.
#[must_use]
pub const fn is_valid_serial_baud(baud: u32) -> bool {
    baud >= MIN_SERIAL_BAUD && baud <= MAX_SERIAL_BAUD
}

pub const DEFAULT_BOOT_SIMILARITY: u8 =
    match u8::from_str_radix(env!("DUTHUB_DEFAULT_BOOT_SIMILARITY"), 10) {
        Ok(percent @ 1..=100) => percent,
        _ => panic!("Default boot similarity must be an integer between 1 and 100"),
    };

/// Client RPC timeout for `boot_learn.start` in seconds.
///
/// Covers three reboot cycles (power-off drain, quiet wait, and full boot
/// capture window) plus relay I/O and persistence headroom.
pub const BOOT_LEARN_RPC_TIMEOUT_SECS: u64 = 240;

fn default_baud() -> u32 {
    115_200
}
fn default_format() -> String {
    "8N1".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbConfig {
    #[serde(default = "default_adb_mode")]
    pub mode: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub serial: String,
    /// USB debug channel tool: `adb` | `hdc` (`OpenHarmony`).
    #[serde(
        default = "default_debug_tool",
        skip_serializing_if = "is_default_debug_tool"
    )]
    pub tool: String,
}

/// Skip serializing the default value so example round-trips remain semantically identical
/// (legacy `duts.json` has no `tool` key).
fn is_default_debug_tool(tool: &str) -> bool {
    tool == "adb"
}

impl Default for AdbConfig {
    fn default() -> Self {
        AdbConfig {
            mode: default_adb_mode(),
            host: String::new(),
            serial: String::new(),
            tool: "adb".into(),
        }
    }
}

impl AdbConfig {
    #[must_use]
    pub fn auto_detect(&self) -> bool {
        self.tool != "hdc" && self.mode == "auto"
    }
}

fn default_adb_mode() -> String {
    "disabled".into()
}

/// Control unit binding (JSON tag: `mode`). SNMP PDUs expose only Power and do not emulate Reset
/// or Recovery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RelayConfig {
    Disabled,
    UsbSerial {
        #[serde(default)]
        host: String,
        #[serde(default)]
        node: String,
        #[serde(default)]
        driver: String,
        #[serde(default)]
        channels: RelayChannels,
    },
    UsbBoard {
        #[serde(rename = "boardId")]
        board_id: String,
        #[serde(default)]
        channels: RelayChannels,
    },
    SnmpPdu {
        #[serde(default)]
        snmp: SnmpConfig,
        #[serde(default)]
        outlets: PduOutlets,
    },
}

impl RelayConfig {
    fn disabled() -> Self {
        RelayConfig::Disabled
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomRelayKey {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayChannels {
    #[serde(default)]
    pub power: Option<u8>,
    #[serde(default)]
    pub reset: Option<u8>,
    /// Power key channel (triggered via a short-circuit pulse).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_key: Option<u8>,
    /// Unified boot/download strap channel (held during reset or power-cycle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<u8>,
    /// Optional operator-defined descriptions keyed by built-in role (`power`, `reset`, `powerKey`, `download`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub descriptions: std::collections::BTreeMap<String, String>,
    /// User-defined relay keys with custom names, descriptions, and optional channel bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_keys: Vec<CustomRelayKey>,
}

impl RelayChannels {
    #[must_use]
    pub fn default_description(role_key: &str) -> &'static str {
        match role_key {
            "power" => "Main power supply relay for turning DUT power ON/OFF or power-cycling",
            "reset" => "Hardware reset pin relay for pulsing a hard board reset",
            "powerKey" | "power_key" => {
                "Power key button relay (short press to wake/sleep, long press to power on/off)"
            }
            "download" => {
                "Download / boot-strap pin relay held during reset or power-cycle to enter download/flashing mode"
            }
            _ => "",
        }
    }

    #[must_use]
    pub fn builtin_description(&self, role_key: &str) -> &str {
        self.descriptions
            .get(role_key)
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Self::default_description(role_key))
    }

    #[must_use]
    pub fn find_custom_key(&self, key_id_or_name: &str) -> Option<&CustomRelayKey> {
        let q = key_id_or_name.trim();
        if q.is_empty() {
            return None;
        }
        self.custom_keys
            .iter()
            .find(|k| k.id == q || k.name.trim().eq_ignore_ascii_case(q))
    }

    pub fn assigned(&self) -> impl Iterator<Item = u8> {
        [self.power, self.reset, self.power_key, self.download]
            .into_iter()
            .flatten()
            .chain(self.custom_keys.iter().filter_map(|k| k.channel))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnmpConfig {
    #[serde(default)]
    pub address: String,
    #[serde(default = "default_snmp_version")]
    pub version: String,
    /// Reference to an OS keyring entry; plaintext secrets are never stored (`.specify/specs/004-security-sandbox/spec.md` #5).
    #[serde(default)]
    pub credential_ref: String,
}

fn default_snmp_version() -> String {
    "3".into()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PduOutlets {
    #[serde(default = "default_outlet")]
    pub power: u16,
}

fn default_outlet() -> u16 {
    1
}

/// MCP transport (JSON tag: `transport`). Stdio uses no TCP port; HTTP requires a full URL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpConfig {
    Stdio {
        #[serde(default)]
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: String,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    StreamableHttp {
        #[serde(default)]
        url: String,
    },
}

impl McpConfig {
    #[must_use]
    pub fn default_http() -> Self {
        McpConfig::StreamableHttp { url: String::new() }
    }
}

/// Per-DUT flash configuration snapshot copied from a [`FlashToolPreset`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub executable: String,
    #[serde(default)]
    pub test_args: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flash_preset_parses_without_id_or_driver() {
        let raw = r#"{"name":"upgrade_tool","executable":"upgrade_tool"}"#;
        let preset: FlashToolPreset = serde_json::from_str(raw).unwrap();
        assert_eq!(preset.id, "");
        assert_eq!(preset.driver, FlashDriverKind::RockchipUpgradeTool);
        assert_eq!(preset.executable, "upgrade_tool");

        let builtin = FlashToolPreset::builtin_rockchip_upgrade_tool();
        let encoded = serde_json::to_value(&builtin).unwrap();
        assert_eq!(
            encoded["driver"],
            serde_json::json!("rockchip_upgrade_tool")
        );
        let decoded: FlashToolPreset = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, builtin);
    }

    #[test]
    fn flash_driver_kind_from_id_matches_canonical_and_alias() {
        assert_eq!(
            FlashDriverKind::from_id("rockchip_upgrade_tool"),
            Some(FlashDriverKind::RockchipUpgradeTool)
        );
        assert_eq!(
            FlashDriverKind::from_id("upgrade_tool"),
            Some(FlashDriverKind::RockchipUpgradeTool)
        );
        assert_eq!(FlashDriverKind::from_id("unknown_soc"), None);
        assert_eq!(
            FlashDriverKind::RockchipUpgradeTool.soc_vendor(),
            "Rockchip"
        );
        assert_eq!(
            FlashDriverKind::ALL,
            &[FlashDriverKind::RockchipUpgradeTool]
        );
    }

    #[test]
    fn dut_flash_config_roundtrips_preset_id_and_list() {
        let cfg = FlashConfig {
            preset_id: Some("preset-upgrade_tool".into()),
            executable: "upgrade_tool".into(),
            test_args: vec!["--help".into()],
        };
        let value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(value["presetId"], serde_json::json!("preset-upgrade_tool"));
        assert_eq!(value["testArgs"], serde_json::json!(["--help"]));
        let back: FlashConfig = serde_json::from_value(value).unwrap();
        assert_eq!(back, cfg);
        // Omit `presetId` when absent for backward compatibility with older readers.
        let bare = FlashConfig {
            preset_id: None,
            executable: "t".into(),
            test_args: Vec::new(),
        };
        let value = serde_json::to_value(&bare).unwrap();
        assert!(value.get("presetId").is_none());
    }

    #[test]
    fn dut_a2a_defaults_off_and_roundtrips_camel_case() {
        // Legacy `duts.json` without `a2a`: defaults to disabled and is omitted on serialize
        // (keeps example round-trip unchanged).
        let legacy: DutConfig = serde_json::from_value(serde_json::json!({
            "id": "dut-a",
            "name": "RK3576",
            "serial": {"host": "local", "port": "COM8", "baud": 115_200, "format": "8N1"}
        }))
        .unwrap();
        assert!(!legacy.a2a.enabled);
        assert_eq!(legacy.a2a.port, 8790);
        assert_eq!(legacy.a2a.agent_name, "");

        let back = serde_json::to_value(&legacy).unwrap();
        assert!(
            back.get("a2a").is_none(),
            "default a2a section must be omitted: {back}"
        );

        let mut enabled = legacy;
        enabled.a2a.enabled = true;
        enabled.a2a.port = 8791;
        enabled.a2a.agent_name = "RK3576 A2A".into();
        let value = serde_json::to_value(&enabled).unwrap();
        assert_eq!(value["a2a"]["enabled"], serde_json::json!(true));
        assert_eq!(value["a2a"]["agentName"], serde_json::json!("RK3576 A2A"));
        let parsed: DutConfig = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.a2a, enabled.a2a);
    }

    #[test]
    fn dut_a2a_bind_addr_optional_and_camel_case() {
        let base_json = serde_json::json!({
            "id": "dut-a",
            "name": "RK3576",
            "serial": {"host": "local", "port": "COM8", "baud": 115_200, "format": "8N1"}
        });

        // Default is `None`; `bindAddr` is omitted on serialize (whole-section omission unchanged).
        let mut dut: DutConfig = serde_json::from_value(base_json.clone()).unwrap();
        dut.a2a.enabled = true;
        let value = serde_json::to_value(&dut).unwrap();
        assert!(value["a2a"].get("bindAddr").is_none(), "{value}");

        // Explicit loopback address round-trips with camelCase key.
        let mut bound: DutConfig = serde_json::from_value(base_json).unwrap();
        bound.a2a.bind_addr = Some("127.0.0.1".into());
        let value = serde_json::to_value(&bound).unwrap();
        assert_eq!(value["a2a"]["bindAddr"], serde_json::json!("127.0.0.1"));
        let parsed: DutConfig = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.a2a, bound.a2a);
    }

    #[test]
    fn default_highlight_rules_cover_prompt_parts() {
        let rules = default_highlight_rules();
        assert!(
            rules.len() >= 5,
            "default rules must cover user@host, android host, path, agent command, and prompt suffix"
        );
        for rule in &rules {
            assert!(
                !rule.regex.trim().is_empty(),
                "default rule regex must not be empty"
            );
            assert!(rule.enabled, "default rule must be enabled");
            assert!(
                rule.color.starts_with('#') && rule.color.len() == 7,
                "color must be #rrggbb: {}",
                rule.color
            );
        }
        // Distinct colors per semantic group: user@host green, path blue, agent command amber, suffix light gray.
        let colors: std::collections::HashSet<&str> =
            rules.iter().map(|rule| rule.color.as_str()).collect();
        assert_eq!(
            colors.len(),
            4,
            "each semantic group should have its own color"
        );
        // Agent rule must precede the suffix rule so markers ending in `#` or `$` stay amber.
        let agent_idx = rules
            .iter()
            .position(|rule| rule.regex == PromptRule::AGENT_COMMAND_PATTERN)
            .expect("agent command rule present");
        let suffix_idx = rules
            .iter()
            .position(|rule| rule.regex == PromptRule::SUFFIX_PATTERN)
            .expect("suffix rule present");
        assert!(agent_idx < suffix_idx);
        // Empty/default contract stays unchanged (seeding happens only on load, not roundtrip).
        assert_eq!(
            SerialSettings::default().highlight_rules,
            Vec::<PromptRule>::new()
        );
    }

    /// UT for `PromptRule::AGENT_COMMAND_PATTERN` and `agent_command_pattern_for`.
    /// # Brief
    /// 1. Verify the static default constant matches the generated pattern for `# [agent]`.
    /// 2. Verify custom markers escape regex metacharacters and are recognized as built-in.
    /// 3. Verify legacy v1 templates are recognized and upgraded while preserving custom markers.
    /// 4. Verify invalid markers fall back to the default pattern.
    #[test]
    fn ut_agent_command_pattern_constant_matches_builder() {
        assert_eq!(
            PromptRule::AGENT_COMMAND_PATTERN,
            PromptRule::agent_command_pattern_for(AGENT_COMMAND_MARKER)
        );
        let custom = PromptRule::agent_command_pattern_for("# (bot)+$");
        assert!(custom.contains(r"# \(bot\)\+\$"));
        assert!(PromptRule::is_builtin_agent_command_pattern(&custom));
        assert!(PromptRule::is_builtin_agent_command_pattern(
            PromptRule::AGENT_COMMAND_PATTERN
        ));
        assert!(!PromptRule::is_builtin_agent_command_pattern("panic"));
        assert!(!PromptRule::is_legacy_builtin_agent_command_pattern(
            PromptRule::AGENT_COMMAND_PATTERN
        ));
        assert_eq!(
            PromptRule::agent_command_pattern_for("bad\nmarker"),
            PromptRule::AGENT_COMMAND_PATTERN
        );

        let v1_default = format!(
            "{}{}{}{}",
            PromptRule::V1_AGENT_COMMAND_PROMPT_PREFIX,
            PromptRule::V1_AGENT_COMMAND_HIGHLIGHT_OPEN,
            escape_regex_literal(AGENT_COMMAND_MARKER),
            PromptRule::V1_AGENT_COMMAND_HIGHLIGHT_CLOSE
        );
        assert!(PromptRule::is_legacy_builtin_agent_command_pattern(
            &v1_default
        ));
        assert!(PromptRule::is_builtin_agent_command_pattern(&v1_default));
        assert_eq!(
            PromptRule::upgrade_legacy_agent_command_pattern(&v1_default).as_deref(),
            Some(PromptRule::AGENT_COMMAND_PATTERN)
        );

        let v1_custom = format!(
            "{}{}{}{}",
            PromptRule::V1_AGENT_COMMAND_PROMPT_PREFIX,
            PromptRule::V1_AGENT_COMMAND_HIGHLIGHT_OPEN,
            escape_regex_literal("# [bot]"),
            PromptRule::V1_AGENT_COMMAND_HIGHLIGHT_CLOSE
        );
        assert!(PromptRule::is_legacy_builtin_agent_command_pattern(
            &v1_custom
        ));
        assert_eq!(
            PromptRule::upgrade_legacy_agent_command_pattern(&v1_custom),
            Some(PromptRule::agent_command_pattern_for("# [bot]"))
        );
    }

    /// UT for `SerialConfig::highlight_agent_commands` serde defaults and omission.
    /// # Brief
    /// 1. Deserialize legacy JSON lacking `highlightAgentCommands` and expect `true`.
    /// 2. Re-serialize and confirm `highlightAgentCommands` is omitted when `true`.
    /// 3. Set to `false` and confirm `highlightAgentCommands: false` roundtrips.
    #[test]
    fn ut_serial_config_highlight_agent_commands_defaults_true_and_roundtrips() {
        let mut cfg: SerialConfig = serde_json::from_value(serde_json::json!({
            "host": "local",
            "port": "COM8",
            "baud": 115_200,
            "format": "8N1"
        }))
        .unwrap();
        assert!(cfg.highlight_agent_commands);
        let encoded_default = serde_json::to_value(&cfg).unwrap();
        assert!(encoded_default.get("highlightAgentCommands").is_none());

        cfg.highlight_agent_commands = false;
        let encoded_off = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            encoded_off["highlightAgentCommands"],
            serde_json::json!(false)
        );
        let decoded_off: SerialConfig = serde_json::from_value(encoded_off).unwrap();
        assert!(!decoded_off.highlight_agent_commands);
    }

    #[test]
    fn serial_config_garble_guard_defaults_true_and_omits_when_true() {
        let mut cfg: SerialConfig = serde_json::from_value(serde_json::json!({
            "host": "local",
            "port": "COM8",
            "baud": 115_200,
            "format": "8N1"
        }))
        .unwrap();
        assert!(cfg.garble_guard);
        let encoded_default = serde_json::to_value(&cfg).unwrap();
        assert!(encoded_default.get("garbleGuard").is_none());

        cfg.garble_guard = false;
        let encoded_off = serde_json::to_value(&cfg).unwrap();
        assert_eq!(encoded_off["garbleGuard"], serde_json::json!(false));
        let decoded_off: SerialConfig = serde_json::from_value(encoded_off).unwrap();
        assert!(!decoded_off.garble_guard);

        assert!(!is_valid_serial_baud(0));
        assert!(is_valid_serial_baud(115_200));
        assert!(is_valid_serial_baud(1_500_000));
        assert!(is_valid_serial_baud(MAX_SERIAL_BAUD));
        assert!(!is_valid_serial_baud(MAX_SERIAL_BAUD + 1));
    }

    /// UT for `SerialSettings::agent_command_marker` validation, omission, and roundtrip.
    /// # Brief
    /// 1. Confirm default settings omit `agentCommandMarker` and `agentRuleDismissed`.
    /// 2. Confirm custom markers roundtrip in camelCase.
    /// 3. Confirm blank, control-char, and oversized markers fail validation and fall back.
    #[test]
    fn ut_serial_settings_agent_marker_validation_and_roundtrip() {
        let defaults = SerialSettings::default();
        assert_eq!(defaults.effective_agent_command_marker(), "# [agent]");
        assert!(!defaults.agent_rule_dismissed);
        let raw_default = serde_json::to_value(&defaults).unwrap();
        assert!(raw_default.get("agentCommandMarker").is_none());
        assert!(raw_default.get("agentRuleDismissed").is_none());

        let custom = SerialSettings {
            agent_command_marker: Some("# [bot]".into()),
            agent_rule_dismissed: true,
            ..SerialSettings::default()
        };
        let encoded = serde_json::to_value(&custom).unwrap();
        assert_eq!(encoded["agentCommandMarker"], serde_json::json!("# [bot]"));
        assert_eq!(encoded["agentRuleDismissed"], serde_json::json!(true));
        let decoded: SerialSettings = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded.effective_agent_command_marker(), "# [bot]");
        assert!(decoded.agent_rule_dismissed);

        let oversized = "x".repeat(MAX_AGENT_COMMAND_MARKER_CHARS + 1);
        for bad in [
            "", "   ", "a\nb", "a\rb", "a\tb", "a\x1bb", "a\x7fb", &oversized,
        ] {
            assert!(
                !is_valid_agent_command_marker(bad),
                "expected invalid: {bad:?}"
            );
            let fallback = SerialSettings {
                agent_command_marker: Some(bad.to_owned()),
                ..SerialSettings::default()
            };
            assert_eq!(fallback.effective_agent_command_marker(), "# [agent]");
        }
    }

    /// UT for `append_agent_command_marker`.
    /// # Brief
    /// 1. Check safe single-line POSIX and U-Boot commands with and without line endings.
    /// 2. Check quoted hashes, existing comments with apostrophes, and even trailing backslashes.
    /// 3. Check idempotency and all skipped unsafe inputs (empty, control chars, heredoc,
    ///    odd trailing backslash, unclosed quotes, invalid marker).
    #[test]
    fn ut_append_agent_command_marker_matrix() {
        let cases = [
            ("uname -a", "# [agent]", "uname -a # [agent]"),
            ("uname -a\r", "# [agent]", "uname -a # [agent]\r"),
            ("uname -a\n", "# [agent]", "uname -a # [agent]\n"),
            ("uname -a\r\n", "# [agent]", "uname -a # [agent]\r\n"),
            ("uname -a   \r", "# [agent]", "uname -a # [agent]\r"),
            (
                "printenv bootargs\r",
                "# [agent]",
                "printenv bootargs # [agent]\r",
            ),
            (
                "echo \"a # b\"\r",
                "# [agent]",
                "echo \"a # b\" # [agent]\r",
            ),
            (
                "ls # don't fail\n",
                "# [agent]",
                "ls # don't fail # [agent]\n",
            ),
            ("echo ok\\\\\n", "# [agent]", "echo ok\\\\ # [agent]\n"),
            ("ls # [agent]\r", "# [agent]", "ls # [agent]\r"),
            ("ls", "# [bot]", "ls # [bot]"),
            ("", "# [agent]", ""),
            ("   \r", "# [agent]", "   \r"),
            ("\r\n", "# [agent]", "\r\n"),
            ("\x03", "# [agent]", "\x03"),
            (
                "cat <<'EOF'\nhi\nEOF\n",
                "# [agent]",
                "cat <<'EOF'\nhi\nEOF\n",
            ),
            ("echo hi \\\n", "# [agent]", "echo hi \\\n"),
            ("echo 'unclosed", "# [agent]", "echo 'unclosed"),
            ("echo \"unclosed", "# [agent]", "echo \"unclosed"),
            ("echo trail\\", "# [agent]", "echo trail\\"),
            ("uname -a", "bad\nmarker", "uname -a"),
        ];
        for (input, marker, want) in cases {
            let got = append_agent_command_marker(input, marker);
            assert_eq!(got.as_ref(), want, "input={input:?}, marker={marker:?}");
        }
    }

    #[test]
    fn ut_append_agent_command_marker_multiline_matrix() {
        let cases = [
            // Backslash continuation: only closing line receives marker.
            (
                "echo foo \\\n  bar \\\n  baz\r",
                "# [agent]",
                "echo foo \\\n  bar \\\n  baz # [agent]\r",
            ),
            // Multi-line double quote: only closing line receives marker.
            (
                "echo \"hello\nworld\"\r",
                "# [agent]",
                "echo \"hello\nworld\" # [agent]\r",
            ),
            // Multi-line single quote: only closing line receives marker.
            ("echo 'a\nb'\n", "# [agent]", "echo 'a\nb' # [agent]\n"),
            // Multi-line loop block: each complete statement line receives marker.
            (
                "for i in 1 2; do\n  echo $i\ndone\r",
                "# [agent]",
                "for i in 1 2; do # [agent]\n  echo $i # [agent]\ndone # [agent]\r",
            ),
            // Multiple statements preserve original mixed line endings.
            (
                "uname -a\r\nid\n",
                "# [agent]",
                "uname -a # [agent]\r\nid # [agent]\n",
            ),
            // Idempotency when already tagged.
            (
                "uname -a # [agent]\nid # [agent]\r",
                "# [agent]",
                "uname -a # [agent]\nid # [agent]\r",
            ),
            // Here-string (`<<<`) is safe to tag.
            (
                "cat <<< hi\necho done\n",
                "# [agent]",
                "cat <<< hi # [agent]\necho done # [agent]\n",
            ),
            // Heredocs remain untouched.
            (
                "cat <<'EOF'\nhi\nEOF\n",
                "# [agent]",
                "cat <<'EOF'\nhi\nEOF\n",
            ),
            (
                "cat <<-END\n\tx\nEND\n",
                "# [agent]",
                "cat <<-END\n\tx\nEND\n",
            ),
            // Unclosed quotes, dangling continuation, and control characters stay untouched.
            ("echo \"open\nline2", "# [agent]", "echo \"open\nline2"),
            (
                "echo a \\\necho b \\\n",
                "# [agent]",
                "echo a \\\necho b \\\n",
            ),
            ("echo a\n\x03echo b\n", "# [agent]", "echo a\n\x03echo b\n"),
        ];
        for (input, marker, want) in cases {
            let got = append_agent_command_marker(input, marker);
            assert_eq!(got.as_ref(), want, "input={input:?}, marker={marker:?}");
        }
    }

    #[test]
    fn ut_extract_builtin_agent_marker_roundtrip() {
        assert_eq!(
            PromptRule::extract_builtin_agent_marker(PromptRule::AGENT_COMMAND_PATTERN).as_deref(),
            Some("# [agent]")
        );
        let custom = PromptRule::agent_command_pattern_for("# [bot]#");
        assert_eq!(
            PromptRule::extract_builtin_agent_marker(&custom).as_deref(),
            Some("# [bot]#")
        );
        let meta = PromptRule::agent_command_pattern_for("# (a+b)");
        assert_eq!(
            PromptRule::extract_builtin_agent_marker(&meta).as_deref(),
            Some("# (a+b)")
        );
        assert_eq!(
            PromptRule::extract_builtin_agent_marker(PromptRule::USER_HOST_PATTERN),
            None
        );
    }

    #[test]
    fn serial_settings_defaults_omission_and_camel_case_roundtrip() {
        let legacy: SerialSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy, SerialSettings::default());
        assert!(legacy.copy_on_select);
        assert!(legacy.play_animation_on_copy);
        assert!(!legacy.paste_on_right_click);
        assert!(legacy.paste_on_middle_click);
        assert!(legacy.trim_trailing_whitespace_on_paste);
        assert_eq!(legacy.selection_foreground, None);
        assert_eq!(legacy.selection_background, None);
        assert_eq!(legacy.cursor_style, TerminalCursorStyle::Block);
        assert!(!legacy.cursor_force_style);
        assert!(legacy.cursor_blink);
        assert_eq!(legacy.cursor_blink_speed, CursorBlinkSpeed::System);
        assert_eq!(legacy.cursor_blink_interval_ms, 500);
        assert!((legacy.cursor_thickness - 1.0).abs() < f32::EPSILON);
        assert!(!legacy.cursor_rounded_corners);
        assert_eq!(legacy.cursor_shader, CursorShader::Off);
        assert!(legacy.hide_mouse_while_typing);
        assert!(legacy.smooth_scrolling);
        assert!((legacy.scroll_speed_multiplier - 1.0).abs() < f32::EPSILON);
        assert!(legacy.scroll_with_wheel_click);
        assert!(legacy.ctrl_scroll_changes_font_size);

        // Default struct serializes to an empty JSON object so SettingsFile omits `serial`.
        let encoded_default = serde_json::to_value(SerialSettings::default()).unwrap();
        assert_eq!(encoded_default, serde_json::json!({}));
        assert!(serial_is_default(&SerialSettings::default()));

        let custom = SerialSettings {
            copy_on_select: false,
            play_animation_on_copy: false,
            paste_on_right_click: true,
            paste_on_middle_click: false,
            trim_trailing_whitespace_on_paste: false,
            selection_foreground: Some("#112233".into()),
            selection_background: Some("#44556680".into()),
            cursor_style: TerminalCursorStyle::Bar,
            cursor_force_style: true,
            cursor_blink: false,
            cursor_blink_speed: CursorBlinkSpeed::Custom,
            cursor_blink_interval_ms: 750,
            cursor_thickness: 1.75,
            cursor_rounded_corners: true,
            cursor_shader: CursorShader::SmoothFade,
            hide_mouse_while_typing: false,
            smooth_scrolling: false,
            scroll_speed_multiplier: 2.5,
            scroll_with_wheel_click: false,
            ctrl_scroll_changes_font_size: false,
            ..SerialSettings::default()
        };
        let encoded = serde_json::to_value(&custom).unwrap();
        assert_eq!(encoded["copyOnSelect"], serde_json::json!(false));
        assert_eq!(encoded["playAnimationOnCopy"], serde_json::json!(false));
        assert_eq!(encoded["pasteOnRightClick"], serde_json::json!(true));
        assert_eq!(encoded["pasteOnMiddleClick"], serde_json::json!(false));
        assert_eq!(
            encoded["trimTrailingWhitespaceOnPaste"],
            serde_json::json!(false)
        );
        assert_eq!(encoded["selectionForeground"], serde_json::json!("#112233"));
        assert_eq!(
            encoded["selectionBackground"],
            serde_json::json!("#44556680")
        );
        assert_eq!(encoded["cursorStyle"], serde_json::json!("bar"));
        assert_eq!(encoded["cursorForceStyle"], serde_json::json!(true));
        assert_eq!(encoded["cursorBlink"], serde_json::json!(false));
        assert_eq!(encoded["cursorBlinkSpeed"], serde_json::json!("custom"));
        assert_eq!(encoded["cursorBlinkIntervalMs"], serde_json::json!(750));
        assert_eq!(encoded["cursorThickness"], serde_json::json!(1.75));
        assert_eq!(encoded["cursorRoundedCorners"], serde_json::json!(true));
        assert_eq!(encoded["cursorShader"], serde_json::json!("smoothFade"));
        assert_eq!(encoded["hideMouseWhileTyping"], serde_json::json!(false));
        assert_eq!(encoded["smoothScrolling"], serde_json::json!(false));
        assert_eq!(encoded["scrollSpeedMultiplier"], serde_json::json!(2.5));
        assert_eq!(encoded["scrollWithWheelClick"], serde_json::json!(false));
        assert_eq!(
            encoded["ctrlScrollChangesFontSize"],
            serde_json::json!(false)
        );

        let decoded: SerialSettings = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, custom);
        assert_eq!(CursorBlinkSpeed::Slow.preset_interval_ms(), Some(800));
        assert_eq!(CursorBlinkSpeed::Normal.preset_interval_ms(), Some(500));
        assert_eq!(CursorBlinkSpeed::Fast.preset_interval_ms(), Some(250));
        assert_eq!(CursorBlinkSpeed::System.preset_interval_ms(), None);
        assert_eq!(CursorBlinkSpeed::Custom.preset_interval_ms(), None);
    }

    #[test]
    fn serial_settings_effective_bounds_reject_non_finite_and_clamp() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let s = SerialSettings {
                cursor_thickness: bad,
                scroll_speed_multiplier: bad,
                ..SerialSettings::default()
            };
            assert!(
                (s.effective_cursor_thickness() - DEFAULT_CURSOR_THICKNESS).abs() < f32::EPSILON
            );
            assert!(
                (s.effective_scroll_speed_multiplier() - DEFAULT_SCROLL_SPEED_MULTIPLIER).abs()
                    < f32::EPSILON
            );
        }
        let extreme = SerialSettings {
            cursor_blink_interval_ms: 99_999,
            cursor_thickness: 99.0,
            scroll_speed_multiplier: 0.01,
            ..SerialSettings::default()
        };
        assert_eq!(
            extreme.effective_cursor_blink_interval_ms(),
            MAX_CURSOR_BLINK_INTERVAL_MS
        );
        assert!((extreme.effective_cursor_thickness() - MAX_CURSOR_THICKNESS).abs() < f32::EPSILON);
        assert!(
            (extreme.effective_scroll_speed_multiplier() - MIN_SCROLL_SPEED_MULTIPLIER).abs()
                < f32::EPSILON
        );
    }

    #[test]
    fn alert_settings_roundtrips_camel_case_and_defaults() {
        // Legacy `settings.json` without `alerts` defaults to enabled with no suppressions.
        let legacy: AlertSettings = serde_json::from_str("{}").unwrap();
        assert!(legacy.enabled);
        assert_eq!(legacy.suppressed_sources, Vec::<String>::new());
        // Round-trip must emit camelCase keys (`snake_case` would silently fall back to default).
        let value = serde_json::json!({
            "enabled": false,
            "suppressedSources": ["serial", "agent"]
        });
        let cfg: AlertSettings = serde_json::from_value(value).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.suppressed_sources, vec!["serial", "agent"]);
        let back = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            back["suppressedSources"],
            serde_json::json!(["serial", "agent"])
        );
    }

    #[test]
    fn global_alerts_ignore_the_legacy_enabled_key() {
        // The global on/off switch is gone: an old `enabled: false` must not
        // silence anything, the suppression list still loads, and re-saving
        // drops the retired key.
        let legacy: GlobalAlertSettings =
            serde_json::from_str(r#"{"enabled":false,"suppressedSources":["relay"]}"#).unwrap();
        assert_eq!(legacy.suppressed_sources, vec!["relay"]);
        let back = serde_json::to_value(&legacy).unwrap();
        assert_eq!(back, serde_json::json!({"suppressedSources": ["relay"]}));
        assert!(
            back.get("enabled").is_none(),
            "retired global enabled key must not be written back: {back}"
        );
        // An empty section is omitted from settings.json entirely (the field is
        // skipped when it equals the default), so old files stay unchanged.
        let empty = GlobalAlertSettings::default();
        assert!(global_alerts_is_default(&empty));
        let raw = serde_json::to_value(crate::store::default_settings()).unwrap();
        assert!(
            raw.get("alerts").is_none(),
            "default alerts section must not be serialized: {raw}"
        );
        let muted = GlobalAlertSettings {
            suppressed_sources: Vec::new(),
            mute_taskbar_alerts: true,
        };
        assert!(!global_alerts_is_default(&muted));
        let serialized = serde_json::to_value(&muted).unwrap();
        assert_eq!(serialized, serde_json::json!({"muteTaskbarAlerts": true}));
        let parsed: GlobalAlertSettings = serde_json::from_value(serialized).unwrap();
        assert!(parsed.mute_taskbar_alerts);
    }

    #[test]
    fn provider_model_extended_config_roundtrips_and_skips_defaults() {
        let minimal = ProviderModel::new("deepseek-flash", true);
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert_eq!(
            minimal_json,
            serde_json::json!({ "id": "deepseek-flash", "enabled": true })
        );
        let legacy: ProviderModel =
            serde_json::from_str(r#"{"id":"legacy-m","enabled":true}"#).unwrap();
        assert!(legacy.input_modalities.text);
        assert!(!legacy.input_modalities.supports_vision());

        let rich = ProviderModel {
            id: "GLM-5.3-Flash".into(),
            enabled: true,
            context_window: Some(1_000_000),
            max_output_tokens: Some(128_000),
            input_modalities: ModelInputModalities {
                text: true,
                image: true,
                video: true,
                pdf: true,
            },
            capabilities: ModelCapabilities {
                structured_output: false,
                web_search: true,
                mid_conversation_system: true,
            },
            reasoning_levels: vec!["low".into(), "high".into(), "max".into()],
            reasoning_params: Some(serde_json::json!({"thinking": {"type": "enabled"}})),
        };
        let json = serde_json::to_value(&rich).unwrap();
        assert_eq!(json["contextWindow"], 1_000_000);
        assert_eq!(json["maxOutputTokens"], 128_000);
        assert_eq!(
            json["reasoningLevels"],
            serde_json::json!(["low", "high", "max"])
        );
        let back: ProviderModel = serde_json::from_value(json).unwrap();
        assert_eq!(back, rich);
    }

    #[test]
    fn terminal_scroll_settings_roundtrip_camel_case_and_skip_false_scroll_on_output() {
        let legacy: TerminalSettings = serde_json::from_str("{}").unwrap();
        assert!(!legacy.scroll_on_output);
        assert!(!legacy.jump_to_latest);

        let default_json = serde_json::to_value(&legacy).unwrap();
        assert!(default_json.get("scrollOnOutput").is_none());

        let enabled = TerminalSettings {
            scroll_on_output: true,
            jump_to_latest: true,
            ..TerminalSettings::default()
        };
        let encoded = serde_json::to_value(&enabled).unwrap();
        assert_eq!(encoded["scrollOnOutput"], true);
        assert_eq!(encoded["jumpToLatest"], true);

        let decoded: TerminalSettings = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, enabled);
    }

    #[test]
    fn relay_driver_kind_accepts_legacy_aliases_and_rejects_unknown() {
        for id in ["", " ", "CH340", "ch340", "usb-serial-relay"] {
            assert_eq!(
                RelayDriverKind::from_id(id),
                Some(RelayDriverKind::Ch340),
                "{id:?}"
            );
        }
        for id in ["cp210x", "ftdi", "snmp-pdu", "other"] {
            assert_eq!(RelayDriverKind::from_id(id), None, "{id:?}");
        }
        assert_eq!(RelayDriverKind::Ch340.id(), "CH340");
        assert_eq!(RelayDriverKind::ALL.len(), 1);
        assert_eq!(RelayDriverKind::ALL.first(), Some(&RelayDriverKind::Ch340));
    }

    #[test]
    fn migrate_usb_relays_creates_a_shared_board_and_preserves_channels() {
        let mut file: DutsFile = serde_json::from_value(serde_json::json!({
            "version": 1,
            "duts": [{
                "id": "dut-a",
                "name": "Legacy board",
                "serial": {"host": "local", "port": "COM8"},
                "relay": {
                    "mode": "usb_serial",
                    "host": "local",
                    "node": "COM25",
                    "driver": "ch340",
                    "channels": {"power": 4, "reset": 1}
                }
            }, {
                "id": "dut-b",
                "name": "Same board",
                "serial": {"host": "local", "port": "COM9"},
                "relay": {
                    "mode": "usb_serial",
                    "host": "local",
                    "node": "COM25",
                    "driver": "ch340",
                    "channels": {"download": 2}
                }
            }]
        }))
        .unwrap();

        file.migrate_usb_relays();

        let [board] = file.relay_boards.as_slice() else {
            panic!("one shared board expected: {:?}", file.relay_boards);
        };
        assert_eq!(board.node, "COM25");
        assert_eq!(board.driver, "ch340");
        assert_eq!(board.channel_count, 8);
        for (dut, reset, power, download) in [
            (&file.duts[0], Some(1), Some(4), None),
            (&file.duts[1], None, None, Some(2)),
        ] {
            let RelayConfig::UsbBoard { board_id, channels } = &dut.relay else {
                panic!("DUT {} was not migrated", dut.id);
            };
            assert_eq!(board_id, &board.id);
            assert_eq!(channels.reset, reset);
            assert_eq!(channels.power, power);
            assert_eq!(channels.download, download);
        }

        // Re-running the migration keeps one board and the existing bindings.
        file.migrate_usb_relays();
        assert_eq!(file.relay_boards.len(), 1);
    }

    #[test]
    fn duts_file_mcp_loopback_only_set_roundtrips() {
        let mut file = DutsFile {
            version: 1,
            hosts: Vec::new(),
            relay_boards: Vec::new(),
            alerts_by_dut: std::collections::BTreeMap::new(),
            disabled_mcp_duts: std::collections::BTreeSet::new(),
            mcp_loopback_only_duts: std::collections::BTreeSet::new(),
            domains: Vec::new(),
            disabled_mcp_domains: std::collections::BTreeSet::new(),
            mcp_loopback_only_domains: std::collections::BTreeSet::new(),
            duts: Vec::new(),
        };
        let raw = serde_json::to_value(&file).unwrap();
        assert!(raw.get("mcpLoopbackOnlyDuts").is_none(), "{raw}");

        file.mcp_loopback_only_duts.insert("dut-a".into());
        let raw = serde_json::to_value(&file).unwrap();
        assert_eq!(
            raw.get("mcpLoopbackOnlyDuts"),
            Some(&serde_json::json!(["dut-a"]))
        );
        let decoded: DutsFile = serde_json::from_value(raw).unwrap();
        assert_eq!(decoded, file);
    }

    #[test]
    fn relay_channels_descriptions_custom_keys_and_capture_defaults() {
        let mut channels = RelayChannels {
            power: Some(1),
            power_key: Some(3),
            custom_keys: vec![CustomRelayKey {
                id: "vol-up".into(),
                name: "Vol+".into(),
                description: "Hold Volume Up during boot".into(),
                channel: Some(6),
            }],
            ..RelayChannels::default()
        };
        assert!(
            channels
                .builtin_description("powerKey")
                .contains("Power key")
        );
        channels
            .descriptions
            .insert("powerKey".into(), "PMIC PWRKEY pin".into());
        assert_eq!(channels.builtin_description("powerKey"), "PMIC PWRKEY pin");
        assert_eq!(channels.assigned().collect::<Vec<_>>(), vec![1, 3, 6]);
        assert_eq!(
            channels.find_custom_key("vol+").and_then(|k| k.channel),
            Some(6)
        );

        let mut cap = CaptureInput::default();
        assert_eq!(
            cap.effective_description(DEFAULT_HDMI_CAPTURE_DESC),
            DEFAULT_HDMI_CAPTURE_DESC
        );
        cap.description = "Main 4K HDMI capture card".into();
        assert_eq!(
            cap.effective_description(DEFAULT_HDMI_CAPTURE_DESC),
            "Main 4K HDMI capture card"
        );
    }

    #[test]
    fn append_agent_command_marker_skips_single_line_heredoc_and_tags_herestring() {
        assert_eq!(
            append_agent_command_marker("cat <<'EOF'\r", "# [agent]").as_ref(),
            "cat <<'EOF'\r"
        );
        assert_eq!(
            append_agent_command_marker("cat <<<'ok'\r", "# [agent]").as_ref(),
            "cat <<<'ok' # [agent]\r"
        );
    }
}
