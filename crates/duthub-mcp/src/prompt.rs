//! Prompt-aware console matching, interactive sub-prompt detection, `--More--`
//! pagination handling, and command output cleanup for `serial_exec`.
//!
//! Adapted from the interactive console engine design of `mixelpixx/SSH-Connect`
//! to work over `duthub`'s cursor-based serial stream.

use std::sync::LazyLock;

use fancy_regex::Regex;

/// Default CLI prompt pattern matched against the current tail line.
///
/// Covers Linux/Android shells (`root@rk3588:~#`, `console:/ $`), network/switch
/// CLIs (`switch#`, `core-sw(config)#`), and U-Boot (`=> `).
pub const DEFAULT_PROMPT_PATTERN: &str = r"(?:[\w.@:~()/\\-]+[ ]?[#>$]|=>)\s*$";

/// Maximum `--More--` pager advances performed for a single command.
pub const MAX_AUTO_PAGES: u32 = 64;

/// Maximum commands permitted in one batched `serial_exec` call.
pub const MAX_BATCH_COMMANDS: usize = 32;

static PAGER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[ \t]*--\s*[Mm]ore\s*--[ \t]*").expect("static pager regex is valid")
});

static SUBPROMPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(password:|username:|login:|\[confirm\]|\[yes/no\]|\(yes/no\)|--\s*more\s*--)\s*$",
    )
    .expect("static sub-prompt regex is valid")
});

/// Compiled regex for interactive mid-command prompts and pagers.
#[must_use]
pub fn subprompt_re() -> &'static Regex {
    &SUBPROMPT_RE
}

/// True when a matched sub-prompt is a pagination prompt (`--More--`).
#[must_use]
pub fn is_pager(sub_prompt: &str) -> bool {
    sub_prompt.to_ascii_lowercase().contains("more")
}

/// Remove `--More--` pager markers and trailing whitespace from captured output.
#[must_use]
pub fn strip_pager(text: &str) -> String {
    PAGER_RE.replace_all(text, "").into_owned()
}

