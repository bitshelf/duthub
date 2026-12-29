//! Create Connection & Connection Management UI aligned 100% with `legacy`:
//! - Non-modal resizable left split-pane (`PaneDivider::Connection`) or centered Create modal (`max_w(690px)`)
//! - Unscoped top DUT tab strip (`+` new connection tab, `×` delete confirmation Dialog)
//! - All 11 legacy accordion panels using real `gpui-kit` inputs, server-aware enumerations,
//!   active-server LAN IP MCP endpoints (`192.168.1.175`), and Windows MXC sandbox status.

use duthub_core::HeartbeatConfig;
use duthub_core::model::{
    CaptureDevice, CaptureInput, DEFAULT_AUX_CAPTURE_DESC, DEFAULT_CAMERA_CAPTURE_DESC,
    DEFAULT_HDMI_CAPTURE_DESC, DutA2aConfig, DutConfig, McpConfig, RelayConfig, SerialConfig,
};
use duthub_proto::dto::VideoModesDto;
use gpui_kit::component::Disableable;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::Button;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, TestSupportExt, Window, div, px,
};

use crate::components::{BtnVariant, btn, copy_text, field, icon_btn, subtle, toggle};
use crate::i18n;
use crate::icons::icon;
use crate::inputs::{
    Dd, FormBinding, In, MediaField, MediaSourceKey, RelayField, combobox, multiline_field,
    select_field, text_field,
};
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

use super::mcp_endpoint::{
    McpDisplayTarget, McpPickerScope, available_interfaces, build_mcp_client_snippet,
    render_mcp_target_picker, resolve_effective_target,
};
use super::{
    BAUD_OPTIONS, ConnectionPanel, NewDutDraft, alerts_panel, config_block, connection_agent_panel,
    connection_lease_action, endpoint_copy_row, relay_panel, setting_row,
};

fn conn_form_binding(scope: Option<String>) -> FormBinding<'static, Workbench> {
    FormBinding {
        scope,
        get_value: &|w, id| w.conn_input_value(id),
        set_value: |w, id, v| w.conn_input_set(id, v),
        on_focus: |w, id| match id {
            In::Port => w.conn_open_combo(Dd::Port),
            In::RelayBoardNode => w.conn_open_combo(Dd::RelayBoardPort),
            In::Baud => w.conn_open_combo(Dd::Baud),
            In::AdbSerial => w.conn_open_combo(Dd::AdbSerial),
            In::Media(f @ (MediaField::Size(_) | MediaField::Rate(_))) => {
                w.conn_open_combo(Dd::CaptureMode(f));
            }
            _ => w.form.close_dropdown(),
        },
        on_enter: |_, _, _, _, _| {},
        inputs_mut: |w| &mut w.form,
        inputs_ref: |w| &w.form,
        scope_for: |w, id| w.conn_editor_scope(id),
    }
}

impl Workbench {
    pub(crate) fn conn_editor_scope(&self, id: In) -> Option<String> {
        let server_id = self.core.target().id;
        let entity = match id {
            In::RelayBoardName | In::RelayBoardNode => self
                .duts_file
                .relay_boards
                .get(self.conn.relay_board_selected)
                .map(|b| b.id.as_str()),
            In::FlashPresetName | In::FlashPresetExe => self
                .settings
                .flash_tools
                .get(self.settings_ui.flash_preset_selected)
                .map(|pr| pr.id.as_str()),
            _ => self.selected_dut_view().map(|d| d.id.as_str()),
        };
        entity.map(|e| format!("{server_id}::{e}"))
    }

    pub(crate) fn conn_input_value(&self, id: In) -> String {
        let dut = self.selected_dut_view();
        match id {
            In::DutName => dut.map_or_default(|d| d.name.clone()),
            In::Port => dut.map_or_default(|d| d.serial.port.clone()),
            In::Baud => dut.map_or_default(|d| d.serial.baud.to_string()),
            In::AdbSerial => dut.map_or_default(|d| d.adb.serial.clone()),
            In::BootReference => dut
                .and_then(|d| d.serial.reference_log.clone())
                .unwrap_or_default(),
            In::BootSimilarity => dut.map_or_default(|d| {
                self.form
                    .boot_similarity_drafts
                    .get(&d.id)
                    .cloned()
                    .unwrap_or_else(|| {
                        d.serial
                            .reference_similarity
                            .unwrap_or(duthub_core::model::DEFAULT_BOOT_SIMILARITY)
                            .to_string()
                    })
            }),
            In::HeartbeatInterval => {
                dut.map_or_default(|d| self.conn_heartbeat_config(&d.id).interval_secs.to_string())
            }
            In::HeartbeatCommand => {
                dut.map_or_default(|d| self.conn_heartbeat_config(&d.id).command)
            }
            In::HeartbeatExpectedResponse => dut
                .and_then(|d| self.conn_heartbeat_config(&d.id).expected_response)
                .unwrap_or_default(),
            In::DutMcpPort => self.form.drafts.get(&id).cloned().unwrap_or_else(|| {
                dut.and_then(|d| {
                    self.settings
                        .agent_access
                        .listener_for_dut(&d.id)
                        .map(|l| l.port.to_string())
                })
                .unwrap_or_default()
            }),
            In::DutA2aPort => self.form.drafts.get(&id).cloned().unwrap_or_else(|| {
                dut.and_then(|d| {
                    (d.a2a.enabled || d.a2a.port != DutA2aConfig::default().port)
                        .then(|| d.a2a.port.to_string())
                })
                .unwrap_or_default()
            }),
            In::DutA2aName => self
                .form
                .drafts
                .get(&id)
                .cloned()
                .unwrap_or_else(|| dut.map_or_default(|d| d.a2a.agent_name.clone())),
            In::RelayBoardName | In::RelayBoardNode => {
                let saved = self
                    .duts_file
                    .relay_boards
                    .get(self.conn.relay_board_selected);
                let board = match (&self.conn.relay_board_draft, saved) {
                    (Some(draft), Some(s)) if draft.id == s.id => Some(draft),
                    _ => saved,
                };
                board.map_or_default(|b| {
                    if id == In::RelayBoardName {
                        b.name.clone()
                    } else {
                        b.node.clone()
                    }
                })
            }
            In::FlashPresetName | In::FlashPresetExe => {
                let saved = self
                    .settings
                    .flash_tools
                    .get(self.settings_ui.flash_preset_selected);
                let preset = match (&self.settings_ui.flash_preset_draft, saved) {
                    (Some(draft), Some(s)) if draft.id == s.id => Some(draft),
                    _ => saved,
                };
                preset.map_or_default(|pr| {
                    if id == In::FlashPresetName {
                        pr.name.clone()
                    } else {
                        pr.executable.clone()
                    }
                })
            }
            In::Media(field) => dut.map_or_default(|d| media_field_value(field, d)),
            In::Relay(field) => dut.map_or_default(|d| relay_field_value(field, d)),
            _ => self.form.drafts.get(&id).cloned().unwrap_or_default(),
        }
    }

    pub(crate) fn conn_input_set(&mut self, id: In, value: String) {
        match id {
            In::DutName => {
                if let Some(d) = self.selected_dut_mut() {
                    d.name = value;
                    self.conn.dirty = true;
                }
            }
            In::Port => {
                if let Some(d) = self.selected_dut_mut() {
                    d.serial.port = value;
                    self.conn.dirty = true;
                }
            }
            In::Baud => {
                if let Ok(b) = value.parse::<u32>()
                    && let Some(d) = self.selected_dut_mut()
                {
                    d.serial.baud = b;
                    self.conn.dirty = true;
                }
            }
            In::AdbSerial => {
                if let Some(d) = self.selected_dut_mut() {
                    d.adb.serial = value;
                    d.adb.mode = "usb".into();
                    self.conn.dirty = true;
                }
            }
            In::BootReference => {
                if let Some(d) = self.selected_dut_mut() {
                    let dut_id = d.id.clone();
                    d.serial.reference_log = (!value.trim().is_empty()).then_some(value);
                    self.form.boot_reference_edits.insert(dut_id);
                    self.conn.dirty = true;
                }
            }
            In::BootSimilarity => {
                if let Some(d) = self.selected_dut_mut() {
                    let dut_id = d.id.clone();
                    if value.trim().is_empty() {
                        d.serial.reference_similarity = None;
                    } else if let Ok(pct @ 1..=100) = value.trim().parse::<u8>() {
                        d.serial.reference_similarity = Some(pct);
                    }
                    self.form.boot_similarity_drafts.insert(dut_id, value);
                    self.conn.dirty = true;
                }
            }
            In::HeartbeatInterval | In::HeartbeatCommand | In::HeartbeatExpectedResponse => {
                if let Some(dut) = self.selected_dut_view().cloned() {
                    let base = self.conn_heartbeat_config(&dut.id);
                    let cfg = self
                        .form
                        .heartbeat_drafts
                        .entry(dut.id.clone())
                        .or_insert(base);
                    match id {
                        In::HeartbeatInterval => {
                            if let Ok(secs) = value.trim().parse::<u32>() {
                                cfg.interval_secs = secs;
                                cfg.interval_secs = cfg.normalized_interval();
                            }
                        }
                        In::HeartbeatCommand => cfg.command = value,
                        _ => cfg.expected_response = (!value.is_empty()).then_some(value),
                    }
                    self.conn.dirty = true;
                }
            }
            In::RelayBoardName | In::RelayBoardNode => {
                if let Some(saved) = self
                    .duts_file
                    .relay_boards
                    .get(self.conn.relay_board_selected)
                    .cloned()
                {
                    let draft = self.conn.relay_board_draft.get_or_insert(saved);
                    if id == In::RelayBoardName {
                        draft.name = value;
                    } else {
                        draft.node = value;
                    }
                }
            }
            In::FlashPresetName | In::FlashPresetExe => {
                if let Some(saved) = self
                    .settings
                    .flash_tools
                    .get(self.settings_ui.flash_preset_selected)
                    .cloned()
                {
                    let draft = match &mut self.settings_ui.flash_preset_draft {
                        Some(existing) if existing.id == saved.id => existing,
                        slot => slot.insert(saved),
                    };
                    if id == In::FlashPresetName {
                        draft.name = value;
                    } else {
                        draft.executable = value;
                    }
                }
            }
            In::Media(field) => {
                if let Some(d) = self.selected_dut_mut()
                    && media_field_set(field, d, value.clone())
                {
                    self.conn.dirty = true;
                    if let MediaField::Video(src) = field {
                        let trimmed = value.trim().to_owned();
                        let is_known_device = !trimmed.is_empty()
                            && self.conn.media_devices.as_ref().is_some_and(|m| {
                                m.video_choices.iter().any(|(label, endpoint)| {
                                    endpoint == &trimmed || label == &trimmed
                                })
                            });
                        if is_known_device {
                            self.apply_best_media_mode(src, &trimmed, true);
                        }
                    }
                }
            }
            In::Relay(field) => {
                if let Some(d) = self.selected_dut_mut()
                    && relay_field_set(field, d, value)
                {
                    self.conn.dirty = true;
                }
            }
            _ => {
                self.form.drafts.insert(id, value);
            }
        }
    }

