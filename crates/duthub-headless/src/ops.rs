//! Extended [`DaemonCore`] facade operations exposed to `duthubd` RPC handlers.
//!
//! Keeps hardware discovery, Flash/ADB/Media/Agent/Provider/MCP/A2A/Config
//! business logic in `duthub-headless` so `apps/duthubd` remains a thin IPC layer.

use std::net::SocketAddr;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use duthub_core::agent_access::{AgentCredential, generate_token};
use duthub_core::agent_config::{
    delete_agent_env_with_store, set_agent_env_with_store, validate_agent_id,
};
use duthub_core::backend::ProcessResult;
use duthub_core::heartbeat::{HeartbeatConfig, HeartbeatState};
use duthub_core::keys::{
    delete_mcp_token_with, delete_secret_with, get_a2a_token_with, get_secret_with,
    set_a2a_token_with, set_mcp_token_with, set_secret_with,
};
use duthub_core::lease::{LeasePhase, WriteIdentity};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, FlashConfig, HidConfig, McpConfig,
    OpenOcdConfig, RelayChannels, RelayConfig, SerialConfig, SettingsFile,
};
use duthub_core::util::lock_unpoisoned;
use duthub_device::relay_watch::{RelayProbeSample, explicit_probe_channel};
use duthub_media::{MediaStreamStatus, Source as MediaSource, parse_source};
use serde::{Deserialize, Serialize};

use crate::config::{ConfigError, ConfigKind, ConfigRevisions};
use crate::core::DaemonCore;

/// Detected capture video choices `(id, label)`, audio device labels, and raw probe text.
pub type MediaDevicesList = (Vec<(String, String)>, Vec<String>, String);
/// Supported capture resolution sizes, frame-rate strings, and preferred best mode.
pub type MediaVideoModes = duthub_media::VideoModes;

/// Discovered USB debug target (ADB or HDC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDeviceEntry {
    pub protocol: String,
    pub serial: String,
    pub state: String,
    pub model: Option<String>,
}

/// Snapshot of a DUT heartbeat config & state.
#[derive(Debug, Clone)]
pub struct HeartbeatView {
    pub config: HeartbeatConfig,
    pub state: HeartbeatState,
}

/// Snapshot of a DUT control lease status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseView {
    pub dut_id: String,
    pub phase: String,
    pub holder: Option<String>,
    pub session_name: Option<String>,
    pub manual_control: bool,
    pub occupied_secs: Option<u64>,
    pub remaining_secs: Option<u64>,
    pub generation: u64,
    pub queue_len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protected_op: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspection_op: Option<String>,
}

impl LeaseView {
    /// Convert a core [`duthub_core::lease::LeaseStatus`] snapshot into a transport-neutral view.
    #[must_use]
    pub fn from_status(s: &duthub_core::lease::LeaseStatus, manual_control: bool) -> Self {
        let phase = match s.phase {
            LeasePhase::Free => "free",
            LeasePhase::Held => "held",
            LeasePhase::Protected => "protected",
            LeasePhase::NeedsInspection => "needs_inspection",
        };
        Self {
            dut_id: s.dut_id.clone(),
            phase: phase.to_owned(),
            holder: s.holder.clone(),
            session_name: s.session_name.clone(),
            manual_control,
            occupied_secs: s.occupied_secs,
            remaining_secs: s.remaining_secs,
            generation: s.generation,
            queue_len: s.queue_len,
            protected_op: s.protected_op.clone(),
            inspection_op: s.inspection_op.clone(),
        }
    }
}

/// Outcome of probing a configured relay board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayProbeOutcome {
    pub state: &'static str,
    pub detail: String,
    pub channel_on: Option<bool>,
}

/// Result of probing an LLM provider model-list or chat completion endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProbeOutcome {
    pub ok: bool,
    pub latency_ms: u64,
    pub reply: String,
    pub models: Vec<String>,
}

impl DaemonCore {
    fn find_dut(&self, dut_id: &str) -> Result<DutConfig, String> {
        self.config()
            .duts()
            .duts
            .into_iter()
            .find(|d| d.id == dut_id)
            .ok_or_else(|| format!("DUT not found: {dut_id}"))
    }

