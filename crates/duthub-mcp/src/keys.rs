//! Logical terminal key encoding and ANSI screen-text cleanup for MCP serial tools.
//!
//! Logical keys are validated as a complete sequence before any byte is written
//! to the serial port so an unknown key name never transmits partial control codes.

/// Maximum number of logical keys accepted in a single `serial_exec` call.
pub const MAX_KEYS_PER_CALL: usize = 64;

/// Encode a validated sequence of logical key names into raw terminal bytes.
///
/// Validation runs across the full slice before returning; any unsupported key
/// fails the whole batch with a descriptive error.
pub fn encode_logical_keys(keys: &[String]) -> Result<Vec<u8>, String> {
    if keys.len() > MAX_KEYS_PER_CALL {
        return Err(format!(
            "keys exceeds maximum of {MAX_KEYS_PER_CALL} entries per call"
        ));
    }
    let mut out = Vec::with_capacity(keys.len() * 3);
    for raw in keys {
        let trimmed = raw.trim();
        let normalized = trimmed.to_ascii_lowercase();
        if normalized.is_empty() {
            return Err("logical key name cannot be empty".into());
        }
        match normalized.as_str() {
            "enter" | "return" | "cr" => out.push(b'\r'),
            "tab" => out.push(b'\t'),
            "space" => out.push(b' '),
            "esc" | "escape" => out.push(0x1b),
            "backspace" | "bs" => out.push(0x7f),
            "up" => out.extend_from_slice(b"\x1b[A"),
            "down" => out.extend_from_slice(b"\x1b[B"),
            "right" => out.extend_from_slice(b"\x1b[C"),
            "left" => out.extend_from_slice(b"\x1b[D"),
            "home" => out.extend_from_slice(b"\x1b[H"),
            "end" => out.extend_from_slice(b"\x1b[F"),
            other => {
                if let Some(ctrl_ch) = other.strip_prefix("ctrl+") {
                    let bytes = ctrl_ch.as_bytes();
                    if bytes.len() == 1 && bytes[0].is_ascii_lowercase() {
                        out.push((bytes[0] - b'a') + 1);
                        continue;
                    }
                }
                // A single printable ASCII character is a key of its own: boot
                // loaders differ in what they watch for (`s`, `2`, a space),
                // not only in control characters. It goes out exactly as
                // written, because a serial line carries `S` and `s` as
                // different bytes and some SoCs tell them apart.
                let typed = trimmed.as_bytes();
                if typed.len() == 1 && typed[0].is_ascii_graphic() {
                    out.push(typed[0]);
                    continue;
                }
                return Err(format!(
                    "unsupported logical key '{raw}'; allowed keys: enter, tab, space, esc, backspace, up, down, left, right, home, end, ctrl+a..ctrl+z, or any single printable ASCII character"
                ));
            }
        }
    }
    Ok(out)
}

/// Maximum buffered bytes inside an OSC sequence before aborting it.
const MAX_OSC_BYTES: usize = 8 * 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StripState {
    #[default]
    Plain,
    Esc,
    Csi,
    Osc {
        len: usize,
        prev_esc: bool,
        prev_c2: bool,
        overflow: bool,
    },
}

/// Stateful cross-chunk ANSI/CSI/OSC stripper (handles split OSC 3008 sequences,
/// `BEL`, 7-bit `ST` `ESC \`, 8-bit UTF-8 C1 `ST` `U+009C`, and `CAN`/`SUB` aborts).
#[derive(Debug, Clone)]
pub struct AnsiStreamStripper {
    state: StripState,
    strip_csi: bool,
}

impl Default for AnsiStreamStripper {
    fn default() -> Self {
        Self::new()
    }
}