    fn apply_best_media_mode(
        &mut self,
        src: MediaSourceKey,
        endpoint: &str,
        overwrite_existing: bool,
    ) {
        let trimmed = endpoint.trim();
        if trimmed.is_empty() {
            return;
        }
        let cached = self.conn.video_modes.get(trimmed).cloned().or_else(|| {
            if !self.is_live() {
                return None;
            }
            let modes = self.core.media_video_modes(trimmed).ok()?;
            self.conn
                .video_modes
                .insert(trimmed.to_owned(), modes.clone());
            Some(modes)
        });
        let Some(modes) = cached else {
            return;
        };
        let (best_size, best_rate) = best_mode_for(&modes);
        if best_size.is_none() && best_rate.is_none() {
            return;
        }
        let mut size_updated = false;
        let mut rate_updated = false;
        if let Some(dut) = self.selected_dut_mut()
            && let Some(target) = media_input_mut(dut, src)
        {
            if let Some(size) = best_size
                && (overwrite_existing || target.video_size.trim().is_empty())
            {
                target.video_size = size;
                size_updated = true;
            }
            if let Some(rate) = best_rate
                && (overwrite_existing || target.frame_rate.trim().is_empty())
            {
                target.frame_rate = rate;
                rate_updated = true;
            }
        }
        if size_updated {
            self.form.reset_field(In::Media(MediaField::Size(src)));
            self.conn.dirty = true;
        }
        if rate_updated {
            self.form.reset_field(In::Media(MediaField::Rate(src)));
            self.conn.dirty = true;
        }
    }

