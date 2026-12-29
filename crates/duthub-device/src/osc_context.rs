//! Passive streaming parser for UAPI.15 OSC 3008 hierarchical terminal context signals
//! and FinalTerm/Ghostty/VS Code OSC 133 semantic prompt boundaries.
//!
//! Only targets running modern systemd (`>= 257`) with `80-systemd-osc-context.sh` emit
//! OSC 3008 sequences, and shells with prompt integration emit OSC 133 sequences. Legacy
//! Linux (Debian 11/12), Android, BusyBox/Buildroot, U-Boot, and RTOS streams stay on the
//! zero-allocation `Ground` fast path and always yield `None`.
//!
//! The parser never transmits bytes back to the device and intentionally drops `cmdline`
//! values so sensitive command arguments are never surfaced into UI state or MCP status.

use duthub_core::ipc::{TerminalContextFrame, TerminalContextSnapshot};

/// Hard byte limit for one buffered OSC payload on untrusted serial streams.
const MAX_OSC_PAYLOAD_BYTES: usize = 8 * 1024;
/// Maximum nested context frames retained in the stack.
const MAX_STACK_DEPTH: usize = 16;
/// Maximum characters retained per decoded context field.
const MAX_FIELD_CHARS: usize = 256;
/// Maximum newlines allowed after a shell prompt marker with no new OSC before
/// assuming an external reboot/reset moved the console out of the semantic shell.
const MAX_UNPROMPTED_SHELL_LINES: usize = 16;

/// Semantic prompt/context boundary detected inside an RX byte slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OscSemanticEvent {
    /// Prompt started (`OSC 133;A`).
    PromptStart { end_offset: usize },
    /// Shell prompt is ready for command input (`OSC 3008 type=shell|chpwd`,
    /// `OSC 3008 end` returning to `type=shell`, or `OSC 133;B`).
    ShellPrompt { end_offset: usize },
    /// Shell finished reading input and started executing (`OSC 3008 type=command` or `OSC 133;C`).
    CommandStart { end_offset: usize },
    /// Command or context ended (`OSC 3008 end=...` or `OSC 133;D`).
    ContextEnd { end_offset: usize },
    /// Device emitted full terminal reset RIS (`ESC c`).
    TerminalReset { end_offset: usize },
}

/// Active semantic shell integration protocol detected on a live serial console.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemanticProtocol {
    /// UAPI.15 OSC 3008 (systemd `>= 257` `80-systemd-osc-context.sh`).
    Osc3008,
    /// `FinalTerm` / Ghostty / VS Code / Fish / Starship OSC 133 semantic prompts.
    Osc133,
}

impl SemanticProtocol {
    /// Encode for lock-free atomic storage (`0` = none).
    #[must_use]
    pub(crate) const fn to_u8(self) -> u8 {
        match self {
            Self::Osc3008 => 1,
            Self::Osc133 => 2,
        }
    }

    /// Decode from lock-free atomic storage (`0` = none).
    #[must_use]
    pub(crate) const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Osc3008),
            2 => Some(Self::Osc133),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SemanticPromptPhase {
    #[default]
    Inactive,
    PromptReady {
        lines_seen: usize,
        protocol: SemanticProtocol,
    },
    Executing,
}

#[derive(Debug, Default)]
enum ParseState {
    #[default]
    Ground,
    Esc,
    Osc {
        buf: Vec<u8>,
        overflow: bool,
    },
    OscEsc {
        buf: Vec<u8>,
        overflow: bool,
    },
    OscC2 {
        buf: Vec<u8>,
        overflow: bool,
    },
    /// Zero-allocation discard states for DCS (`ESC P`), APC (`ESC _`), PM (`ESC ^`), and SOS (`ESC X`).
    /// Exits only on `ESC \`, UTF-8 C1 ST (`0xC2 0x9C`), `CAN`/`SUB`, or `ESC c` RIS so multi-line
    /// control strings never leak embedded OSC sequences.
    IgnoreString,
    IgnoreStringEsc,
    IgnoreStringC2,
}

/// Streaming OSC 3008 + OSC 133 tracker maintaining the active hierarchical context stack
/// and semantic prompt readiness state.
#[derive(Debug, Default)]
pub(crate) struct OscContextTracker {
    state: ParseState,
    stack: Vec<TerminalContextFrame>,
    last_exit: Option<String>,
    phase: SemanticPromptPhase,
    seen_command_boundary: bool,
    command_boundary_broken: bool,
}

