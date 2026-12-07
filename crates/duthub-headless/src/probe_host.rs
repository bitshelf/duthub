//! Headless `OpenOCD` probe and USB HID injection host owned by [`crate::DaemonCore`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use duthub_core::model::{DutConfig, DutsFile};
use duthub_core::util::lock_unpoisoned;
use duthub_hid::{HidBackend, HidReport, HidService, ascii_to_hid_key};
use duthub_mcp::state::{HidResultDto, OpenOcdResultDto};
use duthub_openocd::{OpenOcdSession, ResetMode};

/// Owns per-DUT `OpenOCD` probe sessions and the shared HID injection service.
pub struct ProbeHost {
    hid: HidService,
    openocd_sessions: Mutex<HashMap<String, OpenOcdSession>>,
    artifact_root: PathBuf,
}

impl std::fmt::Debug for ProbeHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let sessions = lock_unpoisoned(&self.openocd_sessions).len();
        f.debug_struct("ProbeHost")
            .field("openocd_sessions", &sessions)
            .field("artifact_root", &self.artifact_root)
            .finish_non_exhaustive()
    }
}

impl ProbeHost {
    #[must_use]
    pub fn new(hid_backend: Arc<dyn HidBackend>, artifact_root: PathBuf) -> Self {
        Self {
            hid: HidService::new(hid_backend),
            openocd_sessions: Mutex::new(HashMap::new()),
            artifact_root,
        }
    }

    /// Execute one `OpenOCD` probe operation against `dut`'s configured probe.
    pub async fn openocd_exec(
        &self,
        dut: &DutConfig,
        op: &str,
        file_id: Option<&str>,
        address: Option<u64>,
        value: Option<u32>,
        count: Option<u32>,
    ) -> Result<OpenOcdResultDto, String> {
        if !dut.openocd.enabled {
            return Err(format!("OpenOCD probe is not enabled for DUT '{}'", dut.id));
        }
        let started = Instant::now();

        if op == "status" {
            let mut map = lock_unpoisoned(&self.openocd_sessions);
            let status = if let Some(session) = map.get_mut(&dut.id) {
                session.status()
            } else {
                duthub_openocd::OpenOcdStatus {
                    running: false,
                    tcl_port: None,
                    adapter: dut.openocd.adapter.clone(),
                    target: dut.openocd.target.clone(),
                }
            };
            let output = serde_json::to_string(&status).unwrap_or_else(|_| "stopped".into());
            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            return Ok(OpenOcdResultDto {
                op: op.to_owned(),
                output,
                elapsed_ms,
            });
        }

        let existing = lock_unpoisoned(&self.openocd_sessions).remove(&dut.id);
        let mut session = match existing {
            Some(sess) => sess,
            None => OpenOcdSession::start(&dut.openocd).map_err(|err| err.to_string())?,
        };

        let rpc_res = async {
            let mut client = session.connect_rpc().await.map_err(|err| err.to_string())?;
            match op {
                "halt" => client.halt().await.map_err(|err| err.to_string()),
                "resume" => client.resume().await.map_err(|err| err.to_string()),
                "reset" => client
                    .reset(ResetMode::Run)
                    .await
                    .map_err(|err| err.to_string()),
                "reset_halt" => client
                    .reset(ResetMode::Halt)
                    .await
                    .map_err(|err| err.to_string()),
                "regs" => client.command("reg").await.map_err(|err| err.to_string()),
                "mdw" => {
                    let addr = address.ok_or_else(|| "address is required for mdw".to_owned())?;
                    let words = count.unwrap_or(1).clamp(1, 256);
                    client
                        .command(&format!("mdw 0x{addr:x} {words}"))
                        .await
                        .map_err(|err| err.to_string())
                }
                "mww" => {
                    let addr = address.ok_or_else(|| "address is required for mww".to_owned())?;
                    let word = value.ok_or_else(|| "value is required for mww".to_owned())?;
                    client
                        .command(&format!("mww 0x{addr:x} 0x{word:x}"))
                        .await
                        .map_err(|err| err.to_string())
                }
                "flash_write" => {
                    let fid = file_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "fileId is required for flash_write".to_owned())?;
                    let verified = duthub_core::dut_artifacts::resolve_owned_file(
                        &self.artifact_root,
                        &dut.id,
                        &dut.name,
                        fid,
                    )
                    .map_err(|err| format!("file fence rejected probe image: {err}"))?;
                    client
                        .program(&verified, true, true)
                        .await
                        .map_err(|err| err.to_string())
                }
                other => Err(format!("unsupported OpenOCD op: {other}")),
            }
        }
        .await;