    fn resolve_flash_preset(
        &self,
        dut_id: Option<&str>,
        preset_id: Option<&str>,
    ) -> Result<duthub_core::model::FlashToolPreset, String> {
        let settings = self.config().settings();
        if let Some(id) = preset_id {
            let trimmed = id.trim();
            if !trimmed.is_empty()
                && let Some(preset) = settings
                    .flash_tools
                    .iter()
                    .find(|p| p.id == trimmed || p.name.eq_ignore_ascii_case(trimmed))
                && !preset.executable.trim().is_empty()
            {
                return Ok(preset.clone());
            }
        }
        if let Some(dut_id) = dut_id
            && let Ok(dut) = self.find_dut(dut_id)
        {
            if let Some(pid) = dut
                .flash
                .preset_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(preset) = settings.flash_tools.iter().find(|p| p.id == pid)
                && !preset.executable.trim().is_empty()
            {
                return Ok(preset.clone());
            }
            let exe = dut.flash.executable.trim();
            if !exe.is_empty()
                && let Some(preset) = settings
                    .flash_tools
                    .iter()
                    .find(|p| p.executable.trim().eq_ignore_ascii_case(exe))
            {
                return Ok(preset.clone());
            }
        }
        settings
            .flash_tools
            .iter()
            .find(|p| !p.executable.trim().is_empty() && p.is_upgrade_tool_like())
            .or_else(|| {
                settings
                    .flash_tools
                    .iter()
                    .find(|p| !p.executable.trim().is_empty())
            })
            .cloned()
            .ok_or_else(|| "no configured flash tool preset".to_owned())
    }

    /// Enumerate live ADB and HDC devices independently of saved bindings.
    #[must_use]
    pub fn list_usb_devices(&self) -> Vec<UsbDeviceEntry> {
        let settings = self.config().settings();
        let tools_root = self.config().config_dir().join("tools");
        let adb_spec = duthub_tooldown::resolve::effective_spec_in(
            &settings.tools.adb_executable,
            "adb",
            &tools_root,
        );
        let hdc_spec = duthub_tooldown::resolve::effective_spec_in(
            &settings.tools.hdc_executable,
            "hdc",
            &tools_root,
        );
        let mut out = Vec::new();
        if let Ok(adb_devices) = duthub_adb::AdbClient::real().devices_l(&adb_spec) {
            for dev in adb_devices {
                out.push(UsbDeviceEntry {
                    protocol: "adb".to_owned(),
                    serial: dev.serial,
                    state: dev.state,
                    model: dev.model,
                });
            }
        }
        if let Ok(hdc_targets) = duthub_adb::HdcClient::real().list_targets(&hdc_spec) {
            for target in hdc_targets {
                out.push(UsbDeviceEntry {
                    protocol: "hdc".to_owned(),
                    serial: target.key,
                    state: target.state,
                    model: None,
                });
            }
        }
        out
    }

    /// Capture one PNG screenshot from the DUT's bound ADB device and return base64 PNG bytes.
    pub fn adb_screencap_b64(&self, dut_id: &str) -> Result<String, String> {
        let dut = self.find_dut(dut_id)?;
        if dut.adb.mode == "disabled" {
            return Err("USB debug is disabled for this DUT".to_owned());
        }
        if dut.adb.tool == "hdc" {
            return Err("screencap is supported for ADB devices only".to_owned());
        }
        let serial = dut.adb.serial.trim();
        if serial.is_empty() {
            return Err("DUT has no bound ADB device serial".to_owned());
        }
        let settings = self.config().settings();
        let tools_root = self.config().config_dir().join("tools");
        let adb_spec = duthub_tooldown::resolve::effective_spec_in(
            &settings.tools.adb_executable,
            "adb",
            &tools_root,
        );
        let preview = duthub_adb::AdbClient::real()
            .android_preview(&adb_spec, serial)
            .ok_or_else(|| format!("failed to capture ADB screenshot from '{serial}'"))?;
        let png = preview.capture().map_err(|err| err.to_string())?;
        Ok(BASE64.encode(&png))
    }

    /// List video & audio capture devices detected on this host.
    pub fn media_list_devices(&self) -> Result<MediaDevicesList, String> {
        let resolved = duthub_media::backend::resolved_capture_settings_in(
            &self.config().settings().tools.capture,
            Some(&self.config().config_dir().join("tools")),
        );
        let raw = duthub_media::list_devices(&resolved)?;
        let video_choices = if cfg!(windows) {
            duthub_media::parse::directshow_video_choices(&raw)
        } else {
            duthub_media::parse::detected_devices(&raw, false)
                .into_iter()
                .map(|d| (d.clone(), d))
                .collect()
        };
        let audio_devices = duthub_media::parse::detected_devices(&raw, true);
        Ok((video_choices, audio_devices, raw))
    }