    pub(crate) fn conn_open_combo(&mut self, dd: Dd) {
        if !self.is_live() {
            self.form.open_dd = Some(dd.key().into());
            return;
        }
        match dd {
            Dd::Port | Dd::RelayBoardPort => {
                if let Ok(ports) = self.core.ports_list() {
                    self.ports = ports;
                }
            }
            Dd::AdbSerial => {
                if let Ok(devs) = self.core.usb_list_devices() {
                    self.conn.usb_devices = Some(devs);
                }
            }
            Dd::CaptureMode(field) => {
                if let Ok(media) = self.core.media_list_devices() {
                    self.conn.media_devices = Some(media);
                }
                if let Some(dut) = self.selected_dut_view().cloned() {
                    let source = media_source_of(field);
                    let input = media_input(&dut, source);
                    let endpoint = input.video.trim().to_owned();
                    if !endpoint.is_empty() {
                        if let Ok(modes) = self.core.media_video_modes(&endpoint) {
                            self.conn.video_modes.insert(endpoint.clone(), modes);
                        }
                        if input.video_size.trim().is_empty() || input.frame_rate.trim().is_empty()
                        {
                            self.apply_best_media_mode(source, &endpoint, false);
                        }
                    }
                }
            }
            Dd::Baud => {}
        }
        self.form.open_dd = Some(dd.key().into());
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI text field wrapper forwards id, value, placeholder, mono, palette, window, and context"
    )]
    pub(crate) fn conn_text_field(
        &mut self,
        id: In,
        value: &str,
        placeholder: &str,
        mono: bool,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::input::Input {
        let binding = conn_form_binding(self.conn_editor_scope(id));
        text_field(self, &binding, id, value, placeholder, mono, p, window, cx)
    }

    pub(crate) fn conn_multiline_field(
        &mut self,
        id: In,
        value: &str,
        placeholder: &str,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::input::Textarea {
        let binding = conn_form_binding(self.conn_editor_scope(id));
        multiline_field(self, &binding, id, value, placeholder, 3, p, window, cx)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI combobox helper passes field key, dropdown key, current value, candidates, palette, and window context"
    )]
    pub(crate) fn conn_combobox(
        &mut self,
        id: In,
        dd: Dd,
        value: &str,
        placeholder: &str,
        mono: bool,
        options: &[(String, String)],
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let binding = conn_form_binding(self.conn_editor_scope(id));
        combobox(
            self,
            &binding,
            id,
            dd,
            value,
            placeholder,
            mono,
            options,
            Self::conn_open_combo,
            p,
            window,
            cx,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI select field helper accepts option pairs, selected index, callback, palette, and context"
    )]
    pub(crate) fn conn_select_field(
        &mut self,
        key: impl Into<SharedString>,
        value: String,
        options: Vec<(String, usize)>,
        selected: Option<usize>,
        on_change: crate::inputs::SelectChangeFn<Self>,
        p: &'static Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        select_field(
            self,
            |w| &w.form,
            |w| &mut w.form,
            key,
            value,
            options,
            selected,
            on_change,
            p,
            cx,
        )
    }

    pub(crate) fn conn_heartbeat_config(&self, dut_id: &str) -> HeartbeatConfig {
        if let Some(draft) = self.form.heartbeat_drafts.get(dut_id) {
            return draft.clone();
        }
        self.duts
            .iter()
            .find(|d| d.id == dut_id)
            .map_or_default(|d| d.heartbeat.clone())
    }

    pub(crate) fn begin_new_connection(
        &mut self,
        connect_after_save: bool,
        cx: &mut Context<Self>,
    ) {
        self.release_all_holds();
        self.switcher.close();
        self.settings_overlay = None;
        self.clear_settings_search();
        let idx = self.duts.len().saturating_add(1);
        let default_port = self.ports.first().map_or_default(|p| p.port_name.clone());
        let dut = DutConfig {
            id: format!("dut-{}", uuid::Uuid::new_v4().simple()),
            name: format!("DUT-{idx}"),
            domain_id: None,
            serial: SerialConfig {
                host: "local".into(),
                port: default_port,
                baud: 115_200,
                format: "8N1".into(),
                disable_log_persistence: false,
                split_logs: false,
                reference_log: None,
                reference_similarity: None,
                highlight_agent_commands: true,
                garble_guard: true,
            },
            adb: duthub_core::model::AdbConfig::default(),
            relay: RelayConfig::Disabled,
            mcp: McpConfig::StreamableHttp {
                url: "http://127.0.0.1:0/mcp".into(),
            },
            a2a: DutA2aConfig::default(),
            flash: duthub_core::model::FlashConfig::default(),
            media: duthub_core::model::DutMediaConfig::default(),
            heartbeat: HeartbeatConfig::default(),
            openocd: duthub_core::model::OpenOcdConfig::default(),
            hid: duthub_core::model::HidConfig::default(),
        };
        self.conn.new_connection = Some(NewDutDraft {
            dut,
            connect_after_save,
        });
        self.conn.editing_new_connection = true;
        self.conn.dirty = false;
        self.conn.open = true;
        self.conn.scoped_dut_id = None;
        self.form.close_dropdown();
        self.refresh_connection_caches(cx);
    }

    pub(crate) fn select_connection(&mut self, index: usize, cx: &mut Context<Self>) {
        let previous_id = self.conn.editing_dut.as_ref().map(|d| d.id.clone());
        self.release_all_holds();
        if let Some(dut) = self.duts.get(index).cloned() {
            if let Some(prev) = previous_id
                && prev != dut.id
            {
                self.form.boot_reference_edits.remove(&prev);
                self.form.boot_similarity_drafts.remove(&prev);
                self.conn.flash_output.clear();
            }
            self.selected_dut_id = Some(dut.id.clone());
            self.conn.editing_dut = Some(dut.clone());
            self.conn.editing_new_connection = false;
            self.conn.dirty = false;
            self.form.close_dropdown();
            self.refresh_connection_runtime_info(&dut.id, cx);
        }
    }

    pub(crate) fn start_boot_learning(
        &mut self,
        dut_id: String,
        min_similarity: u8,
        cx: &mut Context<Self>,
    ) {
        if !self.is_live() {
            self.status_toast = Some(i18n::message(
                "bootLearningFailed",
                &[("error", "not connected to duthubd")],
            ));
            cx.notify();
            return;
        }
        if self.form.pending_boot_learn.is_some() {
            return;
        }
        let target_epoch = self.core.generation();
        let target_id = self.core.target().id;
        let task = match self
            .core
            .spawn_boot_learn_start(&dut_id, Some(min_similarity))
        {
            Ok(task) => task,
            Err(err) => {
                self.status_toast = Some(i18n::message(
                    "bootLearningFailed",
                    &[("error", &err.to_string())],
                ));
                cx.notify();
                return;
            }
        };
        self.form.pending_boot_learn = Some(dut_id.clone());
        self.form.boot_reference_edits.remove(&dut_id);
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = match task.await {
                Ok(Ok(done)) => Ok(done),
                Ok(Err(err)) => Err(err.to_string()),
                Err(err) => Err(format!("boot learning task failed: {err}")),
            };
            let _ = weak.update(cx, |this, cx| {
                if this.quitting
                    || this.core.generation() != target_epoch
                    || this.core.target().id != target_id
                {
                    return;
                }
                if this.form.pending_boot_learn.as_deref() == Some(dut_id.as_str()) {
                    this.form.pending_boot_learn = None;
                }
                match result {
                    Ok((path, score)) => {
                        this.refresh_config();
                        if let Some(editing) = this.conn.editing_dut.as_mut()
                            && editing.id == dut_id
                            && !this.form.boot_reference_edits.contains(&dut_id)
                        {
                            editing.serial.reference_log = Some(path.clone());
                            editing.serial.split_logs = true;
                        }
                        let score_text = format_boot_similarity_percent(score);
                        this.status_toast = Some(i18n::message(
                            "bootLearningDone",
                            &[("score", &score_text), ("path", &path)],
                        ));
                    }
                    Err(err) => {
                        this.status_toast =
                            Some(i18n::message("bootLearningFailed", &[("error", &err)]));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn save_connection(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let Some(mut dut) = self.selected_dut_view().cloned() else {
            return;
        };
        dut.serial.port = dut.serial.port.trim().to_owned();
        let previous_serial = self
            .duts
            .iter()
            .find(|d| d.id == dut.id)
            .map(|d| (d.serial.port.trim().to_owned(), d.serial.baud));
        if dut.name.trim().is_empty() {
            self.status_toast = Some("DUT name cannot be empty".to_owned());
            return;
        }
        if let Some(message) = self.relay_binding_error(&dut) {
            self.status_toast = Some(message);
            return;
        }
        if let Err(key) = parse_boot_similarity_draft(
            self.form
                .boot_similarity_drafts
                .get(&dut.id)
                .map(String::as_str),
            dut.serial.reference_similarity,
        ) {
            self.status_toast = Some(i18n::label(key).to_owned());
            cx.notify();
            return;
        }
        // Apply explicit heartbeat draft if modified
        if let Some(hb) = self.form.heartbeat_drafts.remove(&dut.id) {
            dut.heartbeat = hb;
        }
        // Apply MCP dedicated switch draft onto duts_file disabled_mcp_duts
        if let Some((ref target_id, enabled)) = self.conn.mcp_switch_draft
            && target_id == &dut.id
        {
            if enabled {
                self.duts_file.disabled_mcp_duts.remove(&dut.id);
            } else {
                self.duts_file.disabled_mcp_duts.insert(dut.id.clone());
            }
        }
        // Apply the per-DUT MCP loopback-only draft onto duts_file.
        if let Some((ref target_id, loopback_only)) = self.conn.mcp_loopback_draft
            && target_id == &dut.id
        {
            if loopback_only {
                self.duts_file.mcp_loopback_only_duts.insert(dut.id.clone());
            } else {
                self.duts_file.mcp_loopback_only_duts.remove(&dut.id);
            }
        }
        let was_new = self.conn.editing_new_connection;
        let newly_enabled_agent_tag = dut.serial.highlight_agent_commands
            && !was_new
            && self
                .duts
                .iter()
                .find(|prev| prev.id == dut.id)
                .is_some_and(|prev| !prev.serial.highlight_agent_commands);
        let connect_after = self
            .conn
            .new_connection
            .as_ref()
            .is_some_and(|d| d.connect_after_save);

        if dut.media.is_enabled() && self.is_live() {
            let media_inputs = [&mut dut.media.hdmi, &mut dut.media.camera]
                .into_iter()
                .chain(dut.media.devices.iter_mut().map(|dev| &mut dev.input));
            for input in media_inputs {
                if !input.has_video()
                    || (!input.video_size.trim().is_empty() && !input.frame_rate.trim().is_empty())
                {
                    continue;
                }
                let endpoint = input.video.trim().to_owned();
                let modes = self.conn.video_modes.get(&endpoint).cloned().or_else(|| {
                    let probed = self.core.media_video_modes(&endpoint).ok()?;
                    self.conn
                        .video_modes
                        .insert(endpoint.clone(), probed.clone());
                    Some(probed)
                });
                if let Some(modes) = modes {
                    let (best_size, best_rate) = best_mode_for(&modes);
                    if input.video_size.trim().is_empty()
                        && let Some(sz) = best_size
                    {
                        input.video_size = sz;
                    }
                    if input.frame_rate.trim().is_empty()
                        && let Some(rt) = best_rate
                    {
                        input.frame_rate = rt;
                    }
                }
            }
        }

        let was_open_before_save = self.is_dut_open(&dut.id);
        if let Err(err) = self.core.config_upsert_dut(&dut, Some(self.duts_revision)) {
            self.status_toast = Some(format!("{} {err}", i18n::label("saveFailed")));
            return;
        }
        let save_duts_flags = self.conn.mcp_switch_draft.take().is_some()
            | self.conn.mcp_loopback_draft.take().is_some();
        if save_duts_flags {
            // Sync the newly saved DUT into `self.duts_file` before writing MCP switches so
            // stale local port/baud fields never overwrite what `config_upsert_dut` just saved.
            if let Some(existing) = self.duts_file.duts.iter_mut().find(|d| d.id == dut.id) {
                existing.clone_from(&dut);
            } else {
                self.duts_file.duts.push(dut.clone());
            }
            let _ = self
                .core
                .config_save_duts(&self.duts_file, Some(self.duts_revision.saturating_add(1)));
        }
        if dut.serial.highlight_agent_commands {
            let marker = self
                .settings
                .serial
                .effective_agent_command_marker()
                .to_owned();
            let has_agent_rule = self.settings.serial.highlight_rules.iter().any(|rule| {
                duthub_core::model::PromptRule::is_builtin_agent_command_pattern(&rule.regex)
                    || rule.regex.contains(&marker)
            });
            if !has_agent_rule
                && (newly_enabled_agent_tag || !self.settings.serial.agent_rule_dismissed)
            {
                let mut next_settings = self.settings.clone();
                if next_settings.serial.highlight_rules.is_empty() {
                    next_settings.serial.highlight_rules =
                        next_settings.serial.default_highlight_rules();
                } else {
                    let rule =
                        duthub_core::model::PromptRule::default_agent_command_rule_for(&marker);
                    if let Some(pos) = next_settings
                        .serial
                        .highlight_rules
                        .iter()
                        .position(|r| r.regex == duthub_core::model::PromptRule::SUFFIX_PATTERN)
                    {
                        next_settings.serial.highlight_rules.insert(pos, rule);
                    } else {
                        next_settings.serial.highlight_rules.push(rule);
                    }
                }
                next_settings.serial.agent_rule_dismissed = false;
                self.compiled_highlight_rules =
                    crate::highlight::compile_prompt_rules(&next_settings.serial.highlight_rules);
                self.persist_settings(next_settings);
            }
        }

        if was_new {
            self.conn.new_connection = None;
            self.conn.editing_new_connection = false;
            self.conn.open = false;
        } else {
            self.conn.editing_dut = None;
        }
        self.conn.dirty = false;
        self.form.boot_reference_edits.remove(&dut.id);
        self.form.boot_similarity_drafts.remove(&dut.id);
        self.selected_dut_id = Some(dut.id.clone());
        self.refresh_config();
        self.refresh_sessions_and_ports();
        self.refresh_mcp();
        let serial_changed = !was_new
            && previous_serial
                .as_ref()
                .is_none_or(|(prev_port, prev_baud)| {
                    let port_changed = if cfg!(windows) {
                        !prev_port.eq_ignore_ascii_case(&dut.serial.port)
                    } else {
                        prev_port != &dut.serial.port
                    };
                    port_changed || *prev_baud != dut.serial.baud
                });
        if serial_changed && self.open_tabs.contains(&dut.id) {
            if !was_open_before_save && !self.is_dut_open(&dut.id) && !dut.serial.port.is_empty() {
                self.open_session_for(&dut.id);
            } else if self.is_dut_open(&dut.id) {
                if let Some(buf) = self.terminals.get_mut(&dut.id) {
                    buf.disconnected_reason = None;
                }
                self.refresh_screen_for(&dut.id);
            }
        }
        self.refresh_connection_runtime_info(&dut.id, cx);
        self.status_toast = Some(format!("Saved DUT {}", dut.name));
        if was_new && connect_after {
            self.open_dut_tab(&dut.id, true);
        }
        cx.notify();
    }

    /// Validate the relay binding before persisting a DUT.
    ///
    /// Mirrors legacy `validate_bindings`: the selected board must exist, have
    /// a serial node, keep every assigned channel in range, and not reuse a
    /// DUT serial port.
    fn relay_binding_error(&self, dut: &DutConfig) -> Option<String> {
        let RelayConfig::UsbBoard { board_id, channels } = &dut.relay else {
            return None;
        };
        let Some(board) = self
            .duts_file
            .relay_boards
            .iter()
            .find(|board| board.id == *board_id)
        else {
            return Some(i18n::message(
                "relayBoardMissingForDut",
                &[("name", dut.name.as_str())],
            ));
        };
        if board.node.trim().is_empty() {
            return Some(i18n::label("relayNameAndPort").to_owned());
        }
        if let Some(channel) = channels
            .assigned()
            .find(|channel| *channel == 0 || *channel > board.channel_count)
        {
            let channel = channel.to_string();
            return Some(i18n::message(
                "relayChannelOutOfRange",
                &[("name", dut.name.as_str()), ("channel", channel.as_str())],
            ));
        }
        if std::iter::once(dut)
            .chain(self.duts.iter().filter(|other| other.id != dut.id))
            .any(|other| other.serial.port.eq_ignore_ascii_case(&board.node))
        {
            return Some(i18n::message(
                "relayPortOccupied",
                &[("node", board.node.as_str())],
            ));
        }
        None
    }
}

/// Render either Create Connection (centered, `max_w(690)`) or Connection Management split pane.
pub fn render_connection(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
    scoped: bool,
) -> AnyElement {
    let mut page = div()
        .flex()
        .flex_col()
        .min_h_0()
        .max_w(px(980.0))
        .mx_auto()
        .w_full()
        .px(px(12.))
        .pb(px(16.));

    if !scoped {
        let mut tabs = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(3.))
            .min_h(px(40.))
            .mt(px(10.))
            .border_b_1()
            .border_color(p.border);

        for index in 0..w.duts.len() {
            let dut = &w.duts[index];
            let name = dut.name.clone();
            let id = dut.id.clone();
            let active = !w.conn.editing_new_connection
                && w.selected_dut_view().is_some_and(|sel| sel.id == id);
            tabs = tabs.child(
                div()
                    .id(SharedString::from(format!("dut-tab-{index}")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_connection(index, cx);
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w(px(110.))
                    .max_w(px(220.))
                    .px(px(12.))
                    .h(px(32.))
                    .rounded_t(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(if active { p.text } else { p.muted })
                    .hover(|s| s.bg(p.hover).text_color(p.text))
                    .when(active, |el| {
                        el.bg(p.surface)
                            .border_1()
                            .border_b_0()
                            .border_color(p.border)
                    })
                    .child(div().size(px(6.)).rounded_full().bg(if active {
                        p.accent
                    } else {
                        p.faint
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(name.clone())),
                    )
                    .child(
                        icon_btn(format!("delete-dut-tab-{index}"), "x", p)
                            .w(px(21.))
                            .h(px(21.))
                            .flex_none()
                            .tooltip(i18n::label("deleteConnection"))
                            .on_click(cx.listener(move |_this, _, window, cx| {
                                cx.stop_propagation();
                                Workbench::open_remove_dut_dialog(&id, &name, window, cx);
                                cx.notify();
                            })),
                    ),
            );
        }

        if let Some(draft) = &w.conn.new_connection {
            let title = draft.dut.name.trim();
            tabs = tabs.child(
                div()
                    .id("new-connection-tab")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(32.))
                    .px(px(8.))
                    .max_w(px(220.))
                    .rounded_t(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .hover(|el| el.bg(p.hover).text_color(p.text))
                    .when(w.conn.editing_new_connection, |el| {
                        el.bg(p.raised).text_color(p.text)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.conn.editing_new_connection = true;
                        cx.notify();
                    }))
                    .child(icon("plus").size(px(14.)).text_color(p.accent))
                    .child(div().min_w_0().truncate().child(SharedString::from(
                        if title.is_empty() {
                            i18n::label("createConnection")
                        } else {
                            title
                        },
                    )))
                    .child(
                        icon_btn("cancel-new-connection-tab", "x", p)
                            .flex_none()
                            .tooltip(i18n::label("cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.conn.new_connection = None;
                                this.conn.editing_new_connection = false;
                                if this.duts.is_empty() {
                                    this.conn.open = false;
                                }
                                cx.notify();
                            })),
                    ),
            );
        }

        tabs = tabs.child(
            div()
                .id("add-dut")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.begin_new_connection(false, cx);
                    cx.notify();
                }))
                .ml(px(5.))
                .size(px(28.))
                .rounded(px(7.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_color(p.muted)
                .hover(|s| s.bg(p.hover).text_color(p.text))
                .child(icon("plus").size(px(15.)).text_color(p.muted)),
        );
        page = page.child(tabs);
    }

    if w.selected_dut_view().is_none() {
        return page.into_any_element();
    }

    let creating = w.conn.editing_new_connection;
    let body_content = page.child(
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .pt(px(16.))
            .child(serial_panel(w, p, window, cx))
            .child(mcp_panel(w, p, window, cx))
            .child(adb_panel(w, p, window, cx))
            .child(relay_panel(w, p, window, cx))
            .child(flash_panel(w, p, cx))
            .when(!creating, |form| {
                form.child(connection_agent_panel(w, p, cx))
            })
            .child(heartbeat_panel(w, p, window, cx))
            .child(alerts_panel(w, p, cx))
            .child(render_capture_bindings(w, p, window, cx))
            .child(a2a_dut_panel(w, p, window, cx)),
    );

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .id(if creating {
                    "create-connection-scroll"
                } else {
                    "connection-scroll"
                })
                .min_h_0()
                .flex_1()
                .overflow_y_scroll()
                .child(body_content),
        )
        .child(
            div()
                .border_t_1()
                .border_color(p.line)
                .child(actions_row(w, p, cx)),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 1. Serial panel
// ---------------------------------------------------------------------------

fn serial_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let port_options: Vec<(String, String)> = w
        .ports
        .iter()
        .map(|pi| {
            (
                pi.port_name.clone(),
                format!(
                    "{} · {}",
                    pi.port_name,
                    pi.description.clone().unwrap_or_default()
                ),
            )
        })
        .collect();
    let port_row = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().flex_1().min_w_0().child(w.conn_combobox(
            In::Port,
            Dd::Port,
            &dut.serial.port,
            if cfg!(windows) {
                "COM3"
            } else {
                "/dev/ttyUSB0"
            },
            true,
            &port_options,
            p,
            window,
            cx,
        )))
        .child(
            icon_btn("conn-refresh-ports", "refresh", p)
                .tooltip(i18n::label("refresh"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Ok(ports) = this.core.ports_list() {
                        this.ports = ports;
                    }
                    cx.notify();
                })),
        );

    let baud_options: Vec<(String, String)> = BAUD_OPTIONS
        .iter()
        .map(|b| ((*b).to_owned(), (*b).to_owned()))
        .collect();
    let formats = ["8N1", "8E1", "8O1", "7E1"];
    let fmt_idx = formats
        .iter()
        .position(|f| *f == dut.serial.format)
        .unwrap_or(0);
    let baud_row = w.conn_combobox(
        In::Baud,
        Dd::Baud,
        &dut.serial.baud.to_string(),
        "115200",
        true,
        &baud_options,
        p,
        window,
        cx,
    );

    let two = div()
        .grid()
        .grid_cols(2)
        .gap(px(11.))
        .child(field(i18n::label("baud"), baud_row, None, p))
        .child(field(
            i18n::label("serialFormat"),
            w.conn_select_field(
                "cfg-format",
                dut.serial.format.clone(),
                formats
                    .iter()
                    .enumerate()
                    .map(|(i, f)| ((*f).to_owned(), i))
                    .collect(),
                Some(fmt_idx),
                std::sync::Arc::new(|this, value, _, cx| {
                    let f = ["8N1", "8E1", "8O1", "7E1"][value];
                    if let Some(d) = this.selected_dut_mut() {
                        f.clone_into(&mut d.serial.format);
                        this.conn.dirty = true;
                    }
                    cx.notify();
                }),
                p,
                cx,
            ),
            None,
            p,
        ));

    let save_logs = !dut.serial.disable_log_persistence;
    let split_enabled = save_logs && dut.serial.split_logs;
    let mut log_section = div()
        .mt(px(10.))
        .pt(px(10.))
        .border_t_1()
        .border_color(p.line)
        .flex()
        .flex_col()
        .gap(px(6.))
        .child(setting_row(
            i18n::label("saveSerialLogs"),
            "",
            toggle("opt-save-serial-logs", save_logs, p).on_click(cx.listener(
                |this, checked: &bool, _, cx| {
                    if let Some(d) = this.selected_dut_mut() {
                        d.serial.disable_log_persistence = !*checked;
                        if !*checked {
                            d.serial.split_logs = false;
                        }
                        this.conn.dirty = true;
                    }
                    cx.notify();
                },
            )),
            p,
        ))
        .when(save_logs, |el| {
            el.child(setting_row(
                i18n::label("splitSerialLogs"),
                "",
                toggle("opt-split-serial-logs", split_enabled, p).on_click(cx.listener(
                    |this, checked: &bool, _, cx| {
                        if let Some(d) = this.selected_dut_mut()
                            && !d.serial.disable_log_persistence
                        {
                            d.serial.split_logs = *checked;
                            this.conn.dirty = true;
                        }
                        cx.notify();
                    },
                )),
                p,
            ))
        })
        .child(setting_row(
            i18n::label("highlightAgentCommands"),
            i18n::label("highlightAgentCommandsHint"),
            toggle(
                "opt-highlight-agent-commands",
                dut.serial.highlight_agent_commands,
                p,
            )
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                if let Some(d) = this.selected_dut_mut() {
                    d.serial.highlight_agent_commands = *checked;
                    this.conn.dirty = true;
                }
                cx.notify();
            })),
            p,
        ));

    if split_enabled {
        let ref_val = w.conn_input_value(In::BootReference);
        let sim_val = w.conn_input_value(In::BootSimilarity);
        let default_sim = duthub_core::model::DEFAULT_BOOT_SIMILARITY.to_string();
        let ref_input = w.conn_text_field(In::BootReference, &ref_val, "", true, p, window, cx);
        let sim_input = w.conn_text_field(
            In::BootSimilarity,
            &sim_val,
            &default_sim,
            true,
            p,
            window,
            cx,
        );
        let learn_dut = dut.id.clone();
        let recorded_sim = dut.serial.reference_similarity;
        let is_learning_this = w.form.pending_boot_learn.as_deref() == Some(dut.id.as_str());
        let is_learning_any = w.form.pending_boot_learn.is_some();
        let button_label = if is_learning_this {
            i18n::label("bootLearningRunning")
        } else {
            i18n::label("bootLearningStart")
        };
        let has_reboot_relay = match &dut.relay {
            RelayConfig::Disabled => false,
            RelayConfig::UsbSerial { channels, .. } | RelayConfig::UsbBoard { channels, .. } => {
                channels.power.is_some() || channels.reset.is_some()
            }
            RelayConfig::SnmpPdu { .. } => true,
        };
        let serial_open = w.has_open_session(&dut.id);

        log_section = log_section
            .child(field(i18n::label("bootReferencePath"), ref_input, None, p))
            .child(setting_row(
                i18n::label("bootMinimumSimilarity"),
                "",
                div().w(px(82.)).child(sim_input),
                p,
            ))
            .when(!w.conn.editing_new_connection, |el| {
                el.child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            btn("boot-learning-start", button_label, BtnVariant::Normal, p)
                                .disabled(
                                    is_learning_any
                                        || !w.is_live()
                                        || !has_reboot_relay
                                        || !serial_open,
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !this.is_live()
                                        || this.form.pending_boot_learn.is_some()
                                        || !has_reboot_relay
                                        || !serial_open
                                    {
                                        return;
                                    }
                                    if this.relay_binding_unsaved(&learn_dut) {
                                        this.status_toast =
                                            Some(i18n::label("relaySaveBeforeTest").to_owned());
                                        cx.notify();
                                        return;
                                    }
                                    let learn_sim = match parse_boot_similarity_draft(
                                        this.form
                                            .boot_similarity_drafts
                                            .get(&learn_dut)
                                            .map(String::as_str),
                                        recorded_sim,
                                    ) {
                                        Ok(sim) => sim,
                                        Err(key) => {
                                            this.status_toast = Some(i18n::label(key).to_owned());
                                            cx.notify();
                                            return;
                                        }
                                    };
                                    open_boot_learning_confirm_dialog(
                                        learn_dut.clone(),
                                        learn_sim,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .when(!has_reboot_relay, |col| {
                            col.child(subtle(i18n::label("bootLearningRequiresRelay"), p))
                        })
                        .when(has_reboot_relay && !serial_open, |col| {
                            col.child(subtle(i18n::label("bootLearningRequiresSerial"), p))
                        }),
                )
            });
    }

    let body = div()
        .child(field(i18n::label("portManual"), port_row, None, p))
        .child(two)
        .child(log_section);
    ConnectionPanel::new("serialBinding", "terminal", i18n::label("serialBinding")).render(
        w,
        Some(body),
        p,
        cx,
    )
}