        if rpc_res.is_ok() {
            lock_unpoisoned(&self.openocd_sessions).insert(dut.id.clone(), session);
        } else {
            session.stop();
        }
        let output = rpc_res?;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(OpenOcdResultDto {
            op: op.to_owned(),
            output,
            elapsed_ms,
        })
    }

    /// Execute one HID keyboard/mouse injection operation for `dut`.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors hid MCP tool parameters directly"
    )]
    pub fn hid_exec(
        &self,
        dut: &DutConfig,
        op: &str,
        text: Option<&str>,
        keys: Option<&[String]>,
        dx: Option<i8>,
        dy: Option<i8>,
        buttons: Option<u8>,
    ) -> Result<HidResultDto, String> {
        if !dut.hid.enabled {
            return Err(format!("HID injection is not enabled for DUT '{}'", dut.id));
        }
        let report = match op {
            "type_text" => {
                let payload = text
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "text is required for type_text".to_owned())?;
                HidReport::KeyboardText {
                    text: payload.to_owned(),
                }
            }
            "key_tap" => {
                let key = text
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "text is required for key_tap".to_owned())?;
                let (modifiers, keycode) = parse_named_key(key)?;
                HidReport::KeyPress { modifiers, keycode }
            }
            "key_chord" => {
                let chord = keys
                    .filter(|k| !k.is_empty())
                    .ok_or_else(|| "keys is required for key_chord".to_owned())?;
                let (modifiers, keycode) = parse_key_chord(chord)?;
                HidReport::KeyPress { modifiers, keycode }
            }
            "mouse_move" => HidReport::MouseMove {
                dx: dx.unwrap_or(0),
                dy: dy.unwrap_or(0),
                buttons: buttons.unwrap_or(0),
            },
            "mouse_click" => HidReport::MouseMove {
                dx: 0,
                dy: 0,
                buttons: buttons.unwrap_or(1),
            },
            other => return Err(format!("unsupported HID op: {other}")),
        };
        let reports_sent = self
            .hid
            .inject(&dut.hid, &report)
            .map_err(|err| err.to_string())?;
        Ok(HidResultDto {
            op: op.to_owned(),
            reports_sent,
        })
    }

    /// Reconcile running `OpenOCD` sessions when `duts.json` changes, stopping removed or disabled probes.
    pub fn reconcile_duts(&self, duts: &DutsFile) {
        let to_stop: Vec<OpenOcdSession> = {
            let mut map = lock_unpoisoned(&self.openocd_sessions);
            let stale_ids: Vec<String> = map
                .keys()
                .filter(|id| !duts.duts.iter().any(|d| &d.id == *id && d.openocd.enabled))
                .cloned()
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        for mut session in to_stop {
            session.stop();
        }
    }

    /// Stop every running `OpenOCD` session cleanly on daemon shutdown.
    pub fn shutdown(&self) {
        let drained: Vec<OpenOcdSession> = lock_unpoisoned(&self.openocd_sessions)
            .drain()
            .map(|(_, session)| session)
            .collect();
        for mut session in drained {
            session.stop();
        }
    }
}

fn parse_modifier_bit(token: &str) -> Option<u8> {
    match token.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "lctrl" => Some(0x01),
        "shift" | "lshift" => Some(0x02),
        "alt" | "lalt" => Some(0x04),
        "gui" | "meta" | "win" | "super" | "cmd" => Some(0x08),
        _ => None,
    }
}

fn parse_named_key(raw: &str) -> Result<(u8, u8), String> {
    let lower = raw.trim().to_ascii_lowercase();
    let special = match lower.as_str() {
        "enter" | "return" => Some(0x28),
        "esc" | "escape" => Some(0x29),
        "backspace" => Some(0x2a),
        "tab" => Some(0x2b),
        "space" => Some(0x2c),
        "del" | "delete" => Some(0x4c),
        "home" => Some(0x4a),
        "end" => Some(0x4d),
        "right" => Some(0x4f),
        "left" => Some(0x50),
        "down" => Some(0x51),
        "up" => Some(0x52),
        _ => None,
    };
    if let Some(code) = special {
        return Ok((0, code));
    }
    let mut chars = raw.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && let Some(pair) = ascii_to_hid_key(ch)
    {
        return Ok(pair);
    }
    Err(format!("unsupported HID key name: {raw:?}"))
}

fn parse_key_chord(keys: &[String]) -> Result<(u8, u8), String> {
    let mut modifiers = 0u8;
    let mut keycode = 0u8;
    for token in keys {
        let trimmed = token.trim();
        if let Some(bit) = parse_modifier_bit(trimmed) {
            modifiers |= bit;
        } else {
            let (m, code) = parse_named_key(trimmed)?;
            modifiers |= m;
            keycode = code;
        }
    }
    if modifiers == 0 && keycode == 0 {
        return Err("key_chord contains no valid keys".into());
    }
    Ok((modifiers, keycode))
}