impl OscContextTracker {
    /// Construct an empty tracker in the `Ground` / `Inactive` state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear parser state, active context stack, last exit status, and semantic prompt state.
    pub fn reset(&mut self) {
        self.state = ParseState::Ground;
        self.stack.clear();
        self.last_exit = None;
        self.phase = SemanticPromptPhase::Inactive;
        self.seen_command_boundary = false;
        self.command_boundary_broken = false;
    }

    /// Whether the tracker can safely skip bytes that contain no `ESC` (`0x1b`).
    #[must_use]
    pub fn is_idle_ground(&self) -> bool {
        matches!(self.state, ParseState::Ground)
            && !matches!(self.phase, SemanticPromptPhase::PromptReady { .. })
    }

    /// Active semantic shell protocol when the console is at a healthy prompt
    /// and its command-start boundary (`PS0` / `133;C`) has not been broken.
    #[must_use]
    pub fn semantic_shell_protocol(&self) -> Option<SemanticProtocol> {
        if self.command_boundary_broken {
            return None;
        }
        match self.phase {
            SemanticPromptPhase::PromptReady { protocol, .. } => Some(protocol),
            SemanticPromptPhase::Inactive | SemanticPromptPhase::Executing => None,
        }
    }

    /// Whether the active console is at a semantic OSC 3008 / OSC 133 shell prompt
    /// and its command-start boundary (`PS0` / `133;C`) has not been broken.
    #[must_use]
    pub fn is_semantic_shell_ready(&self) -> bool {
        self.semantic_shell_protocol().is_some()
    }

    /// Trip the fallback breaker when a non-cancelled Agent command returned to a new
    /// prompt without firing `OSC 3008 type=command` or `OSC 133;C`.
    ///
    /// Keeps `phase` intact so `MAX_UNPROMPTED_SHELL_LINES` still expires stale context
    /// if the console later scrolls away without emitting any OSC sequences.
    pub fn note_missed_command_boundary(&mut self) {
        if !self.seen_command_boundary {
            self.command_boundary_broken = true;
        }
    }