// ---------------------------------------------------------------------------
// 2. MCP Service panel (loopback toggle + regenerate port/token + .mcp.json)
// ---------------------------------------------------------------------------

fn dut_domain_section(
    w: &mut Workbench,
    dut: &DutConfig,
    saved: bool,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let root_id = duthub_core::domain::ROOT_DOMAIN_ID;
    let isolated_id = duthub_core::domain::ISOLATED_DOMAIN_ID;
    let domain_dut_id = dut.id.clone();
    let current_domain_id = dut.domain_id.clone().unwrap_or_else(|| root_id.to_owned());
    let domain_candidates: Vec<(String, String)> = if w.settings_ui.domains_cache.is_empty() {
        vec![
            (root_id.to_owned(), i18n::label("rootDomainName").to_owned()),
            (
                isolated_id.to_owned(),
                i18n::label("isolatedDomainName").to_owned(),
            ),
        ]
    } else {
        w.settings_ui
            .domains_cache
            .iter()
            .map(|d| {
                let label = if d.is_root {
                    i18n::label("rootDomainName").to_owned()
                } else if d.is_isolated {
                    i18n::label("isolatedDomainName").to_owned()
                } else {
                    d.path.clone()
                };
                (d.id.clone(), label)
            })
            .collect()
    };
    let domain_ids: Vec<String> = domain_candidates.iter().map(|(id, _)| id.clone()).collect();
    let domain_opts: Vec<(String, usize)> = domain_candidates
        .iter()
        .enumerate()
        .map(|(i, (_, label))| (label.clone(), i))
        .collect();
    let selected_domain_idx = domain_ids.iter().position(|id| *id == current_domain_id);
    let selected_domain_label = selected_domain_idx
        .and_then(|i| domain_candidates.get(i))
        .map_or_else(
            || i18n::label("rootDomainName").to_owned(),
            |(_, label)| label.clone(),
        );
    let domain_select = w.conn_select_field(
        "dut-domain-select",
        selected_domain_label,
        domain_opts,
        selected_domain_idx,
        std::sync::Arc::new(move |this, idx, _, cx| {
            if let Some(chosen) = domain_ids.get(idx) {
                let target = (chosen != root_id).then_some(chosen.as_str());
                if saved {
                    if let Err(err) = this.core.domain_assign_dut(
                        &domain_dut_id,
                        target,
                        Some(this.duts_revision),
                    ) {
                        this.status_toast = Some(i18n::message(
                            "domainOpFailed",
                            &[("error", &err.to_string())],
                        ));
                    } else {
                        this.refresh_config();
                        this.spawn_refresh_domains(cx);
                        this.status_toast = Some(i18n::label("dutDomainAssigned").to_owned());
                    }
                } else if let Some(d) = this.selected_dut_mut() {
                    d.domain_id = target.map(str::to_owned);
                    this.conn.dirty = true;
                }
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let manage_dom_id = current_domain_id.clone();
    let quick_open = w.conn.quick_domain_creating;
    let mut section = div().flex().flex_col().gap(px(6.)).child(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(p.muted)
                    .flex_shrink_0()
                    .child(i18n::label("dutJoinDomain")),
            )
            .child(div().flex_1().min_w_0().child(domain_select))
            .child(
                btn(
                    "dut-domain-quick-create",
                    i18n::label("dutDomainQuickCreate"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.conn.quick_domain_creating = !this.conn.quick_domain_creating;
                    if this.conn.quick_domain_creating {
                        this.form.drafts.remove(&In::QuickDomainName);
                        this.form.reset_field(In::QuickDomainName);
                    }
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "dut-domain-manage",
                    i18n::label("dutDomainManage"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_settings_page(crate::settings_overlay::SettingsPage::Domains);
                    this.select_domain(&manage_dom_id, cx);
                    this.spawn_refresh_domains(cx);
                    cx.notify();
                })),
            ),
    );

    if quick_open {
        let quick_name_val = w.conn_input_value(In::QuickDomainName);
        let quick_input = w.conn_text_field(
            In::QuickDomainName,
            &quick_name_val,
            i18n::label("dutDomainQuickCreatePlaceholder"),
            false,
            p,
            window,
            cx,
        );
        let assign_dut_id = dut.id.clone();
        section = section.child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(quick_input))
                .child(
                    btn(
                        "dut-domain-quick-confirm",
                        i18n::label("save"),
                        BtnVariant::TinyPrimary,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let name = this.conn_input_value(In::QuickDomainName).trim().to_owned();
                        if name.is_empty() {
                            this.status_toast = Some(i18n::label("domainNameEmpty").to_owned());
                            cx.notify();
                            return;
                        }
                        let draft = duthub_core::domain::DutDomain {
                            id: String::new(),
                            name,
                            parent_id: None,
                            description: String::new(),
                            allowed_actions: None,
                        };
                        match this.core.domain_upsert(&draft, Some(this.duts_revision)) {
                            Ok(created) => {
                                this.refresh_config();
                                if saved {
                                    if let Err(err) = this.core.domain_assign_dut(
                                        &assign_dut_id,
                                        Some(&created.id),
                                        Some(this.duts_revision),
                                    ) {
                                        this.status_toast = Some(i18n::message(
                                            "domainOpFailed",
                                            &[("error", &err.to_string())],
                                        ));
                                    } else {
                                        this.refresh_config();
                                        this.status_toast =
                                            Some(i18n::label("dutDomainAssigned").to_owned());
                                    }
                                } else if let Some(d) = this.selected_dut_mut() {
                                    d.domain_id = Some(created.id.clone());
                                    this.conn.dirty = true;
                                }
                                this.conn.quick_domain_creating = false;
                                this.form.drafts.remove(&In::QuickDomainName);
                                this.form.reset_field(In::QuickDomainName);
                                this.spawn_refresh_domains(cx);
                            }
                            Err(err) => {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        }
                        cx.notify();
                    })),
                )
                .child(
                    btn(
                        "dut-domain-quick-cancel",
                        i18n::label("cancel"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.conn.quick_domain_creating = false;
                        this.form.drafts.remove(&In::QuickDomainName);
                        this.form.reset_field(In::QuickDomainName);
                        cx.notify();
                    })),
                ),
        );
    }

    if current_domain_id == isolated_id {
        section = section.child(
            div()
                .id("dut-domain-isolated-hint")
                .test_support()
                .child(subtle(i18n::label("dutDomainIsolatedHint"), p).text_color(p.warn)),
        );
    } else if let Some(url) = w
        .settings_ui
        .domains_cache
        .iter()
        .find(|d| d.id == current_domain_id)
        .and_then(|d| d.mcp.url.as_ref())
    {
        section = section.child(
            div()
                .font_family(MONO_FONT)
                .text_size(px(10.5))
                .text_color(p.muted)
                .truncate()
                .child(url.clone()),
        );
    }

    section
}