impl AnsiStreamStripper {
    /// Construct a new stream stripper in the `Plain` state that strips both CSI and OSC.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: StripState::Plain,
            strip_csi: true,
        }
    }

    /// Construct a cross-chunk stream stripper that removes only OSC sequences while
    /// preserving CSI SGR codes (for OSC-safe raw wait/expect matching).
    #[must_use]
    pub fn new_osc_only() -> Self {
        Self {
            state: StripState::Plain,
            strip_csi: false,
        }
    }

    /// Strip configured ANSI escape sequences from `input`, carrying unfinished state
    /// across chunk boundaries without ever splitting UTF-8 code points.
    #[must_use]
    pub fn push(&mut self, input: &str) -> String {
        if matches!(self.state, StripState::Plain) && !input.as_bytes().contains(&0x1b) {
            return input.to_owned();
        }
        let mut cleaned = String::with_capacity(input.len());
        self.process(input, Some(&mut cleaned));
        cleaned
    }

    /// Advance the cross-chunk stripper state across `input` without allocating output.
    ///
    /// Used to prime the stripper from preceding chunks or page prefixes before stripping
    /// a visible tail/page window.
    pub fn feed_discard(&mut self, input: &str) {
        if matches!(self.state, StripState::Plain) && !input.as_bytes().contains(&0x1b) {
            return;
        }
        self.process(input, None);
    }

    fn process(&mut self, input: &str, mut out: Option<&mut String>) {
        let strip_csi = self.strip_csi;
        let bytes = input.as_bytes();
        let mut plain_start: Option<usize> = None;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match self.state {
                StripState::Plain => {
                    if b == 0x1b {
                        if let (Some(start), Some(buf)) = (plain_start.take(), out.as_deref_mut()) {
                            buf.push_str(&input[start..i]);
                        }
                        self.state = StripState::Esc;
                    } else if plain_start.is_none() && out.is_some() {
                        plain_start = Some(i);
                    }
                    i += 1;
                }
                StripState::Esc => {
                    match b {
                        b'[' if strip_csi => {
                            self.state = StripState::Csi;
                            i += 1;
                        }
                        b']' => {
                            self.state = StripState::Osc {
                                len: 0,
                                prev_esc: false,
                                prev_c2: false,
                                overflow: false,
                            };
                            i += 1;
                        }
                        0x1b => {
                            if !strip_csi && let Some(buf) = out.as_deref_mut() {
                                buf.push('\x1b');
                            }
                            self.state = StripState::Esc;
                            i += 1;
                        }
                        b if (0x20..=0x7e).contains(&b) => {
                            if !strip_csi && let Some(buf) = out.as_deref_mut() {
                                buf.push('\x1b');
                                buf.push(char::from(b));
                            }
                            self.state = StripState::Plain;
                            i += 1;
                        }
                        _ => {
                            // Lone ESC before a control byte or multi-byte UTF-8 lead byte:
                            // drop only ESC and keep the current byte as plain text.
                            self.state = StripState::Plain;
                        }
                    }
                }
                StripState::Csi => {
                    if (0x40..=0x7e).contains(&b) {
                        self.state = StripState::Plain;
                        i += 1;
                    } else if (0x20..=0x3f).contains(&b) {
                        i += 1;
                    } else {
                        // Abort before non-ASCII or control bytes so UTF-8 text is never split.
                        self.state = StripState::Plain;
                    }
                }
                StripState::Osc {
                    len,
                    prev_esc,
                    prev_c2,
                    overflow,
                } => {
                    if b == 0x07
                        || (prev_esc && b == b'\\')
                        || (prev_c2 && b == 0x9c)
                        || matches!(b, 0x18 | 0x1a)
                    {
                        i += 1;
                        while i < bytes.len() && !input.is_char_boundary(i) {
                            i += 1;
                        }
                        self.state = StripState::Plain;
                    } else if matches!(b, b'\r' | b'\n') {
                        // Preserve newline so line structure remains intact.
                        self.state = StripState::Plain;
                    } else {
                        let next_overflow = overflow || len >= MAX_OSC_BYTES;
                        let next_len = if next_overflow { len } else { len + 1 };
                        self.state = StripState::Osc {
                            len: next_len,
                            prev_esc: b == 0x1b,
                            prev_c2: b == 0xc2,
                            overflow: next_overflow,
                        };
                        i += 1;
                    }
                }
            }
        }
        if let (Some(start), Some(buf)) = (plain_start, out) {
            buf.push_str(&input[start..]);
        }
    }
}