    /// Feed raw RX bytes through the streaming state machine without observing events.
    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8]) {
        self.feed_with_events(bytes, false, |_| {});
    }

    /// Feed raw RX bytes and emit [`OscSemanticEvent`]s with exact end byte offsets.
    ///
    /// When `in_pending_agent_cmd` is `true`, newlines echoed as part of a multi-line
    /// Agent command do not trigger the stale-shell line expiration guard.
    pub fn feed_with_events(
        &mut self,
        bytes: &[u8],
        in_pending_agent_cmd: bool,
        mut on_event: impl FnMut(OscSemanticEvent),
    ) {
        if self.is_idle_ground() && !bytes.contains(&0x1b) {
            return;
        }
        for (idx, &byte) in bytes.iter().enumerate() {
            self.step(byte, idx + 1, in_pending_agent_cmd, &mut on_event);
        }
    }

    /// Return the effective merged context snapshot, or `None` when no OSC 3008 frame is active.
    #[must_use]
    pub fn snapshot(&self) -> Option<TerminalContextSnapshot> {
        let top = self.stack.last()?;
        let pick = |extract: fn(&TerminalContextFrame) -> Option<&str>| -> Option<String> {
            self.stack
                .iter()
                .rev()
                .find_map(|frame| extract(frame).map(str::to_owned))
        };
        Some(TerminalContextSnapshot {
            kind: top.kind.clone(),
            user: pick(|f| f.user.as_deref()),
            hostname: pick(|f| f.hostname.as_deref()),
            cwd: pick(|f| f.cwd.as_deref()),
            boot_id: pick(|f| f.boot_id.as_deref()),
            machine_id: pick(|f| f.machine_id.as_deref()),
            container: pick(|f| f.container.as_deref()),
            vm: pick(|f| f.vm.as_deref()),
            comm: top.comm.clone(),
            last_exit: self.last_exit.clone(),
            depth: u32::try_from(self.stack.len()).unwrap_or(u32::MAX),
            stack: self.stack.clone(),
        })
    }

    fn step(
        &mut self,
        byte: u8,
        end_offset: usize,
        in_pending_agent_cmd: bool,
        on_event: &mut impl FnMut(OscSemanticEvent),
    ) {
        let prev = std::mem::take(&mut self.state);
        self.state = match prev {
            ParseState::Ground => {
                if byte == 0x1b {
                    ParseState::Esc
                } else {
                    if byte == b'\n'
                        && !in_pending_agent_cmd
                        && let SemanticPromptPhase::PromptReady { lines_seen, .. } = &mut self.phase
                    {
                        *lines_seen = lines_seen.saturating_add(1);
                        if *lines_seen > MAX_UNPROMPTED_SHELL_LINES {
                            self.stack.clear();
                            self.last_exit = None;
                            self.phase = SemanticPromptPhase::Inactive;
                            self.seen_command_boundary = false;
                            self.command_boundary_broken = false;
                        }
                    }
                    ParseState::Ground
                }
            }
            ParseState::Esc => match byte {
                b']' => ParseState::Osc {
                    buf: Vec::new(),
                    overflow: false,
                },
                b'P' | b'_' | b'^' | b'X' => ParseState::IgnoreString,
                b'c' => {
                    self.reset();
                    on_event(OscSemanticEvent::TerminalReset { end_offset });
                    ParseState::Ground
                }
                0x1b => ParseState::Esc,
                _ => ParseState::Ground,
            },
            ParseState::Osc { mut buf, overflow } => match byte {
                0x07 => {
                    if !overflow {
                        self.finish_osc(&buf, end_offset, on_event);
                    }
                    ParseState::Ground
                }
                0x1b => ParseState::OscEsc { buf, overflow },
                0xc2 => ParseState::OscC2 { buf, overflow },
                0x18 | 0x1a | b'\r' | b'\n' => ParseState::Ground,
                _ => {
                    let overflow = push_osc_byte(&mut buf, byte, overflow);
                    ParseState::Osc { buf, overflow }
                }
            },
            ParseState::OscEsc { buf, overflow } => match byte {
                b'\\' => {
                    if !overflow {
                        self.finish_osc(&buf, end_offset, on_event);
                    }
                    ParseState::Ground
                }
                b'c' => {
                    self.reset();
                    on_event(OscSemanticEvent::TerminalReset { end_offset });
                    ParseState::Ground
                }
                0x1b => ParseState::Esc,
                b']' => ParseState::Osc {
                    buf: Vec::new(),
                    overflow: false,
                },
                _ => ParseState::Ground,
            },
            ParseState::OscC2 { mut buf, overflow } => match byte {
                // UTF-8 encoding of 8-bit C1 String Terminator (U+009C) or BEL.
                0x9c | 0x07 => {
                    if !overflow {
                        self.finish_osc(&buf, end_offset, on_event);
                    }
                    ParseState::Ground
                }
                0x1b => {
                    let overflow = push_osc_byte(&mut buf, 0xc2, overflow);
                    ParseState::OscEsc { buf, overflow }
                }
                0x18 | 0x1a | b'\r' | b'\n' => ParseState::Ground,
                0xc2 => {
                    let overflow = push_osc_byte(&mut buf, 0xc2, overflow);
                    ParseState::OscC2 { buf, overflow }
                }
                _ => {
                    let overflow = push_osc_byte(&mut buf, 0xc2, overflow);
                    let overflow = push_osc_byte(&mut buf, byte, overflow);
                    ParseState::Osc { buf, overflow }
                }
            },
            ParseState::IgnoreString => match byte {
                0x1b => ParseState::IgnoreStringEsc,
                0xc2 => ParseState::IgnoreStringC2,
                0x18 | 0x1a => ParseState::Ground,
                _ => ParseState::IgnoreString,
            },
            ParseState::IgnoreStringEsc => match byte {
                b'\\' | 0x18 | 0x1a => ParseState::Ground,
                b'c' => {
                    self.reset();
                    on_event(OscSemanticEvent::TerminalReset { end_offset });
                    ParseState::Ground
                }
                0x1b => ParseState::IgnoreStringEsc,
                _ => ParseState::IgnoreString,
            },
            ParseState::IgnoreStringC2 => match byte {
                0x9c | 0x18 | 0x1a => ParseState::Ground,
                0x1b => ParseState::IgnoreStringEsc,
                0xc2 => ParseState::IgnoreStringC2,
                _ => ParseState::IgnoreString,
            },
        };
    }

    fn finish_osc(
        &mut self,
        payload: &[u8],
        end_offset: usize,
        on_event: &mut impl FnMut(OscSemanticEvent),
    ) {
        if let Some(body) = payload.strip_prefix(b"3008;") {
            self.finish_osc3008(body, end_offset, on_event);
        } else if let Some(body) = payload.strip_prefix(b"133;") {
            self.finish_osc133(body, end_offset, on_event);
        }
    }

    fn finish_osc133(
        &mut self,
        body: &[u8],
        end_offset: usize,
        on_event: &mut impl FnMut(OscSemanticEvent),
    ) {
        let Some(&tag) = body.first() else {
            return;
        };
        if body.len() > 1 && body[1] != b';' {
            return;
        }
        match tag {
            b'A' => {
                self.phase = SemanticPromptPhase::Executing;
                on_event(OscSemanticEvent::PromptStart { end_offset });
            }
            b'B' => {
                // Prefer OSC 3008 when both OSC 3008 and OSC 133 are active on the same shell.
                let protocol = if self.stack.last().and_then(|f| f.kind.as_deref()) == Some("shell")
                {
                    SemanticProtocol::Osc3008
                } else {
                    SemanticProtocol::Osc133
                };
                self.phase = SemanticPromptPhase::PromptReady {
                    lines_seen: 0,
                    protocol,
                };
                on_event(OscSemanticEvent::ShellPrompt { end_offset });
            }
            b'C' => {
                self.phase = SemanticPromptPhase::Executing;
                self.seen_command_boundary = true;
                self.command_boundary_broken = false;
                on_event(OscSemanticEvent::CommandStart { end_offset });
            }
            b'D' => {
                self.phase = SemanticPromptPhase::Executing;
                on_event(OscSemanticEvent::ContextEnd { end_offset });
            }
            _ => {}
        }
    }

    fn finish_osc3008(
        &mut self,
        body: &[u8],
        end_offset: usize,
        on_event: &mut impl FnMut(OscSemanticEvent),
    ) {
        let body_str = String::from_utf8_lossy(body);
        let mut start_id: Option<String> = None;
        let mut end_id: Option<String> = None;
        let mut kind: Option<String> = None;
        let mut user: Option<String> = None;
        let mut hostname: Option<String> = None;
        let mut cwd: Option<String> = None;
        let mut boot_id: Option<String> = None;
        let mut machine_id: Option<String> = None;
        let mut container: Option<String> = None;
        let mut vm: Option<String> = None;
        let mut comm: Option<String> = None;
        let mut exit_status: Option<String> = None;

        for part in body_str.split(';') {
            let Some((raw_key, raw_val)) = part.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            match key {
                "start" => start_id = Some(decode_osc3008_value(raw_val)),
                "end" => end_id = Some(decode_osc3008_value(raw_val)),
                "type" => kind = non_empty(decode_osc3008_value(raw_val)),
                "user" => user = non_empty(decode_osc3008_value(raw_val)),
                "hostname" => hostname = non_empty(decode_osc3008_value(raw_val)),
                "cwd" => cwd = non_empty(decode_osc3008_value(raw_val)),
                "bootid" => boot_id = non_empty(decode_osc3008_value(raw_val)),
                "machineid" => machine_id = non_empty(decode_osc3008_value(raw_val)),
                "container" => container = non_empty(decode_osc3008_value(raw_val)),
                "vm" => vm = non_empty(decode_osc3008_value(raw_val)),
                "comm" => comm = non_empty(decode_osc3008_value(raw_val)),
                "exit" => exit_status = non_empty(decode_osc3008_value(raw_val)),
                // Intentionally ignore `cmdline` and unknown keys without decoding or allocating.
                _ => {}
            }
        }

        if let Some(id) = start_id.filter(|id| !id.is_empty()) {
            let incoming_kind = kind.clone();
            let is_new_shell_frame = incoming_kind.as_deref() == Some("shell")
                && !self.stack.iter().any(|frame| frame.id == id);
            if is_new_shell_frame {
                self.seen_command_boundary = false;
                self.command_boundary_broken = false;
            }
            let updates = TerminalContextFrame {
                id: id.clone(),
                kind,
                user,
                hostname,
                cwd,
                boot_id,
                machine_id,
                container,
                vm,
                comm,
            };
            if let Some(pos) = self.stack.iter().rposition(|frame| frame.id == id) {
                self.stack.truncate(pos + 1);
                let frame = &mut self.stack[pos];
                if updates.kind.is_some() {
                    frame.kind = updates.kind;
                }
                if updates.user.is_some() {
                    frame.user = updates.user;
                }
                if updates.hostname.is_some() {
                    frame.hostname = updates.hostname;
                }
                if updates.cwd.is_some() {
                    frame.cwd = updates.cwd;
                }
                if updates.boot_id.is_some() {
                    frame.boot_id = updates.boot_id;
                }
                if updates.machine_id.is_some() {
                    frame.machine_id = updates.machine_id;
                }
                if updates.container.is_some() {
                    frame.container = updates.container;
                }
                if updates.vm.is_some() {
                    frame.vm = updates.vm;
                }
                if updates.comm.is_some() {
                    frame.comm = updates.comm;
                }
            } else {
                if self.stack.len() >= MAX_STACK_DEPTH {
                    self.stack.remove(0);
                }
                self.stack.push(updates);
            }
            let top_kind = self.stack.last().and_then(|f| f.kind.as_deref());
            match incoming_kind.as_deref().or(top_kind) {
                Some("command") => {
                    self.phase = SemanticPromptPhase::Executing;
                    self.seen_command_boundary = true;
                    self.command_boundary_broken = false;
                    on_event(OscSemanticEvent::CommandStart { end_offset });
                }
                Some("shell" | "chpwd") => {
                    self.phase = SemanticPromptPhase::PromptReady {
                        lines_seen: 0,
                        protocol: SemanticProtocol::Osc3008,
                    };
                    on_event(OscSemanticEvent::ShellPrompt { end_offset });
                }
                _ => {
                    self.phase = SemanticPromptPhase::Executing;
                }
            }
        } else if let Some(id) = end_id {
            let target = if id.is_empty() {
                self.stack.len().checked_sub(1)
            } else {
                self.stack.iter().rposition(|frame| frame.id == id)
            };
            if let Some(pos) = target {
                if self.stack[pos].kind.as_deref() == Some("command")
                    && let Some(status) = exit_status
                {
                    self.last_exit = Some(status);
                }
                self.stack.truncate(pos);
            } else if let Some(status) = exit_status {
                self.last_exit = Some(status);
            }
            on_event(OscSemanticEvent::ContextEnd { end_offset });
            match self.stack.last().and_then(|f| f.kind.as_deref()) {
                None => {
                    self.phase = SemanticPromptPhase::Inactive;
                }
                Some("shell") => {
                    self.phase = SemanticPromptPhase::PromptReady {
                        lines_seen: 0,
                        protocol: SemanticProtocol::Osc3008,
                    };
                    on_event(OscSemanticEvent::ShellPrompt { end_offset });
                }
                Some(_) => {
                    self.phase = SemanticPromptPhase::Executing;
                }
            }
        }
    }
}