fn mcp_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    if !w.settings_ui.domains_loaded && !w.settings_ui.domains_loading {
        w.spawn_refresh_domains(cx);
    }
    let saved = !w.conn.editing_new_connection;
    let enabled = w
        .conn
        .mcp_switch_draft
        .as_ref()
        .filter(|(id, _)| id == &dut.id)
        .map_or(
            !w.duts_file.disabled_mcp_duts.contains(&dut.id),
            |(_, on)| *on,
        );
    let target = dut.id.clone();
    let header = ConnectionPanel::new("mcpServiceTitle", "link", i18n::label("mcpServiceTitle"))
        .control(toggle("dut-mcp-toggle", enabled, p).on_click(cx.listener(
            move |this, checked, _, cx| {
                this.conn.mcp_switch_draft = Some((target.clone(), *checked));
                this.conn.dirty = true;
                cx.notify();
            },
        )));

    let domain_section = dut_domain_section(w, &dut, saved, p, window, cx);
    let mut body = div().flex().flex_col().gap(px(6.)).child(domain_section);

    if !enabled {
        return header.render(w, Some(body), p, cx);
    }

    body = body.child(
        div()
            .border_t_1()
            .border_color(p.line)
            .mt(px(4.))
            .pt(px(6.)),
    );

    if saved {
        // The daemon provisions the dedicated credential on demand and is the
        // only source of the plaintext token (`config.get` redacts it).
        let export = w.ensure_dut_mcp_export_cached(&dut.id);
        let listener = w
            .mcp_status
            .as_ref()
            .and_then(|s| {
                s.listeners
                    .iter()
                    .find(|l| l.dut_id.as_deref() == Some(dut.id.as_str()))
            })
            .cloned();
        let dedicated_port = w
            .settings
            .agent_access
            .listener_for_dut(&dut.id)
            .map(|l| l.port)
            .filter(|port| *port > 0)
            .or_else(|| listener.as_ref().map(|l| l.port).filter(|port| *port > 0));

        if let Some(l) = &listener
            && let Some(err) = &l.error
        {
            body = body.child(
                subtle(
                    &i18n::message(
                        "mcpBindFailure",
                        &[("port", &l.port.to_string()), ("reason", err)],
                    ),
                    p,
                )
                .text_color(p.red),
            );
        }

        // Per-DUT MCP access: allow LAN by default, opt into loopback only.
        let loopback_only = w.dut_mcp_loopback_only(&dut.id);
        let loopback_dut = dut.id.clone();
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(subtle(i18n::label("mcpLoopbackOnly"), p))
                .child(div().ml_auto().child(
                    toggle("dut-mcp-loopback-toggle", loopback_only, p).on_click(cx.listener(
                        move |this, checked, _, cx| {
                            this.conn.mcp_loopback_draft = Some((loopback_dut.clone(), *checked));
                            this.conn.dirty = true;
                            cx.notify();
                        },
                    )),
                )),
        );

        let effective_port = dedicated_port.unwrap_or_else(|| {
            w.mcp_status
                .as_ref()
                .map_or(w.settings.agent_access.http_port, |s| s.main_port)
        });
        let lan_enabled = w.settings.agent_access.lan_access;
        let network_enabled = lan_enabled && !loopback_only;
        let interfaces = available_interfaces(w);
        let remote_target = w.core.target();
        let is_remote = remote_target.address.is_some();
        let effective_target = resolve_effective_target(
            w.conn.dut_mcp_targets.get(&dut.id),
            network_enabled,
            is_remote,
            remote_target.address.as_deref(),
            &interfaces,
        );
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(subtle(i18n::label("mcpAccessTarget"), p))
                .child(render_mcp_target_picker(
                    w,
                    "dut-mcp-ip-picker",
                    McpPickerScope::Dut(&dut.id),
                    &effective_target,
                    effective_port,
                    network_enabled,
                    &interfaces,
                    p,
                    cx,
                )),
        );
        if network_enabled && interfaces.is_empty() {
            body = body.child(subtle(i18n::label("mcpLanNoIp"), p));
        }

        let token = export
            .as_ref()
            .map(|e| e.token.clone())
            .filter(|tok| !tok.trim().is_empty());
        let regen_port_dut_id = dut.id.clone();
        let regen_dut_id = dut.id.clone();
        let expanded = w.conn.expanded_mcp_config.as_deref() == Some(dut.id.as_str());
        let toggle_dut = dut.id.clone();
        let mut token_area = div().flex().flex_col().gap(px(4.)).py(px(2.));
        if token.is_none() && !matches!(effective_target, McpDisplayTarget::Stdio) {
            token_area = token_area.child(
                div()
                    .text_size(px(11.))
                    .text_color(p.warn)
                    .child(SharedString::from(i18n::label("mcpCredentialMissing"))),
            );
        }

        let token_actions = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .justify_end()
            .child(
                btn(
                    "dut-mcp-regen-port",
                    i18n::label("mcpPort"),
                    BtnVariant::Tiny,
                    p,
                )
                .tooltip(i18n::label("mcpRegeneratePort"))
                .child(
                    crate::icons::kit_icon("refresh")
                        .size(px(13.))
                        .text_color(p.muted),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.regenerate_dut_mcp_port(&regen_port_dut_id);
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "dut-mcp-regen-token",
                    i18n::label("mcpRegenerateToken"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.regenerate_dut_mcp_token(&regen_dut_id);
                    cx.notify();
                })),
            )
            .child(
                btn("dut-mcp-config-toggle", ".mcp.json", BtnVariant::Tiny, p)
                    .child(
                        crate::icons::kit_icon(if expanded {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        })
                        .size(px(14.))
                        .text_color(p.muted),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.conn.expanded_mcp_config = (!expanded).then(|| toggle_dut.clone());
                        cx.notify();
                    })),
            );
        token_area = token_area.child(token_actions);
        body = body.child(token_area);

        if expanded {
            let tok = token.clone().unwrap_or_default();
            let (stdio_cmd, stdio_cfg_dir) = w.resolved_stdio_command();
            let config_text = build_mcp_client_snippet(
                McpPickerScope::Dut(&dut.id),
                &effective_target,
                effective_port,
                &tok,
                &stdio_cmd,
                stdio_cfg_dir.as_deref(),
            );
            body = body.child(config_block(
                "dut-mcp-config",
                None,
                &config_text,
                i18n::label("mcpCopyConfig"),
                i18n::label("mcpConfigCopied"),
                p,
                cx,
            ));
        }
    } else {
        body = body.child(subtle(i18n::label("mcpSaveConnectionForPort"), p));
    }

    header.render(w, Some(body), p, cx)
}