/// Strip ANSI escape sequences plus carriage returns and backspaces so tail-line
/// prompt matching and cleaned command output match human console rendering.
#[must_use]
pub fn normalize_console_text(raw: &str) -> String {
    let no_ansi = crate::keys::strip_ansi_codes(raw);
    let mut out = String::with_capacity(no_ansi.len());
    for ch in no_ansi.chars() {
        if matches!(ch, '\r' | '\u{08}') {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Return the current active tail line of normalized console output.
#[must_use]
pub fn tail_line(cleaned: &str) -> &str {
    cleaned.rsplit('\n').next().unwrap_or("")
}

fn bytes_eq_ignoring_ascii_ws(a: &str, b: &str) -> bool {
    let mut ai = a.bytes().filter(|byte| !byte.is_ascii_whitespace());
    let mut bi = b.bytes().filter(|byte| !byte.is_ascii_whitespace());
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) if x == y => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// Return `true` when the raw line at `line_idx` contains an interior bare `\r`
/// before its trailing line ending (typical of 80-col serial `readline` wrap redraws).
fn raw_line_has_bare_cr(raw_no_ansi: &str, line_idx: usize) -> bool {
    raw_no_ansi
        .split('\n')
        .nth(line_idx)
        .is_some_and(|line| line.trim_end_matches('\r').contains('\r'))
}

fn strip_ps2_prefix(line: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "cmdsubst> ",
        "dquote> ",
        "bquote> ",
        "quote> ",
        "while> ",
        "pipe> ",
        "for> ",
        "if> ",
        "> ",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = line.strip_prefix(prefix) {
            return rest;
        }
    }
    line
}

fn split_cmd_lines(command: &str) -> Vec<&str> {
    let body = command
        .strip_suffix("\r\n")
        .or_else(|| command.strip_suffix('\r'))
        .or_else(|| command.strip_suffix('\n'))
        .unwrap_or(command);
    if body.trim().is_empty() {
        return Vec::new();
    }
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push(&body[start..i]);
            i += if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            start = i;
        } else if bytes[i] == b'\n' {
            out.push(&body[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    if start <= body.len() {
        out.push(&body[start..]);
    }
    while out.last().is_some_and(|line| line.trim().is_empty()) {
        out.pop();
    }
    out
}

/// Clean a completed command's output: normalize ANSI/CR/BS, remove pager markers,
/// strip the leading echoed command line(s) (including multi-line PS2/continuation
/// echoes and tagged `# [agent]` lines), and (when `strip_prompt` is true) drop
/// the trailing CLI prompt line.
///
/// Pass `strip_prompt = false` when stopping on an interactive sub-prompt or
/// timeout so text like `Password:` or `[confirm]` is preserved verbatim.
#[must_use]
pub fn clean_command_output(raw: &str, command: &str, strip_prompt: bool) -> String {
    let cleaned = strip_pager(&normalize_console_text(raw));
    let mut lines: Vec<&str> = cleaned.split('\n').collect();

    let cmd_lines = split_cmd_lines(command);
    if !cmd_lines.is_empty() && lines.len() >= cmd_lines.len() {
        let mut raw_no_ansi: Option<String> = None;
        let all_match = cmd_lines.iter().enumerate().all(|(idx, expected)| {
            let expected_trim = expected.trim();
            let actual = if idx == 0 {
                lines[idx]
            } else {
                strip_ps2_prefix(lines[idx])
            };
            if actual.trim() == expected_trim {
                return true;
            }
            let no_ansi = raw_no_ansi.get_or_insert_with(|| crate::keys::strip_ansi_codes(raw));
            raw_line_has_bare_cr(no_ansi, idx) && bytes_eq_ignoring_ascii_ws(actual, expected_trim)
        });
        if all_match {
            lines.drain(..cmd_lines.len());
        }
    }

    if strip_prompt {
        while lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.pop();
        }
        if !lines.is_empty() {
            lines.pop();
        }
    }
    lines.join("\n").trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_prompt_matches_linux_android_uboot_and_switch_prompts() {
        let re = Regex::new(DEFAULT_PROMPT_PATTERN).expect("valid default prompt regex");
        for prompt in [
            "root@rk3588:~#",
            "console:/ $ ",
            "switch#",
            "Router>",
            "core-sw-01(config)#",
            "=> ",
        ] {
            assert!(
                re.is_match(prompt).unwrap(),
                "expected match for {prompt:?}"
            );
        }
        assert!(!re.is_match("plain log line without prompt").unwrap());
    }

    #[test]
    fn subprompt_matches_interactive_challenges_and_ignores_body_text() {
        let re = subprompt_re();
        assert!(re.is_match("Password: ").unwrap());
        assert!(re.is_match("Username:").unwrap());
        assert!(re.is_match("rk3588 login: ").unwrap());
        assert!(re.is_match("Proceed with reload? [confirm]").unwrap());
        assert!(re.is_match("Save? [yes/no]").unwrap());
        assert!(re.is_match("Continue (yes/no) ").unwrap());
        assert!(re.is_match(" --More-- ").unwrap());
        assert!(is_pager("--More--"));
        assert!(!is_pager("Password:"));
        assert!(!re.is_match("the password was changed yesterday").unwrap());
        assert!(!re.is_match("switch#").unwrap());
    }

    #[test]
    fn clean_command_output_strips_ansi_echo_pager_and_prompt() {
        let raw = "uname -a\r\n\x1b[0;32mLinux rk3588 6.1\x1b[0m\r\n --More-- \x08\x08\x08more text\r\nroot@rk3588:~# ";
        let cleaned = clean_command_output(raw, "uname -a", true);
        assert_eq!(cleaned, "Linux rk3588 6.1\nmore text");
    }

    #[test]
    fn clean_command_output_preserves_subprompt_when_strip_prompt_false() {
        let raw = "su -\r\nPassword: ";
        assert_eq!(clean_command_output(raw, "su -", false), "Password:");
    }

    #[test]
    fn ut_clean_command_output_strips_cr_wrapped_tagged_echo() {
        let raw = "cat /proc/cmd\r line # [agent]\r\nconsole=ttyFIQ0\r\nroot@rk3588:~# ";
        let cleaned = clean_command_output(raw, "cat /proc/cmdline # [agent]", true);
        assert_eq!(cleaned, "console=ttyFIQ0");

        // Without an interior bare `\r`, non-identical first output lines are preserved.
        let no_cr = "cat /proc/cmd line # [agent]\r\nconsole=ttyFIQ0\r\nroot@rk3588:~# ";
        let kept = clean_command_output(no_cr, "cat /proc/cmdline # [agent]", true);
        assert_eq!(kept, "cat /proc/cmd line # [agent]\nconsole=ttyFIQ0");
    }

    #[test]
    fn ut_clean_command_output_strips_multiline_tagged_ps2_and_continuation_echoes() {
        let loop_cmd = "for i in 1 2; do\recho $i # [agent]\rdone # [agent]\r";
        let loop_raw = "for i in 1 2; do\r\n> echo $i # [agent]\r\n> done # [agent]\r\n1\r\n2\r\nroot@rk3588:~# ";
        assert_eq!(clean_command_output(loop_raw, loop_cmd, true), "1\n2");

        let cont_cmd = "echo \\\nhello # [agent]\n";
        let cont_raw = "echo \\\r\n> hello # [agent]\r\nhello\r\nroot@rk3588:~# ";
        assert_eq!(clean_command_output(cont_raw, cont_cmd, true), "hello");
    }
}