    /// Query supported video resolutions, frame rates, and preferred best mode for `endpoint`.
    pub fn media_video_modes(&self, endpoint: &str) -> Result<MediaVideoModes, String> {
        let resolved = duthub_media::backend::resolved_capture_settings_in(
            &self.config().settings().tools.capture,
            Some(&self.config().config_dir().join("tools")),
        );
        duthub_media::capture::video_modes(&resolved, endpoint)
    }

    fn parse_dut_media_source(
        dut: &DutConfig,
        source: Option<&str>,
    ) -> Result<MediaSource, String> {
        if let Some(raw) = source {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return parse_source(trimmed)
                    .ok_or_else(|| format!("unknown media source '{trimmed}'"));
            }
        }
        MediaSource::sources(&dut.media)
            .find(|src| src.input(&dut.media).has_video())
            .ok_or_else(|| "no configured capture source for DUT".to_owned())
    }

    /// Start (or pin for monitor) a DUT capture stream and return its local HTTP-TS URL.
    pub fn media_start(
        &self,
        client_id: u64,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<String, String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let (result, teardown) = {
            let mut mgr = lock_unpoisoned(self.media());
            mgr.acquire_monitor(client_id, &dut, src)
        };
        drop(teardown);
        result
    }

    /// Release monitor demand and/or force-stop a DUT capture stream.
    pub fn media_stop(
        &self,
        client_id: u64,
        dut_id: &str,
        source: Option<&str>,
        force: bool,
    ) -> Result<(), String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let teardown = {
            let mut mgr = lock_unpoisoned(self.media());
            if force {
                mgr.stop_capture(dut_id, src)
            } else {
                mgr.release_monitor(client_id, dut_id, src)
            }
        };
        drop(teardown);
        Ok(())
    }

    /// Snapshot status of all active capture streams.
    #[must_use]
    pub fn media_status(&self) -> Vec<MediaStreamStatus> {
        lock_unpoisoned(self.media()).capture_statuses()
    }

    /// Poll the latest 30 fps JPEG frame for `(dut_id, source)` if `seq > after_seq`.
    pub fn media_frame_b64(
        &self,
        client_id: u64,
        dut_id: &str,
        source: Option<&str>,
        after_seq: u64,
    ) -> Result<Option<(u64, u32, u32, String)>, String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let (result, teardown) = {
            let mut mgr = lock_unpoisoned(self.media());
            mgr.latest_frame(client_id, &dut, src, after_seq)
        };
        drop(teardown);
        let frame = result?;
        Ok(frame.map(|f| (f.seq, f.width, f.height, BASE64.encode(&f.jpeg_bytes))))
    }

    /// Capture and save one PNG screenshot from `(dut_id, source)` and return its saved path.
    pub fn media_screenshot(&self, dut_id: &str, source: Option<&str>) -> Result<String, String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let task = lock_unpoisoned(self.media()).prepare_screenshot(&dut, src)?;
        let path = task()?;
        Ok(path.display().to_string())
    }

    /// Start manual recording on `(dut_id, source)` and return the output `.ts` path.
    pub fn media_record_start(&self, dut_id: &str, source: Option<&str>) -> Result<String, String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let path = lock_unpoisoned(self.media()).start_recording_manual(&dut, src)?;
        Ok(path.display().to_string())
    }

    /// Stop manual/managed recording on `(dut_id, source)`.
    pub fn media_record_stop(&self, dut_id: &str, source: Option<&str>) -> Result<(), String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        let teardown = { lock_unpoisoned(self.media()).stop_recording_manual(dut_id, src) };
        drop(teardown);
        Ok(())
    }

    /// Launch external `ffplay` preview on the daemon host for `(dut_id, source)`.
    pub fn media_preview_external(
        &self,
        dut_id: &str,
        source: Option<&str>,
    ) -> Result<String, String> {
        let dut = self.find_dut(dut_id)?;
        let src = Self::parse_dut_media_source(&dut, source)?;
        lock_unpoisoned(self.media()).open_external_preview(&dut, src)
    }

    /// Probe a configured relay board (by `board_id` or raw serial `node`) cleanly.
    #[must_use]
    pub fn relay_probe_board(
        &self,
        board_id: Option<&str>,
        node: Option<&str>,
    ) -> RelayProbeOutcome {
        let duts = self.config().duts();
        let requested_node = node.map(str::trim).filter(|text| !text.is_empty());
        let (sample, channel) = if let Some(id) =
            board_id.map(str::trim).filter(|text| !text.is_empty())
        {
            match duts.relay_boards.iter().find(|board| board.id == id) {
                Some(board) => {
                    let local = board.host.is_empty() || board.host.eq_ignore_ascii_case("local");
                    if local {
                        // Explicit tests may run before a DUT binds a channel;
                        // an unbound board falls back to CH1.
                        let channel = explicit_probe_channel(&duts.relay_boards, &duts.duts, id);
                        // The settings editor may carry an unsaved port draft;
                        // probing it reports the port the user is looking at.
                        let probe_node = requested_node.unwrap_or(&board.node);
                        (
                            self.control().probe_board_status(probe_node, channel),
                            Some(channel),
                        )
                    } else {
                        (
                            RelayProbeSample::Unsupported(format!(
                                "remote relay board '{}' cannot be probed from this daemon",
                                board.name
                            )),
                            None,
                        )
                    }
                }
                None => (
                    RelayProbeSample::Unsupported(format!("relay board not found: {id}")),
                    None,
                ),
            }
        } else if let Some(port) = requested_node {
            (self.control().probe_board_status(port, 1), Some(1))
        } else {
            (
                RelayProbeSample::Unsupported("missing boardId or node".to_owned()),
                None,
            )
        };
        match sample {
            RelayProbeSample::Answered(on) => RelayProbeOutcome {
                state: "online",
                detail: format!("channel {} answered STATUS (on={on})", channel.unwrap_or(1)),
                channel_on: Some(on),
            },
            RelayProbeSample::Silent => RelayProbeOutcome {
                state: "offline",
                detail: "relay board did not answer STATUS probe".to_owned(),
                channel_on: None,
            },
            RelayProbeSample::PortMissing(msg) => RelayProbeOutcome {
                state: "offline",
                detail: msg,
                channel_on: None,
            },
            RelayProbeSample::PortBusy(msg) => RelayProbeOutcome {
                state: "busy",
                detail: msg,
                channel_on: None,
            },
            RelayProbeSample::Gated(msg) => RelayProbeOutcome {
                state: "gated",
                detail: msg,
                channel_on: None,
            },
            RelayProbeSample::Unsupported(msg) => RelayProbeOutcome {
                state: "unsupported",
                detail: msg,
                channel_on: None,
            },
        }
    }

    /// Test a flash-tool preset safely using read-only flags.
    pub fn flash_test_preset(
        &self,
        executable: &str,
        test_args: &str,
    ) -> Result<ProcessResult, String> {
        duthub_flash::FlashTester::real()
            .run_preset_test(executable, test_args)
            .map_err(|err| err.to_string())
    }

    /// List flashable devices via the selected (or default) flash preset.
    pub fn flash_list(&self, preset_id: Option<&str>) -> Result<ProcessResult, String> {
        let preset = self.resolve_flash_preset(None, preset_id)?;
        duthub_flash::FlashTester::real()
            .list_devices_preset(&preset)
            .map_err(|err| err.to_string())
    }

    fn resolve_unique_flash_target(
        preset: &duthub_core::model::FlashToolPreset,
    ) -> Result<Option<String>, String> {
        if !preset.has_list() {
            return Ok(None);
        }
        let preflight = duthub_flash::FlashTester::real()
            .list_devices_preset(preset)
            .map_err(|err| err.to_string())?;
        let resolution = duthub_flash::resolve_flash_target(
            &preset.list_parser,
            &preflight.stdout,
            &preflight.stderr,
            None,
            None,
            None,
        );
        if resolution.ambiguous {
            let candidates: Vec<String> = resolution
                .candidates
                .iter()
                .map(|d| {
                    d.target_id
                        .as_deref()
                        .unwrap_or(d.raw_line.as_str())
                        .to_owned()
                })
                .collect();
            return Err(format!(
                "FLASH_AMBIGUOUS_DEVICE: multiple flashable devices detected ({}). Specify a target ID or disconnect extra devices.",
                candidates.join(", ")
            ));
        }
        if resolution.selected.is_none() {
            return Err(
                "FLASH_DEVICE_NOT_IN_LOADER: no flashable device detected in Loader or MaskROM mode"
                    .to_owned(),
            );
        }
        Ok(resolution.target_id)
    }

    /// Flash a firmware image (path inside DUT artifact directory or filename) to `dut_id`.
    pub fn flash_update(
        &self,
        dut_id: &str,
        image_file: &str,
        preset_id: Option<&str>,
    ) -> Result<ProcessResult, String> {
        let dut = self.find_dut(dut_id)?;
        let _gui = self
            .leases()
            .admit_queued_write(dut_id, &WriteIdentity::gui())
            .map_err(|err| err.message())?;
        let candidate = Path::new(image_file.trim());
        let verified = if candidate.is_absolute() {
            let expected_dir = self
                .artifact_root()
                .join(&dut.name)
                .canonicalize()
                .map_err(|e| e.to_string())?;
            let canon = candidate.canonicalize().map_err(|e| e.to_string())?;
            if !canon.starts_with(&expected_dir) {
                return Err("firmware image must reside inside the DUT workspace directory".into());
            }
            canon
        } else {
            duthub_core::dut_artifacts::resolve_owned_file(
                self.artifact_root(),
                &dut.id,
                &dut.name,
                image_file.trim(),
            )
            .map_err(|err| err.to_string())?
        };
        let preset = self.resolve_flash_preset(Some(dut_id), preset_id)?;
        let target_id = Self::resolve_unique_flash_target(&preset)?;
        let _ = self
            .device()
            .log_mark(dut_id, &format!("flash start {}", verified.display()));
        let res = duthub_flash::FlashTester::real()
            .upgrade_firmware_preset(&preset, &verified, target_id.as_deref())
            .map_err(|err| err.to_string())?;
        let status = if res.exit_code == Some(0) {
            "done"
        } else {
            "failed"
        };
        let _ = self.device().log_mark(dut_id, &format!("flash {status}"));
        Ok(res)
    }

    /// Reboot a connected flashing device via the configured flash preset.
    pub fn flash_reboot(
        &self,
        dut_id: &str,
        preset_id: Option<&str>,
    ) -> Result<ProcessResult, String> {
        let _gui = self
            .leases()
            .admit_queued_write(dut_id, &WriteIdentity::gui())
            .map_err(|err| err.message())?;
        let preset = self.resolve_flash_preset(Some(dut_id), preset_id)?;
        let target_id = Self::resolve_unique_flash_target(&preset)?;
        let _ = self.device().log_mark(dut_id, "flash reboot");
        duthub_flash::FlashTester::real()
            .reboot_device_preset(&preset, target_id.as_deref())
            .map_err(|err| err.to_string())
    }

    /// Snapshot heartbeat configuration and latest probe state for `dut_id`.
    #[must_use]
    pub fn heartbeat_status(&self, dut_id: &str) -> HeartbeatView {
        HeartbeatView {
            config: self.heartbeat().config(dut_id),
            state: self.heartbeat().state_or_default(dut_id),
        }
    }

    /// Trigger an immediate heartbeat scheduler evaluation cycle.
    #[must_use]
    pub fn heartbeat_probe(&self, dut_id: &str) -> HeartbeatView {
        let now = duthub_device::heartbeat::now_unix_ms();
        let mut cfg = self.heartbeat().config(dut_id);
        cfg.enabled = true;
        cfg.paused_until_unix_ms = None;
        let _ = self.heartbeat().set_config(dut_id, cfg);
        let _ = self.heartbeat().tick_at(now);
        self.heartbeat_status(dut_id)
    }

    /// Snapshot control lease status for `dut_id`.
    #[must_use]
    pub fn lease_status(&self, dut_id: &str) -> LeaseView {
        let s = self.leases().status(dut_id);
        LeaseView::from_status(&s, self.leases().manual_control())
    }

    /// Toggle global GUI Manual Control lock.
    pub fn lease_set_manual_control(&self, enabled: bool) -> Result<(), String> {
        self.leases()
            .set_manual_control(enabled)
            .map_err(|err| err.message())
    }

    /// Force GUI takeover on `dut_id`, evicting any held Agent lease.
    pub fn lease_force_takeover(&self, dut_id: &str) -> Result<LeaseView, String> {
        self.leases()
            .force_takeover(dut_id)
            .map_err(|err| err.message())?;
        Ok(self.lease_status(dut_id))
    }

    /// Generate localized `SKILL.md` content for global or DUT-specific MCP endpoint.
    #[must_use]
    pub fn mcp_export_skill(&self, dut_id: Option<&str>) -> String {
        let settings = self.config().settings();
        let lan_active = if let Some(id) = dut_id {
            settings.agent_access.lan_access
                && !self.config().duts().mcp_loopback_only_duts.contains(id)
        } else {
            settings.agent_access.lan_access && settings.agent_access.enabled
        };
        let lan_ip = lan_active.then(crate::detect_lan_ipv4).flatten();
        let port = match dut_id {
            Some(id) => settings
                .agent_access
                .listener_for_dut(id)
                .map_or(settings.agent_access.http_port, |l| l.port),
            None => settings.agent_access.http_port,
        };
        let ip = lan_ip
            .filter(|a| !a.is_loopback() && !a.is_unspecified())
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        let addr = SocketAddr::new(ip, port);
        let locale = duthub_mcp::i18n::McpLocale::from_setting(&settings.appearance.language);
        duthub_mcp::skill::skill_for_endpoint_localized(Some(addr), locale)
    }

    /// Upsert an MCP Agent credential (persisting its bearer token into `SecretStore`, never JSON).
    pub fn mcp_credential_upsert(
        &self,
        mut credential: AgentCredential,
    ) -> Result<(ConfigRevisions, String), ConfigError> {
        let plain_token = if credential.token.trim().is_empty() {
            let existing = get_secret_with(self.secrets().as_ref(), "mcp", &credential.id, "mcp")
                .ok()
                .flatten()
                .filter(|t| !t.trim().is_empty());
            existing.unwrap_or_else(generate_token)
        } else {
            credential.token.clone()
        };
        credential.token.clone_from(&plain_token);
        let cred_clone = credential.clone();
        let revisions = self.config().update_settings_internal(|settings| {
            if let Some(slot) = settings
                .agent_access
                .agents
                .iter_mut()
                .find(|c| c.id == cred_clone.id)
            {
                *slot = cred_clone;
            } else {
                settings.agent_access.agents.push(cred_clone);
            }
            true
        })?;
        let saved = self.config().settings();
        self.apply_settings_side_effects(&saved);
        self.emit_config_changed(ConfigKind::Settings, revisions);
        Ok((revisions, plain_token))
    }

    /// Rotate an MCP credential's bearer token and return the new plain token + revision.
    pub fn mcp_credential_rotate(
        &self,
        credential_id: &str,
    ) -> Result<(ConfigRevisions, String), ConfigError> {
        let new_token = generate_token();
        let tok_clone = new_token.clone();
        let mut found = false;
        let revisions = self.config().update_settings_internal(|settings| {
            if let Some(slot) = settings
                .agent_access
                .agents
                .iter_mut()
                .find(|c| c.id == credential_id)
            {
                slot.token = tok_clone;
                found = true;
                true
            } else {
                false
            }
        })?;
        if !found {
            return Err(ConfigError::NotFound(format!(
                "MCP credential not found: {credential_id}"
            )));
        }
        set_mcp_token_with(self.secrets().as_ref(), credential_id, &new_token)
            .map_err(|err| ConfigError::Io(err.to_string()))?;
        let saved = self.config().settings();
        self.apply_settings_side_effects(&saved);
        self.emit_config_changed(ConfigKind::Settings, revisions);
        Ok((revisions, new_token))
    }

    /// Delete an MCP credential and revoke its leases and `SecretStore` token.
    pub fn mcp_credential_delete(
        &self,
        credential_id: &str,
    ) -> Result<ConfigRevisions, ConfigError> {
        let revisions = self.config().update_settings_internal(|settings| {
            let before = settings.agent_access.agents.len();
            settings
                .agent_access
                .agents
                .retain(|c| c.id != credential_id);
            settings.agent_access.agents.len() != before
        })?;
        let _ = delete_mcp_token_with(self.secrets().as_ref(), credential_id);
        self.leases().revoke_credential(credential_id);
        let saved = self.config().settings();
        self.apply_settings_side_effects(&saved);
        self.emit_config_changed(ConfigKind::Settings, revisions);
        if !saved
            .agent_access
            .agents
            .iter()
            .any(|cred| saved.agent_access.is_generic_credential(cred))
        {
            let _ = self.ensure_global_mcp_credential();
            return Ok(self.config().revisions());
        }
        Ok(revisions)
    }

    /// Fetch or initialize the A2A bearer token for `dut_id` from the daemon `SecretStore`.
    pub fn a2a_get_or_create_token(&self, dut_id: &str) -> Result<String, String> {
        if let Some(existing) =
            get_a2a_token_with(self.secrets().as_ref(), dut_id).map_err(|err| err.to_string())?
            && !existing.trim().is_empty()
        {
            return Ok(existing);
        }
        let generated = generate_token();
        set_a2a_token_with(self.secrets().as_ref(), dut_id, &generated)
            .map_err(|err| err.to_string())?;
        Ok(generated)
    }

    /// Persist a newly generated A2A token for `dut_id` (caller updates live listener asynchronously).
    pub fn a2a_persist_rotated_token(&self, dut_id: &str) -> Result<String, String> {
        let next = generate_token();
        set_a2a_token_with(self.secrets().as_ref(), dut_id, &next)
            .map_err(|err| err.to_string())?;
        Ok(next)
    }

    /// Cancel an active Agent turn for `dut_id`.
    pub fn agent_cancel(&self, dut_id: &str) {
        lock_unpoisoned(self.agents()).cancel(dut_id);
    }

    /// Probe an Agent executable (`--version` & SHA-256) on the daemon host.
    pub fn agent_probe_program(
        &self,
        program: &str,
        is_goose: bool,
    ) -> Result<(String, String), String> {
        let path = Path::new(program.trim());
        let probe =
            duthub_agent::host::probe_program(path, is_goose).map_err(|err| err.to_string())?;
        Ok((probe.version.unwrap_or_default(), probe.sha256))
    }

    /// Save an Agent custom environment secret into the daemon's `SecretStore`.
    pub fn agent_env_set(&self, agent_id: &str, key: &str, value: &str) -> Result<(), String> {
        validate_agent_id(agent_id).map_err(|e| e.to_string())?;
        set_agent_env_with_store(agent_id, key, value, self.secrets().as_ref())
            .map_err(|err| err.to_string())
    }

    /// Delete an Agent custom environment secret from the daemon's `SecretStore`.
    pub fn agent_env_delete(&self, agent_id: &str, key: &str) -> Result<(), String> {
        validate_agent_id(agent_id).map_err(|e| e.to_string())?;
        delete_agent_env_with_store(agent_id, key, self.secrets().as_ref())
            .map_err(|err| err.to_string())
    }

    /// Test an LLM provider (`models` list probe or 1-turn `connection` probe).
    pub async fn provider_test(
        &self,
        provider_wire: &str,
        base_url: &str,
        model: &str,
        api_key_override: Option<&str>,
        credential_id: Option<&str>,
        mode: &str,
    ) -> Result<ProviderProbeOutcome, String> {
        let provider = duthub_core::Provider::from_setting(provider_wire)
            .ok_or_else(|| format!("unknown provider protocol '{provider_wire}'"))?;
        let api_key = if let Some(k) = api_key_override.map(str::trim).filter(|s| !s.is_empty()) {
            k.to_owned()
        } else {
            let cred_id = credential_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing API key or credentialId".to_owned())?;
            get_secret_with(self.secrets().as_ref(), "model", cred_id, "model")
                .map_err(|e| e.to_string())?
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| "no saved API key found for provider".to_owned())?
        };
        let req = duthub_agent::llm::TestRequest {
            provider,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            api_key,
            prompt: String::new(),
        };
        match mode {
            "models" => {
                let models = duthub_agent::llm::fetch_available_models(&req)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(ProviderProbeOutcome {
                    ok: true,
                    latency_ms: 0,
                    reply: String::new(),
                    models,
                })
            }
            "api" => {
                let res = duthub_agent::llm::test_model_api(&req)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(ProviderProbeOutcome {
                    ok: true,
                    latency_ms: res.latency_ms,
                    reply: res.reply,
                    models: Vec::new(),
                })
            }
            _ => {
                let res = duthub_agent::llm::test_model_connection(&req)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(ProviderProbeOutcome {
                    ok: true,
                    latency_ms: res.latency_ms,
                    reply: res.reply,
                    models: Vec::new(),
                })
            }
        }
    }

    /// Save an LLM provider API key into the daemon `SecretStore`.
    pub fn provider_key_set(&self, credential_id: &str, api_key: &str) -> Result<(), String> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return Err("API key must not be empty".to_owned());
        }
        set_secret_with(
            self.secrets().as_ref(),
            "model",
            credential_id,
            "model",
            trimmed,
        )
        .map_err(|e| e.to_string())
    }

    /// Delete an LLM provider API key from the daemon `SecretStore`.
    pub fn provider_key_delete(&self, credential_id: &str) -> Result<(), String> {
        delete_secret_with(self.secrets().as_ref(), "model", credential_id, "model")
            .map_err(|e| e.to_string())
    }

    /// Export secret-free `settings.json` JSON text (same scrubbing contract as `export_settings_atomic`).
    pub fn config_export_json(&self) -> Result<String, String> {
        let mut settings = self.config().settings();
        settings.agent_access.agents.clear();
        let mut out = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string())?;
        out.push('\n');
        Ok(out)
    }

    /// Import validated `SettingsFile` JSON text (or optional bundled `duts`), keeping existing
    /// SecretStore-backed MCP tokens intact when omitted.
    pub fn config_import_json(&self, settings_json: &str) -> Result<ConfigRevisions, ConfigError> {
        let settings: SettingsFile = serde_json::from_str(settings_json)
            .map_err(|err| ConfigError::Invalid(format!("invalid settings JSON: {err}")))?;
        self.commit_settings(settings, None)
    }

    #[must_use]
    pub fn a2a_endpoint_url(&self, dut: &DutConfig) -> String {
        let bind = dut.a2a.bind_addr.as_deref().unwrap_or("").trim();
        let is_wildcard = bind.is_empty() || bind == "0.0.0.0" || bind == "::";
        let host = if is_wildcard {
            crate::detect_lan_ipv4().map_or_else(|| "127.0.0.1".to_owned(), |ip| ip.to_string())
        } else {
            bind.to_owned()
        };
        format!("http://{host}:{}/.well-known/agent.json", dut.a2a.port)
    }

    /// Return a structured `(state_key, detail_or_endpoint)` summary for `a2a.status`.
    #[must_use]
    pub fn a2a_status_summary(&self, dut_id: &str) -> (&'static str, Option<String>) {
        match self.a2a_status(dut_id) {
            duthub_a2a::listener::A2aStatus::Disabled => ("disabled", None),
            duthub_a2a::listener::A2aStatus::Starting => ("starting", None),
            duthub_a2a::listener::A2aStatus::Running { endpoint } => ("running", Some(endpoint)),
            duthub_a2a::listener::A2aStatus::Failed { reason } => ("failed", Some(reason)),
            duthub_a2a::listener::A2aStatus::NeedsProductSignoff { reason } => {
                ("needs_product_signoff", Some(reason))
            }
            duthub_a2a::listener::A2aStatus::PortConflict => ("port_conflict", None),
        }
    }

    /// Build a synthetic `DutConfig` bound to a shared `RelayBoard` so direct board-level
    /// hold-to-test shares the exact `HoldLeaseManager` physical channel lock and cleanup.
    pub fn synthetic_dut_for_board(&self, board_id: &str) -> Result<DutConfig, String> {
        let duts = self.config().duts();
        let board = duts
            .relay_boards
            .iter()
            .find(|b| b.id == board_id)
            .cloned()
            .ok_or_else(|| format!("relay board not found: {board_id}"))?;
        Ok(DutConfig {
            id: format!("__board__{}", board.id),
            name: board.name,
            serial: SerialConfig {
                host: "local".into(),
                port: String::new(),
                baud: 115_200,
                format: "8N1".into(),
                disable_log_persistence: false,
                reference_log: None,
                reference_similarity: None,
                split_logs: false,
                highlight_agent_commands: true,
                garble_guard: true,
            },
            adb: AdbConfig::default(),
            relay: RelayConfig::UsbSerial {
                host: board.host,
                node: board.node,
                driver: board.driver,
                channels: RelayChannels::default(),
            },
            mcp: McpConfig::StreamableHttp { url: String::new() },
            a2a: DutA2aConfig::default(),
            flash: FlashConfig::default(),
            media: DutMediaConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig::default(),
        })
    }
}