// ---------------------------------------------------------------------------
// 3. USB Debug panel (live ADB/HDC enumeration separate from saved binding)
// ---------------------------------------------------------------------------

fn adb_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let hdc = dut.adb.tool.eq_ignore_ascii_case("hdc");
    let enabled = !dut.adb.mode.eq_ignore_ascii_case("disabled");
    let current_tool = if hdc { "hdc" } else { "adb" };
    let header = ConnectionPanel::new("usbDebug", "usb", i18n::label("usbDebug")).control(
        toggle("dut-usb-debug-toggle", enabled, p).on_click(cx.listener(
            move |this, checked: &bool, _, cx| {
                if let Some(d) = this.selected_dut_mut() {
                    if *checked {
                        d.adb.mode = if d.adb.serial.trim().is_empty() {
                            "auto".into()
                        } else {
                            "usb".into()
                        };
                        d.adb.tool = current_tool.into();
                    } else {
                        d.adb.mode = "disabled".into();
                    }
                    this.conn.dirty = true;
                }
                this.form.close_dropdown();
                cx.notify();
            },
        )),
    );
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let selected = usize::from(hdc);
    let proto_select = w.conn_select_field(
        "usb-debug-tool",
        ["ADB", "HDC"][selected].into(),
        vec![("ADB".into(), 0), ("HDC".into(), 1)],
        Some(selected),
        std::sync::Arc::new(|this, idx, _, cx| {
            let tool = ["adb", "hdc"][idx];
            if let Some(d) = this.selected_dut_mut() {
                d.adb.tool = tool.into();
                this.conn.dirty = true;
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let options: Vec<(String, String)> = w
        .conn
        .usb_devices
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|d| d.protocol.eq_ignore_ascii_case(current_tool))
        .map(|d| {
            let label = d.model.as_deref().map_or_else(
                || format!("{} ({})", d.serial, d.state),
                |m| format!("{} · {m} ({})", d.serial, d.state),
            );
            (d.serial.clone(), label)
        })
        .collect();
    let bound = dut.adb.serial.trim();
    let status_text = match w.conn.usb_devices.as_deref() {
        None => i18n::label("detectingDevices").to_owned(),
        Some(_) if bound.is_empty() => i18n::label("noUsbBinding").to_owned(),
        Some(devs)
            if devs
                .iter()
                .any(|d| d.protocol.eq_ignore_ascii_case(current_tool) && d.serial == bound) =>
        {
            i18n::label("usbBindingDetected").to_owned()
        }
        Some(_) => i18n::label("usbBindingDisconnected").to_owned(),
    };

    let serial_row = div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().flex_1().min_w_0().child(w.conn_combobox(
            In::AdbSerial,
            Dd::AdbSerial,
            &dut.adb.serial,
            i18n::label("selectOrEnterADeviceId"),
            true,
            &options,
            p,
            window,
            cx,
        )))
        .child(
            icon_btn("usb-refresh-devs", "refresh", p)
                .tooltip(i18n::label("refresh"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Ok(devs) = this.core.usb_list_devices() {
                        this.conn.usb_devices = Some(devs);
                    }
                    cx.notify();
                })),
        );

    let body = div()
        .child(field("ADB / HDC", proto_select, None, p))
        .child(field("Serial / ID", serial_row, Some(&status_text), p));
    header.render(w, Some(body), p, cx)
}

// ---------------------------------------------------------------------------
// 5. Flash Tool panel
// ---------------------------------------------------------------------------

fn flash_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let presets = &w.settings.flash_tools;
    let enabled = !dut.flash.executable.trim().is_empty() || dut.flash.preset_id.is_some();
    let first_id = presets.first().map(|pr| pr.id.clone());
    let first_exe = presets.first().map(|pr| pr.executable.clone());
    let header = ConnectionPanel::new("flashTitle", "hard-drive", i18n::label("flashTitle"))
        .control(
            toggle("dut-flash-toggle", enabled, p)
                .disabled(!enabled && first_id.is_none())
                .on_click(cx.listener(move |this, checked, _, cx| {
                    if let Some(d) = this.selected_dut_mut() {
                        if *checked {
                            d.flash.preset_id.clone_from(&first_id);
                            if let Some(exe) = &first_exe {
                                d.flash.executable.clone_from(exe);
                            }
                        } else {
                            d.flash.preset_id = None;
                            d.flash.executable.clear();
                        }
                        this.conn.dirty = true;
                    }
                    cx.notify();
                })),
        );
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let selected = dut
        .flash
        .preset_id
        .as_deref()
        .and_then(|id| presets.iter().position(|pr| pr.id == id))
        .or_else(|| {
            let exe = dut.flash.executable.trim();
            (!exe.is_empty()).then(|| {
                presets
                    .iter()
                    .position(|pr| pr.executable.trim().eq_ignore_ascii_case(exe))
            })?
        });
    let selected_preset = selected.map(|i| &presets[i]);
    let label = selected_preset.map_or_else(|| dut.flash.executable.clone(), |pr| pr.name.clone());
    let options: Vec<(String, usize)> = presets
        .iter()
        .enumerate()
        .map(|(i, pr)| (pr.name.clone(), i))
        .collect();
    let selected_action = selected_preset
        .filter(|pr| !pr.executable.trim().is_empty())
        .map(|pr| (pr.driver, pr.executable.clone(), pr.id.clone()));
    let preset_copies: Vec<(String, String)> = presets
        .iter()
        .map(|pr| (pr.id.clone(), pr.executable.clone()))
        .collect();
    let select = w.conn_select_field(
        "dut-flash-preset",
        label,
        options,
        selected,
        std::sync::Arc::new(move |this, idx, _, cx| {
            if let Some((pid, exe)) = preset_copies.get(idx)
                && let Some(d) = this.selected_dut_mut()
            {
                d.flash.preset_id = Some(pid.clone());
                d.flash.executable.clone_from(exe);
                this.conn.dirty = true;
            }
            cx.notify();
        }),
        p,
        cx,
    );

    let mut body = div().flex().flex_col().gap(px(8.)).child(field(
        i18n::label("chooseFlashTool"),
        select,
        None,
        p,
    ));

    if let Some((driver, exe, pid)) = selected_action {
        let actions = div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .child(
                btn(
                    "flash-test-btn",
                    i18n::label("testAction"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    match this.core.flash_test_preset(driver, &exe) {
                        Ok(res) => {
                            this.conn.flash_output = if res.stdout.trim().is_empty() {
                                res.stderr
                            } else {
                                res.stdout
                            };
                        }
                        Err(err) => this.conn.flash_output = err.to_string(),
                    }
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "flash-list-btn",
                    i18n::label("flashListAction"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    match this.core.flash_list(Some(&pid)) {
                        Ok(res) => {
                            this.conn.flash_output = if res.stdout.trim().is_empty() {
                                res.stderr
                            } else {
                                res.stdout
                            };
                        }
                        Err(err) => this.conn.flash_output = err.to_string(),
                    }
                    cx.notify();
                })),
            );
        body = body.child(actions);
    }

    if !w.conn.flash_output.trim().is_empty() {
        body = body.child(
            div()
                .p(px(8.))
                .rounded(px(6.))
                .bg(p.term)
                .text_size(px(11.))
                .font_family(MONO_FONT)
                .text_color(p.muted)
                .child(SharedString::from(w.conn.flash_output.clone())),
        );
    }

    header.render(w, Some(body), p, cx)
}

// ---------------------------------------------------------------------------
// 7. Session Heartbeat panel (explicit-save draft + probe)
// ---------------------------------------------------------------------------

fn heartbeat_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let cfg = w.conn_heartbeat_config(&dut.id);
    let enabled = cfg.enabled;
    let toggle_dut = dut.id.clone();
    let header = ConnectionPanel::new(
        "sessionHeartbeat",
        "activity",
        i18n::label("sessionHeartbeat"),
    )
    .control(toggle("hb-enable", enabled, p).on_click(cx.listener(
        move |this, checked: &bool, _, cx| {
            let mut next = this.conn_heartbeat_config(&toggle_dut);
            next.enabled = *checked;
            this.form.heartbeat_drafts.insert(toggle_dut.clone(), next);
            this.conn.dirty = true;
            cx.notify();
        },
    )));
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let interval_val = w.conn_input_value(In::HeartbeatInterval);
    let cmd_field = w.conn_multiline_field(
        In::HeartbeatCommand,
        &cfg.command,
        "uname -a\nuptime",
        p,
        window,
        cx,
    );
    let interval_field = w.conn_text_field(
        In::HeartbeatInterval,
        &interval_val,
        "30",
        false,
        p,
        window,
        cx,
    );
    let expected_field = w.conn_text_field(
        In::HeartbeatExpectedResponse,
        cfg.expected_response.as_deref().unwrap_or_default(),
        "Linux",
        true,
        p,
        window,
        cx,
    );

    let probe_dut = dut.id.clone();
    let (status_text, status_color) = w.conn.heartbeat_cache.get(&dut.id).map_or_else(
        || (i18n::label("heartbeatDisabled").to_owned(), p.faint),
        |st| {
            let color = match st.status.as_str() {
                "ok" => p.prompt,
                "lost" | "error" => p.red,
                _ => p.muted,
            };
            let detail = st.detail.clone().unwrap_or_else(|| st.status.clone());
            (detail, color)
        },
    );

    let body = div()
        .child(field(
            i18n::label("heartbeatCommand"),
            cmd_field,
            Some(i18n::label("heartbeatCommandHint")),
            p,
        ))
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(11.))
                .child(field(
                    i18n::label("heartbeatInterval"),
                    interval_field,
                    None,
                    p,
                ))
                .child(field(
                    i18n::label("expectedResponse"),
                    expected_field,
                    Some(i18n::label("heartbeatResponseHint")),
                    p,
                )),
        )
        .child(subtle(
            &i18n::message(
                "heartbeatLossHint",
                &[("count", &cfg.loss_threshold.to_string())],
            ),
            p,
        ))
        .child(
            div()
                .pt(px(10.))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .border_t_1()
                .border_color(p.line)
                .child(
                    div()
                        .text_size(px(11.))
                        .font_family(MONO_FONT)
                        .text_color(status_color)
                        .child(SharedString::from(status_text)),
                )
                .child(
                    btn(
                        "hb-probe-now",
                        i18n::label("testAction"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .disabled(w.conn.editing_new_connection)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(err) = this.core.heartbeat_probe(&probe_dut) {
                            this.status_toast = Some(err.to_string());
                        }
                        this.refresh_connection_runtime_info(&probe_dut, cx);
                        cx.notify();
                    })),
                ),
        );

    header.render(w, Some(body), p, cx)
}