/// Strip ANSI escape sequences (colors, highlights, cursor motion, OSC titles/contexts)
/// while preserving raw chunk whitespace, newlines, and arbitrary UTF-8 boundaries.
#[must_use]
pub fn strip_ansi_codes(input: &str) -> String {
    if !input.as_bytes().contains(&0x1b) {
        return input.to_owned();
    }
    AnsiStreamStripper::new().push(input)
}

/// Strip only OSC sequences (including oversized/split OSC 3008 payloads) while preserving
/// CSI SGR codes, whitespace, and UTF-8 boundaries.
///
/// Used before evaluating raw wait/expect patterns so hidden `cmdline=` metadata inside
/// OSC 3008 cannot be probed via a match oracle while CSI color pattern matching keeps working.
#[must_use]
pub fn strip_osc_sequences(input: &str) -> String {
    if !input.as_bytes().contains(&0x1b) {
        return input.to_owned();
    }
    AnsiStreamStripper::new_osc_only().push(input)
}

/// Collapse in-line carriage return overwrites (such as progress bars) after ANSI stripping.
#[must_use]
pub fn collapse_cr_overwrites(cleaned: &str) -> String {
    let mut lines: Vec<&str> = cleaned
        .split('\n')
        .map(|line| {
            let without_trailing_cr = line.strip_suffix('\r').unwrap_or(line);
            without_trailing_cr
                .rsplit('\r')
                .next()
                .unwrap_or(without_trailing_cr)
                .trim_end()
        })
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Strip ANSI escape sequences and collapse carriage-return progress overwrites.
///
/// Used as a clean fallback when a session has no live VT100 `SerialScreen`
/// snapshot (such as demo sessions or persisted snapshots) and when matching
/// wait patterns against colored serial streams.
#[must_use]
pub fn strip_ansi_escapes(input: &str) -> String {
    let cleaned = strip_ansi_codes(input);
    collapse_cr_overwrites(&cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_all_supported_logical_keys() {
        let keys: Vec<String> = [
            "ctrl+c",
            "CTRL+D",
            "ctrl+z",
            "ctrl+l",
            "esc",
            "enter",
            "tab",
            "space",
            "backspace",
            "up",
            "down",
            "left",
            "right",
            "home",
            "end",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let encoded = encode_logical_keys(&keys).expect("all keys valid");
        let expected: Vec<u8> = [
            &[0x03u8][..],
            &[0x04],
            &[0x1a],
            &[0x0c],
            &[0x1b],
            b"\r",
            b"\t",
            b" ",
            &[0x7f],
            b"\x1b[A",
            b"\x1b[B",
            b"\x1b[D",
            b"\x1b[C",
            b"\x1b[H",
            b"\x1b[F",
        ]
        .concat();
        assert_eq!(encoded, expected);
    }

    /// Boot loaders watch for different keys: Rockchip and U-Boot take Ctrl+C,
    /// others take Ctrl+B, a bare letter or a digit. Every `SoC`'s key must be
    /// expressible without loosening the whitelist for anything else.
    #[test]
    fn encodes_single_printable_characters_as_keys() {
        // A lone space is trimmed away, so it keeps its dedicated name.
        let keys: Vec<String> = ["s", "2", "S", "space"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let encoded = encode_logical_keys(&keys).expect("single characters are keys");
        assert_eq!(encoded, b"s2S ");
        assert_eq!(
            encode_logical_keys(&["ctrl+b".into()]).unwrap(),
            vec![0x02],
            "Ctrl+B is the UART download key on several SoCs"
        );
    }

    #[test]
    fn still_rejects_keys_that_are_not_single_characters_or_known_names() {
        for bad in ["ab", "ctrl+ab", "ctrl+1", "f5", "é", "\u{7f}x", "ctrl+"] {
            assert!(
                encode_logical_keys(&[bad.to_owned()]).is_err(),
                "{bad:?} must stay rejected"
            );
        }
    }

    #[test]
    fn rejects_invalid_key_before_emitting_any_bytes() {
        let keys = vec!["ctrl+c".into(), "alt+f4".into(), "enter".into()];
        let err = encode_logical_keys(&keys).expect_err("unknown key must fail entire batch");
        assert!(err.contains("alt+f4"));
    }

    #[test]
    fn strips_ansi_and_progress_overwrites() {
        let raw = "\x1b[32mBooting...\x1b[0m\r\n10%\r50%\r100% done   \r\n\n";
        assert_eq!(strip_ansi_escapes(raw), "Booting...\n100% done");
    }

    #[test]
    fn strip_ansi_codes_removes_highlights_and_preserves_chunk_spacing() {
        let colored = "\x1b[1;32mconsole:/\x1b[0m $ \x1b]0;title\x07\x1b[Kls\r\n";
        assert_eq!(strip_ansi_codes(colored), "console:/ $ ls\r\n");
        assert_eq!(strip_ansi_codes("plain text "), "plain text ");
    }

    #[test]
    fn strip_ansi_codes_never_panics_on_utf8_boundaries() {
        assert_eq!(strip_ansi_codes("\x1b…"), "…");
        assert_eq!(strip_ansi_codes("\x1b[32m启动中…\x1b[0m"), "启动中…");
        assert_eq!(strip_ansi_codes("\x1b[31…text"), "…text");
        assert_eq!(strip_ansi_codes("\x1b]0;title…\nnext"), "\nnext");
        assert_eq!(strip_ansi_codes("end\x1b"), "end");
    }

    #[test]
    fn ut_ansi_stream_stripper_handles_split_and_long_osc3008() {
        let mut long_osc = String::from("\x1b]3008;start=abc;type=command;cmdline=");
        long_osc.push_str(&"x".repeat(2048));
        long_osc.push_str("\x1b\\hello");
        assert_eq!(strip_ansi_codes(&long_osc), "hello");

        let mut s = AnsiStreamStripper::new();
        assert_eq!(s.push("before\x1b]3008;start=1;"), "before");
        assert_eq!(s.push("machineid=abcd;cwd=/var/log\x1b"), "");
        assert_eq!(s.push("\\after"), "after");

        // C1 ST terminator (U+009C) split across chunks.
        assert_eq!(s.push("\x1b]3008;end=1;exit=success\u{9c}"), "");
        assert_eq!(s.push("ok\x1b[1;3"), "ok");
        assert_eq!(s.push("2m!"), "!");
    }

    #[test]
    fn ut_ansi_stream_stripper_suppresses_payload_past_max_osc_bytes_and_handles_can_sub() {
        // Oversized OSC 3008 must keep discarding through terminator so cmdline= never leaks.
        let mut runaway = String::from("\x1b]3008;");
        while runaway.len() < MAX_OSC_BYTES + 32 {
            runaway.push('中');
        }
        runaway.push_str(";cmdline=secret_token\nplain-after");
        let cleaned = strip_ansi_codes(&runaway);
        assert_eq!(cleaned, "\nplain-after");

        let mut s = AnsiStreamStripper::new();
        let mut chunk1 = String::from("\x1b]3008;");
        chunk1.push_str(&"a".repeat(MAX_OSC_BYTES - 6));
        assert_eq!(s.push(&chunk1), "");
        // Overflow tail remains discarded until BEL/ST/newline/CAN/SUB terminates it.
        assert_eq!(s.push("中;cmdline=secret_tail"), "");
        assert_eq!(s.push("\x07ok"), "ok");

        // CAN (0x18) and SUB (0x1a) abort OSC sequences cleanly without leaking payload.
        assert_eq!(strip_ansi_codes("a\x1b]3008;cmdline=x\x18b"), "ab");
        assert_eq!(strip_ansi_codes("a\x1b]3008;cmdline=x\x1ab"), "ab");

        // feed_discard advances state identically without allocating output.
        let mut primed = AnsiStreamStripper::new();
        primed.feed_discard("prefix\x1b]3008;start=1;cmdline=hid");
        assert_eq!(primed.push("den\x1b\\visible"), "visible");

        // strip_osc_sequences preserves CSI SGR codes while removing OSC 3008.
        let mixed = "id:\x1b[31m12-12\x1b[0m\x1b]3008;cmdline=secret\x07!";
        assert_eq!(strip_osc_sequences(mixed), "id:\x1b[31m12-12\x1b[0m!");
    }
}