fn push_osc_byte(buf: &mut Vec<u8>, byte: u8, overflow: bool) -> bool {
    if overflow || buf.len() >= MAX_OSC_PAYLOAD_BYTES {
        return true;
    }
    buf.push(byte);
    false
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn decode_hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    Some((nibble(hi)? << 4) | nibble(lo)?)
}

/// Decode UAPI.15 `\xHH` escapes (including `\x3b` `;` and `\x5c` `\`), strip control
/// characters, and clamp to [`MAX_FIELD_CHARS`] characters.
fn decode_osc3008_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1].eq_ignore_ascii_case(&b'x')
            && let Some(val) = decode_hex_byte(bytes[i + 2], bytes[i + 3])
        {
            decoded.push(val);
            i += 4;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let text = String::from_utf8_lossy(&decoded);
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_FIELD_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ut_osc3008_parses_nested_shell_container_command_and_end_exit() {
        let mut tracker = OscContextTracker::new();
        tracker.feed(
            b"\x1b]3008;start=sh1;type=shell;user=root;hostname=rk3588;cwd=/root;bootid=9c12abcd-1111;machineid=deadbeef;comm=bash\x1b\\",
        );
        let sh = tracker.snapshot().expect("shell context active");
        assert_eq!(sh.kind.as_deref(), Some("shell"));
        assert_eq!(sh.user.as_deref(), Some("root"));
        assert_eq!(sh.hostname.as_deref(), Some("rk3588"));
        assert_eq!(sh.cwd.as_deref(), Some("/root"));
        assert_eq!(sh.boot_id.as_deref(), Some("9c12abcd-1111"));
        assert_eq!(sh.machine_id.as_deref(), Some("deadbeef"));
        assert_eq!(sh.comm.as_deref(), Some("bash"));
        assert_eq!(sh.depth, 1);
        assert_eq!(sh.last_exit, None);

        // Enter nested container and execute a command whose `cmdline` must be dropped.
        tracker.feed(b"\x1b]3008;start=c1;type=container;container=edge-app;cwd=/app\x07");
        tracker
            .feed(b"\x1b]3008;start=cmd1;type=command;comm=curl;cmdline=curl --token secret\x1b\\");
        let nested = tracker.snapshot().expect("nested context active");
        assert_eq!(nested.kind.as_deref(), Some("command"));
        assert_eq!(nested.user.as_deref(), Some("root"));
        assert_eq!(nested.hostname.as_deref(), Some("rk3588"));
        assert_eq!(nested.container.as_deref(), Some("edge-app"));
        assert_eq!(nested.cwd.as_deref(), Some("/app"));
        assert_eq!(nested.comm.as_deref(), Some("curl"));
        assert_eq!(nested.depth, 3);
        let serialized = serde_json::to_string(&nested).unwrap();
        assert!(
            !serialized.contains("secret") && !serialized.contains("cmdline"),
            "cmdline secrets must never appear in context snapshots: {serialized}"
        );

        // Ending the command records `lastExit` and pops back to the container frame.
        tracker.feed(b"\x1b]3008;end=cmd1;exit=success\x1b\\");
        let after_cmd = tracker.snapshot().expect("container context active");
        assert_eq!(after_cmd.kind.as_deref(), Some("container"));
        assert_eq!(after_cmd.last_exit.as_deref(), Some("success"));
        assert_eq!(after_cmd.depth, 2);

        // Updating an existing outer frame unwinds unclosed inner frames.
        tracker.feed(b"\x1b]3008;start=sh1;cwd=/var/log\x1b\\");
        let updated = tracker.snapshot().expect("shell context updated");
        assert_eq!(updated.depth, 1);
        assert_eq!(updated.kind.as_deref(), Some("shell"));
        assert_eq!(updated.cwd.as_deref(), Some("/var/log"));
        assert_eq!(updated.container, None);

        // Ending the outer shell clears the snapshot.
        tracker.feed(b"\x1b]3008;end=sh1\x1b\\");
        assert_eq!(tracker.snapshot(), None);
    }

    #[test]
    fn ut_osc3008_handles_split_chunks_bel_st_and_c1_st() {
        let mut tracker = OscContextTracker::new();
        for chunk in [
            b"\x1b]300".as_slice(),
            b"8;start=a;type=sh".as_slice(),
            b"ell;hostname=board;cwd=/tmp\x1b".as_slice(),
            b"\\".as_slice(),
        ] {
            tracker.feed(chunk);
        }
        let s1 = tracker.snapshot().expect("ST-terminated split frame");
        assert_eq!(s1.hostname.as_deref(), Some("board"));
        assert_eq!(s1.cwd.as_deref(), Some("/tmp"));

        // 8-bit UTF-8 C1 ST terminator (0xC2 0x9C) split across chunks.
        tracker.feed(b"\x1b]3008;start=b;type=elevate;user=admin\xc2");
        tracker.feed(b"\x9c");
        let s2 = tracker.snapshot().expect("C1-ST-terminated split frame");
        assert_eq!(s2.kind.as_deref(), Some("elevate"));
        assert_eq!(s2.user.as_deref(), Some("admin"));
        assert_eq!(s2.depth, 2);

        // BEL-terminated close.
        tracker.feed(b"\x1b]3008;end=b\x07");
        assert_eq!(tracker.snapshot().expect("shell remains").depth, 1);
    }

    #[test]
    fn ut_osc3008_unescapes_semicolon_backslash_and_sanitizes_control_chars() {
        let mut tracker = OscContextTracker::new();
        tracker.feed(b"\x1b]3008;start=esc;type=shell;cwd=/tmp/a\\x3bb\\x5cc\\x07d\x1b\\");
        let snap = tracker.snapshot().expect("decoded frame");
        assert_eq!(snap.cwd.as_deref(), Some("/tmp/a;b\\cd"));
    }

    #[test]
    fn ut_osc3008_ignores_legacy_streams_and_bounds_depth_and_payload() {
        let mut tracker = OscContextTracker::new();
        // Legacy Debian 11/12, Android, BusyBox, U-Boot, and RTOS output.
        for stream in [
            b"U-Boot 2024.01\r\n=> printenv\r\n".as_slice(),
            b"root@debian12:~# uname -a\r\n".as_slice(),
            b"130|console:/ $ logcat -d\r\n".as_slice(),
            b"/ # busybox sh\r\n".as_slice(),
            b"\x1b]0;xterm title\x07\x1b]7;file:///root\x1b\\".as_slice(),
        ] {
            tracker.feed(stream);
            assert_eq!(tracker.snapshot(), None);
        }

        // Oversized payload is discarded cleanly without poisoning subsequent valid frames.
        let mut oversized = b"\x1b]3008;start=big;cwd=".to_vec();
        oversized.extend(std::iter::repeat_n(b'a', MAX_OSC_PAYLOAD_BYTES + 256));
        oversized.extend_from_slice(b"\x1b\\");
        tracker.feed(&oversized);
        assert_eq!(tracker.snapshot(), None);

        // Depth is bounded to MAX_STACK_DEPTH.
        for i in 0..(MAX_STACK_DEPTH + 5) {
            tracker.feed(format!("\x1b]3008;start=id-{i};type=shell;user=u{i}\x1b\\").as_bytes());
        }
        let capped = tracker.snapshot().expect("capped stack active");
        assert_eq!(capped.depth, u32::try_from(MAX_STACK_DEPTH).unwrap());
        assert_eq!(capped.user.as_deref(), Some("u20"));

        tracker.reset();
        assert_eq!(tracker.snapshot(), None);
        assert!(!tracker.is_semantic_shell_ready());
    }

    #[test]
    fn ut_semantic_shell_readiness_osc3008_and_osc133() {
        let mut tracker = OscContextTracker::new();
        assert!(!tracker.is_semantic_shell_ready());

        let mut events = Vec::new();
        tracker.feed_with_events(
            b"\x1b]3008;start=s1;type=shell;user=root;hostname=d13\x1b\\",
            false,
            |ev| events.push(ev),
        );
        assert!(tracker.is_semantic_shell_ready());
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );
        assert!(matches!(
            events.as_slice(),
            [OscSemanticEvent::ShellPrompt { .. }]
        ));

        // When OSC 133;B fires on top of an active OSC 3008 shell, keep Osc3008 priority.
        tracker.feed(b"\x1b]133;B\x07");
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );

        // Nested ssh/command lowers readiness until it ends and returns to shell.
        tracker.feed(b"\x1b]3008;start=c1;type=command;comm=ssh\x1b\\");
        assert!(!tracker.is_semantic_shell_ready());
        assert_eq!(tracker.semantic_shell_protocol(), None);
        tracker.feed(b"\x1b]3008;end=c1;exit=success\x1b\\");
        assert!(tracker.is_semantic_shell_ready());
        assert_eq!(
            tracker.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc3008)
        );

        // OSC 133 tracks semantic readiness without populating OSC 3008 context stack.
        let mut osc133 = OscContextTracker::new();
        let mut ev133 = Vec::new();
        osc133.feed_with_events(
            b"\x1b]133;A\x07root@host:~# \x1b]133;B\x07ls\x1b]133;C\x07out\x1b]133;D;0\x07",
            false,
            |ev| ev133.push(ev),
        );
        assert_eq!(osc133.snapshot(), None);
        assert!(!osc133.is_semantic_shell_ready());
        assert_eq!(osc133.semantic_shell_protocol(), None);
        assert!(matches!(
            ev133.as_slice(),
            [
                OscSemanticEvent::PromptStart { .. },
                OscSemanticEvent::ShellPrompt { .. },
                OscSemanticEvent::CommandStart { .. },
                OscSemanticEvent::ContextEnd { .. }
            ]
        ));
        osc133.feed(b"\x1b]133;B\x07");
        assert!(osc133.is_semantic_shell_ready());
        assert_eq!(
            osc133.semantic_shell_protocol(),
            Some(SemanticProtocol::Osc133)
        );
        assert_eq!(
            SemanticProtocol::from_u8(SemanticProtocol::Osc3008.to_u8()),
            Some(SemanticProtocol::Osc3008)
        );
        assert_eq!(
            SemanticProtocol::from_u8(SemanticProtocol::Osc133.to_u8()),
            Some(SemanticProtocol::Osc133)
        );
        assert_eq!(SemanticProtocol::from_u8(0), None);
    }

    #[test]
    fn ut_unprompted_lines_and_ris_expire_stale_shell_prompt() {
        let mut tracker = OscContextTracker::new();
        tracker.feed(b"\x1b]3008;start=s1;type=shell\x1b\\");
        assert!(tracker.is_semantic_shell_ready());

        // Pending multi-line Agent command newlines do not expire the shell prompt.
        tracker.feed_with_events(&[b'\n'; MAX_UNPROMPTED_SHELL_LINES + 4], true, |_| {});
        assert!(tracker.is_semantic_shell_ready());

        // Unprompted boot output without OSC expires stale shell context.
        tracker.feed_with_events(&[b'\n'; MAX_UNPROMPTED_SHELL_LINES + 1], false, |_| {});
        assert!(!tracker.is_semantic_shell_ready());
        assert_eq!(tracker.snapshot(), None);

        // Full terminal reset RIS (`ESC c`) clears context immediately.
        tracker.feed(b"\x1b]3008;start=s2;type=shell\x1b\\");
        assert!(tracker.is_semantic_shell_ready());
        let mut reset_seen = false;
        tracker.feed_with_events(b"\x1bc", false, |ev| {
            if matches!(ev, OscSemanticEvent::TerminalReset { .. }) {
                reset_seen = true;
            }
        });
        assert!(reset_seen);
        assert!(!tracker.is_semantic_shell_ready());
        assert_eq!(tracker.snapshot(), None);
    }

    #[test]
    fn ut_missed_command_boundary_trips_fallback_breaker() {
        let mut tracker = OscContextTracker::new();
        tracker.feed(b"\x1b]3008;start=s1;type=shell\x1b\\");
        assert!(tracker.is_semantic_shell_ready());

        // Returning to a prompt without ever seeing `type=command` disables semantic mode.
        tracker.note_missed_command_boundary();
        assert!(!tracker.is_semantic_shell_ready());

        // Re-sending the same shell frame ID keeps the breaker tripped.
        tracker.feed(b"\x1b]3008;start=s1;type=shell;cwd=/tmp\x1b\\");
        assert!(!tracker.is_semantic_shell_ready());

        // Observing a real `type=command` + `end` self-heals the same shell frame.
        tracker.feed(b"\x1b]3008;start=c1;type=command;comm=ls\x1b\\");
        tracker.feed(b"\x1b]3008;end=c1;exit=success\x1b\\");
        assert!(tracker.is_semantic_shell_ready());

        // A brand-new shell frame also clears the breaker.
        tracker.note_missed_command_boundary();
        tracker.feed(b"\x1b]3008;start=s2;type=shell\x1b\\");
        assert!(tracker.is_semantic_shell_ready());
    }

    #[test]
    fn ut_field_truncation_exact_newline_expiry_and_broken_boundary_expiry() {
        let mut tracker = OscContextTracker::new();
        let long_cwd = "中".repeat(MAX_FIELD_CHARS + 20);
        let seq = format!("\x1b]3008;start=s1;type=shell;cwd=/{long_cwd}\x07");
        tracker.feed(seq.as_bytes());
        let snap = tracker.snapshot().expect("snapshot present");
        assert_eq!(
            snap.cwd.as_deref().unwrap().chars().count(),
            MAX_FIELD_CHARS
        );

        // Exactly 16 unprompted newlines keep context; the 17th expires it.
        tracker.feed_with_events(&[b'\n'; MAX_UNPROMPTED_SHELL_LINES], false, |_| {});
        assert!(tracker.snapshot().is_some());
        assert!(tracker.is_semantic_shell_ready());
        tracker.feed_with_events(b"\n", false, |_| {});
        assert_eq!(tracker.snapshot(), None);
        assert!(!tracker.is_semantic_shell_ready());

        // Broken command boundary still expires stale stack after >16 unprompted newlines.
        tracker.feed(b"\x1b]3008;start=s2;type=shell;user=root\x07");
        tracker.note_missed_command_boundary();
        assert!(!tracker.is_semantic_shell_ready());
        assert!(tracker.snapshot().is_some());
        tracker.feed_with_events(&[b'\n'; MAX_UNPROMPTED_SHELL_LINES + 1], false, |_| {});
        assert_eq!(tracker.snapshot(), None);
    }

    #[test]
    fn ut_dcs_apc_pm_sos_ignored_and_osc_esc_c_triggers_reset() {
        let mut tracker = OscContextTracker::new();
        for intro in [b"\x1bP", b"\x1b_", b"\x1b^", b"\x1bX"] {
            tracker.feed(intro);
            tracker.feed(b"line1\r\n\x1b]3008;start=fake;type=shell\x07\x1b]133;B\x07\x1b\\");
            assert_eq!(tracker.snapshot(), None);
            assert_eq!(tracker.semantic_shell_protocol(), None);
        }

        // Unterminated OSC interrupted by ESC c fires TerminalReset and clears context.
        tracker.feed(b"\x1b]3008;start=s1;type=shell\x07");
        assert!(tracker.snapshot().is_some());
        let mut saw_reset = false;
        tracker.feed_with_events(b"\x1b]3008;start=partial\x1bc", false, |ev| {
            if matches!(ev, OscSemanticEvent::TerminalReset { .. }) {
                saw_reset = true;
            }
        });
        assert!(saw_reset);
        assert_eq!(tracker.snapshot(), None);
        assert!(!tracker.is_semantic_shell_ready());
    }
}