fn open_boot_learning_confirm_dialog(
    target: String,
    learn_sim: u8,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) {
    let view = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, _, _| {
        let v = view.clone();
        let d = target.clone();
        dialog.width(px(420.)).child(
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(i18n::label("bootLearningConfirm"))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            Button::new("boot-learn-cancel")
                                .label(i18n::label("cancel"))
                                .on_click(|_, w, c| w.close_dialog(c)),
                        )
                        .child(
                            Button::new("boot-learn-go")
                                .label(i18n::label("bootLearningStart"))
                                .on_click(move |_, w, c| {
                                    w.close_dialog(c);
                                    let _ = v.update(c, |this, c| {
                                        this.start_boot_learning(d.clone(), learn_sim, c);
                                    });
                                }),
                        ),
                ),
        )
    });
}

// ---------------------------------------------------------------------------
// 10. Capture Devices / HDMI panel
// ---------------------------------------------------------------------------

pub fn render_capture_bindings(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let enabled = dut.media.is_enabled();
    let header = ConnectionPanel::new(
        "captureDevicesTitle",
        "eye",
        i18n::label("captureDevicesTitle"),
    )
    .control(
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .when(enabled, |row| {
                row.child(
                    btn(
                        "add-capture-device",
                        i18n::label("addCaptureDevice"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(d) = this.selected_dut_mut() {
                            #[expect(
                                clippy::cast_possible_truncation,
                                reason = "low 32 bits of UUIDv4 uniquely identify dynamic capture slot"
                            )]
                            let id = (uuid::Uuid::new_v4().as_u128() as u32).max(1);
                            d.media.devices.push(CaptureDevice {
                                id,
                                input: CaptureInput::default(),
                            });
                            d.media.enabled = Some(true);
                            this.conn.dirty = true;
                        }
                        cx.notify();
                    })),
                )
            })
            .child(toggle("capture-devices-enabled", enabled, p).on_click(cx.listener(
                |this, checked: &bool, _, cx| {
                    if let Some(d) = this.selected_dut_mut() {
                        d.media.enabled = Some(*checked);
                        if *checked
                            && d.media.hdmi == CaptureInput::default()
                            && d.media.camera == CaptureInput::default()
                            && d.media.devices.is_empty()
                        {
                            #[expect(
                                clippy::cast_possible_truncation,
                                reason = "low 32 bits of UUIDv4 uniquely identify dynamic capture slot"
                            )]
                            let id = (uuid::Uuid::new_v4().as_u128() as u32).max(1);
                            d.media.devices.push(CaptureDevice {
                                id,
                                input: CaptureInput::default(),
                            });
                        }
                        this.conn.dirty = true;
                    }
                    cx.notify();
                },
            ))),
    );
    if !enabled {
        return header.render(w, None, p, cx);
    }

    let mut sources = Vec::new();
    if dut.media.hdmi != CaptureInput::default() {
        sources.push((
            MediaSourceKey::Hdmi,
            "HDMI".to_owned(),
            dut.media.hdmi.clone(),
        ));
    }
    if dut.media.camera != CaptureInput::default() {
        sources.push((
            MediaSourceKey::Camera,
            "Camera".to_owned(),
            dut.media.camera.clone(),
        ));
    }
    for (idx, dev) in dut.media.devices.iter().enumerate() {
        let label = if dev.input.name.trim().is_empty() {
            format!("Capture {}", idx + 1)
        } else {
            dev.input.name.clone()
        };
        sources.push((MediaSourceKey::Device(idx), label, dev.input.clone()));
    }

    let video_opts: Vec<(String, String)> = w.conn.media_devices.as_ref().map_or_default(|m| {
        m.video_choices
            .iter()
            .map(|(label, endpoint)| {
                let detail = if label == endpoint {
                    String::new()
                } else {
                    label.clone()
                };
                (endpoint.clone(), detail)
            })
            .collect()
    });
    let audio_opts: Vec<(String, String)> = w.conn.media_devices.as_ref().map_or_default(|m| {
        m.audio_devices
            .iter()
            .map(|a| (a.clone(), String::new()))
            .collect()
    });

    let mut body = div().flex().flex_col().gap(px(10.));
    let removable = sources.len() > 1;
    for (src, label, input) in sources {
        let modes = w
            .conn
            .video_modes
            .get(input.video.trim())
            .cloned()
            .unwrap_or_default();
        let (best_size, best_rate) = best_mode_for(&modes);
        let mut sorted_sizes = modes.sizes.clone();
        sorted_sizes.sort_by(|&(aw, ah), &(bw, bh)| {
            (u64::from(bw) * u64::from(bh), bw, bh).cmp(&(u64::from(aw) * u64::from(ah), aw, ah))
        });
        let size_opts: Vec<(String, String)> = sorted_sizes
            .into_iter()
            .map(|(vw, vh)| (format!("{vw}x{vh}"), String::new()))
            .collect();
        let mut sorted_rates = modes.rates.clone();
        sorted_rates.sort_by(|a, b| {
            let pa = a.parse::<f64>().unwrap_or(0.);
            let pb = b.parse::<f64>().unwrap_or(0.);
            pb.total_cmp(&pa)
        });
        let rate_opts: Vec<(String, String)> = sorted_rates
            .into_iter()
            .map(|r| (r, String::new()))
            .collect();
        let size_placeholder = best_size.as_deref().unwrap_or("1920x1080");
        let rate_placeholder = best_rate.as_deref().unwrap_or("60");

        let key_pair = (dut.id.clone(), src);
        let collapsed = w.conn.collapsed_capture_sources.contains(&key_pair);

        let mut card = div()
            .bg(p.bg)
            .border_1()
            .border_color(p.border)
            .rounded(px(8.))
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .id(SharedString::from(format!("cap-src-toggle-{src:?}")))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.conn.collapsed_capture_sources.remove(&key_pair) {
                                    this.conn.collapsed_capture_sources.insert(key_pair.clone());
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(SharedString::from(label)),
                            ),
                    )
                    .when(removable, |hdr| {
                        hdr.child(
                            icon_btn(format!("cap-src-del-{src:?}"), "trash", p)
                                .tooltip(i18n::label("removeCaptureDevice"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(d) = this.selected_dut_mut() {
                                        match src {
                                            MediaSourceKey::Hdmi => {
                                                d.media.hdmi = CaptureInput::default();
                                            }
                                            MediaSourceKey::Camera => {
                                                d.media.camera = CaptureInput::default();
                                            }
                                            MediaSourceKey::Device(i) => {
                                                if d.media.devices.try_remove(i).is_some() {
                                                    this.form.reset_fields_where(|f| {
                                                        matches!(
                                                            f,
                                                            In::Media(
                                                                MediaField::Name(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Description(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Video(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Audio(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Size(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Rate(
                                                                    MediaSourceKey::Device(_)
                                                                ) | MediaField::Port(
                                                                    MediaSourceKey::Device(_)
                                                                )
                                                            )
                                                        )
                                                    });
                                                }
                                            }
                                        }
                                        this.conn.dirty = true;
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            );

        if !collapsed {
            let desc_placeholder = match src {
                MediaSourceKey::Hdmi => DEFAULT_HDMI_CAPTURE_DESC,
                MediaSourceKey::Camera => DEFAULT_CAMERA_CAPTURE_DESC,
                MediaSourceKey::Device(_) => DEFAULT_AUX_CAPTURE_DESC,
            };
            if matches!(src, MediaSourceKey::Device(_)) {
                card = card.child(field(
                    i18n::label("name"),
                    w.conn_text_field(
                        In::Media(MediaField::Name(src)),
                        &input.name,
                        i18n::label("captureDeviceNamePlaceholder"),
                        false,
                        p,
                        window,
                        cx,
                    ),
                    None,
                    p,
                ));
            }
            card = card
                .child(field(
                    i18n::label("captureDeviceDescLabel"),
                    w.conn_text_field(
                        In::Media(MediaField::Description(src)),
                        &input.description,
                        desc_placeholder,
                        false,
                        p,
                        window,
                        cx,
                    ),
                    None,
                    p,
                ))
                .child(field(
                    "Video",
                    w.conn_combobox(
                        In::Media(MediaField::Video(src)),
                        Dd::CaptureMode(MediaField::Video(src)),
                        &input.video,
                        "video=...",
                        true,
                        &video_opts,
                        p,
                        window,
                        cx,
                    ),
                    None,
                    p,
                ))
                .child(field(
                    "Audio",
                    w.conn_combobox(
                        In::Media(MediaField::Audio(src)),
                        Dd::CaptureMode(MediaField::Audio(src)),
                        &input.audio,
                        "audio=...",
                        true,
                        &audio_opts,
                        p,
                        window,
                        cx,
                    ),
                    None,
                    p,
                ))
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap(px(8.))
                        .child(field(
                            "Size",
                            w.conn_combobox(
                                In::Media(MediaField::Size(src)),
                                Dd::CaptureMode(MediaField::Size(src)),
                                &input.video_size,
                                size_placeholder,
                                true,
                                &size_opts,
                                p,
                                window,
                                cx,
                            ),
                            None,
                            p,
                        ))
                        .child(field(
                            "FPS",
                            w.conn_combobox(
                                In::Media(MediaField::Rate(src)),
                                Dd::CaptureMode(MediaField::Rate(src)),
                                &input.frame_rate,
                                rate_placeholder,
                                true,
                                &rate_opts,
                                p,
                                window,
                                cx,
                            ),
                            None,
                            p,
                        )),
                );
        }
        body = body.child(card);
    }

    header.render(w, Some(body), p, cx)
}

// ---------------------------------------------------------------------------
// 11. Per-DUT A2A panel
// ---------------------------------------------------------------------------

fn a2a_dut_panel(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let saved = !w.conn.editing_new_connection;
    let enabled = dut.a2a.enabled;
    let header = ConnectionPanel::new("a2aDut", "network", "A2A").control(
        toggle("dut-a2a-toggle", enabled, p).on_click(cx.listener(
            |this, checked: &bool, _, cx| {
                if let Some(d) = this.selected_dut_mut() {
                    d.a2a.enabled = *checked;
                    this.conn.dirty = true;
                }
                cx.notify();
            },
        )),
    );
    if !saved || !enabled {
        return header.render(w, None, p, cx);
    }

    let port_val = w.conn_input_value(In::DutA2aPort);
    let name_val = w.conn_input_value(In::DutA2aName);
    let port_field = w.conn_text_field(
        In::DutA2aPort,
        &port_val,
        &DutA2aConfig::default().port.to_string(),
        true,
        p,
        window,
        cx,
    );
    let name_field = w.conn_text_field(In::DutA2aName, &name_val, &dut.name, false, p, window, cx);
    let save_dut_id = dut.id.clone();

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(field(i18n::label("a2aPort"), port_field, None, p))
        .child(field(i18n::label("a2aAgentNameLabel"), name_field, None, p))
        .child(
            div().flex().justify_end().child(
                btn(
                    "dut-a2a-save",
                    i18n::label("a2aSaveConfig"),
                    BtnVariant::Tiny,
                    p,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let port_txt = this.conn_input_value(In::DutA2aPort);
                    let name_txt = this.conn_input_value(In::DutA2aName);
                    if let Some(d) = this.selected_dut_mut()
                        && d.id == save_dut_id
                    {
                        if let Ok(port) = port_txt.trim().parse::<u16>()
                            && port > 0
                        {
                            d.a2a.port = port;
                        }
                        d.a2a.agent_name = name_txt;
                        this.save_connection(cx);
                    }
                })),
            ),
        );

    if let Some((status, url, token)) = w.conn.a2a_cache.get(&dut.id).cloned() {
        body = body.child(
            div()
                .text_size(px(12.))
                .text_color(if status.starts_with("error") {
                    p.red
                } else {
                    p.text
                })
                .child(SharedString::from(status)),
        );
        if let Some(card_url) = url {
            body = body.child(endpoint_copy_row(
                i18n::label("a2aLocalCardRunning"),
                &card_url,
                "dut-a2a-copy-local",
                p,
                cx,
            ));
        }
        if let Ok((_u, cfg_json)) = w.core.a2a_export_config(&dut.id) {
            body = body.child(config_block(
                "dut-a2a-config",
                Some(i18n::label("a2aClientConfigLabel")),
                &cfg_json,
                i18n::label("a2aCopyConfig"),
                i18n::label("addressCopied"),
                p,
                cx,
            ));
        }
        let rot_dut = dut.id.clone();
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .when_some(token, |row, tok| {
                    let t = tok.clone();
                    row.child(subtle("Token", p)).child(
                        icon_btn("dut-a2a-copy-tok", "copy", p)
                            .tooltip(i18n::label("copySelection"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                copy_text(cx, &t);
                                this.status_toast = Some(i18n::label("addressCopied").to_owned());
                                cx.notify();
                            })),
                    )
                })
                .child(
                    btn(
                        "dut-a2a-rotate-tok",
                        i18n::label("mcpRegenerateToken"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let _ = this.core.a2a_rotate_token(&rot_dut);
                        this.refresh_connection_runtime_info(&rot_dut, cx);
                        cx.notify();
                    })),
                ),
        );
    }

    header.render(w, Some(body), p, cx)
}

fn actions_row(
    w: &Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let creating = w.conn.editing_new_connection;
    let save_label = if creating {
        if w.conn
            .new_connection
            .as_ref()
            .is_some_and(|d| d.connect_after_save)
        {
            "createConnect"
        } else {
            "create"
        }
    } else if w.selected_dut_view().is_some_and(|d| w.is_dut_open(&d.id)) {
        "saveUpdate"
    } else {
        "saveCreation"
    };

    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(8.))
        .px(px(18.))
        .py(px(14.))
        .when(!creating, |row| {
            row.child(
                div()
                    .mr_auto()
                    .text_size(px(11.))
                    .text_color(p.muted)
                    .child(SharedString::from(
                        if w.conn.dirty {
                            i18n::label("unsavedChanges")
                        } else {
                            i18n::label("bindingSaveHint")
                        }
                        .to_owned(),
                    )),
            )
        })
        .children(if creating {
            None
        } else {
            connection_lease_action(w, p, cx)
        })
        .when(creating, |row| {
            row.justify_end().child(
                btn(
                    "cancel-new-connection",
                    i18n::label("cancel"),
                    BtnVariant::Normal,
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.conn.new_connection = None;
                    this.conn.editing_new_connection = false;
                    if this.duts.is_empty() {
                        this.conn.open = false;
                    }
                    cx.notify();
                })),
            )
        })
        .child(
            btn(
                "save-connection",
                i18n::label(save_label),
                BtnVariant::Primary,
                p,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.save_connection(cx);
            }))
            .child(
                icon("check")
                    .size(px(15.))
                    .text_color(p.accent_contrast)
                    .into_any_element(),
            ),
        )
}

const fn media_source_of(field: MediaField) -> MediaSourceKey {
    match field {
        MediaField::Name(s)
        | MediaField::Description(s)
        | MediaField::Video(s)
        | MediaField::Audio(s)
        | MediaField::Size(s)
        | MediaField::Rate(s)
        | MediaField::Port(s) => s,
        _ => MediaSourceKey::Hdmi,
    }
}

fn media_input(dut: &DutConfig, src: MediaSourceKey) -> CaptureInput {
    match src {
        MediaSourceKey::Hdmi => dut.media.hdmi.clone(),
        MediaSourceKey::Camera => dut.media.camera.clone(),
        MediaSourceKey::Device(i) => dut.media.devices.get(i).map_or_default(|d| d.input.clone()),
    }
}

fn media_field_value(field: MediaField, dut: &DutConfig) -> String {
    let input = media_input(dut, media_source_of(field));
    match field {
        MediaField::Name(_) => input.name,
        MediaField::Description(_) => input.description,
        MediaField::Video(_) => input.video,
        MediaField::Audio(_) => input.audio,
        MediaField::Size(_) => input.video_size,
        MediaField::Rate(_) => input.frame_rate,
        _ => String::new(),
    }
}

fn best_mode_for(modes: &VideoModesDto) -> (Option<String>, Option<String>) {
    let size = modes.preferred_size.clone().or_else(|| {
        modes
            .sizes
            .iter()
            .copied()
            .max_by_key(|&(w, h)| (u64::from(w) * u64::from(h), w, h))
            .map(|(w, h)| format!("{w}x{h}"))
    });
    let rate = modes.preferred_rate.clone().or_else(|| {
        modes
            .rates
            .iter()
            .filter_map(|r| {
                r.parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && *v > 0.)
                    .map(|v| (v, r.as_str()))
            })
            .max_by(|(a, _), (b, _)| a.total_cmp(b))
            .map(|(_, s)| s.to_owned())
    });
    (size, rate)
}

fn media_input_mut(dut: &mut DutConfig, src: MediaSourceKey) -> Option<&mut CaptureInput> {
    match src {
        MediaSourceKey::Hdmi => Some(&mut dut.media.hdmi),
        MediaSourceKey::Camera => Some(&mut dut.media.camera),
        MediaSourceKey::Device(i) => dut.media.devices.get_mut(i).map(|d| &mut d.input),
    }
}

fn media_field_set(field: MediaField, dut: &mut DutConfig, value: String) -> bool {
    let Some(target) = media_input_mut(dut, media_source_of(field)) else {
        return false;
    };
    match field {
        MediaField::Name(_) => target.name = value,
        MediaField::Description(_) => target.description = value,
        MediaField::Video(_) => target.video = value,
        MediaField::Audio(_) => target.audio = value,
        MediaField::Size(_) => target.video_size = value,
        MediaField::Rate(_) => target.frame_rate = value,
        _ => return false,
    }
    true
}

fn relay_field_value(field: RelayField, dut: &DutConfig) -> String {
    let RelayConfig::UsbBoard { channels, .. } = &dut.relay else {
        return String::new();
    };
    match field {
        RelayField::BuiltinDesc(role) => {
            channels.descriptions.get(role).cloned().unwrap_or_default()
        }
        RelayField::CustomName(idx) => channels
            .custom_keys
            .get(idx)
            .map_or_default(|k| k.name.clone()),
        RelayField::CustomDesc(idx) => channels
            .custom_keys
            .get(idx)
            .map_or_default(|k| k.description.clone()),
    }
}

fn relay_field_set(field: RelayField, dut: &mut DutConfig, value: String) -> bool {
    let RelayConfig::UsbBoard { channels, .. } = &mut dut.relay else {
        return false;
    };
    match field {
        RelayField::BuiltinDesc(role) => {
            if value.trim().is_empty() {
                channels.descriptions.remove(role);
            } else {
                channels.descriptions.insert(role.to_owned(), value);
            }
            true
        }
        RelayField::CustomName(idx) => {
            let Some(key) = channels.custom_keys.get_mut(idx) else {
                return false;
            };
            key.name = value;
            true
        }
        RelayField::CustomDesc(idx) => {
            let Some(key) = channels.custom_keys.get_mut(idx) else {
                return false;
            };
            key.description = value;
            true
        }
    }
}

fn parse_boot_similarity_draft(
    draft: Option<&str>,
    recorded: Option<u8>,
) -> Result<u8, &'static str> {
    match draft {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(duthub_core::model::DEFAULT_BOOT_SIMILARITY)
            } else if let Ok(pct @ 1..=100) = trimmed.parse::<u8>() {
                Ok(pct)
            } else {
                Err("invalidBootSimilarity")
            }
        }
        None => Ok(recorded.unwrap_or(duthub_core::model::DEFAULT_BOOT_SIMILARITY)),
    }
}

fn format_boot_similarity_percent(score: f64) -> String {
    format!("{:.1}%", score * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_boot_similarity_draft_validates_bounds_and_fallbacks() {
        let default = duthub_core::model::DEFAULT_BOOT_SIMILARITY;
        assert_eq!(parse_boot_similarity_draft(None, None), Ok(default));
        assert_eq!(parse_boot_similarity_draft(None, Some(88)), Ok(88));
        assert_eq!(
            parse_boot_similarity_draft(Some("  "), Some(88)),
            Ok(default)
        );
        assert_eq!(parse_boot_similarity_draft(Some(" 97 "), Some(88)), Ok(97));
        assert_eq!(parse_boot_similarity_draft(Some("1"), None), Ok(1));
        assert_eq!(parse_boot_similarity_draft(Some("100"), None), Ok(100));
        assert_eq!(
            parse_boot_similarity_draft(Some("0"), Some(88)),
            Err("invalidBootSimilarity")
        );
        assert_eq!(
            parse_boot_similarity_draft(Some("101"), Some(88)),
            Err("invalidBootSimilarity")
        );
        assert_eq!(
            parse_boot_similarity_draft(Some("abc"), Some(88)),
            Err("invalidBootSimilarity")
        );
    }

    #[test]
    fn format_boot_similarity_percent_formats_ratio_as_percentage() {
        assert_eq!(format_boot_similarity_percent(0.9874), "98.7%");
        assert_eq!(format_boot_similarity_percent(1.0), "100.0%");
    }
}
