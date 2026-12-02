//! Thin GPUI workbench view driven exclusively by [`crate::core_handle::CoreHandle`].
//!
//! Zero direct hardware, serial, MCP, or Agent ownership: every operation is
//! dispatched as a typed RPC to the connected local or SSH-remote `duthubd`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use duthub_core::alerts::{AlertItem, AlertSource};
use duthub_core::ipc::UiEvent;
use duthub_core::keys::default_secret_store;
use duthub_core::model::{DownloadProxyMode, DutConfig, DutsFile, SettingsFile};
use duthub_core::node::{DutNodeSummary, ResourceConflict};
use duthub_proto::ServerEvent;
use duthub_proto::dto::{
    AgentSessionSummaryDto, ExportedClientConfigDto, McpStatusDto, PortInfoDto, SessionSummaryDto,
    ToolStatusDto, TranscriptEntryDto,
};
use duthub_remote::{
    ConnectionState, HostsFile, ReconnectBackoff, RemoteHostEntry, SecretString, SshCredentials,
    delete_host_secrets, load_host_password, load_hosts, save_host_password, save_hosts,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    ClipboardItem, Context, FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, WindowControlArea, div, img, px,
};
use serde_json::Value;
use tokio::sync::broadcast;
use zeroize::Zeroizing;

use crate::alert_text::localize_alert;
use crate::connection_modal::{ConnectionDraft, ConnectionField, STANDARD_BAUDS};
use crate::core_handle::{CoreHandle, TargetIdentity};
use crate::i18n::{self, Lang};
use crate::icons::icon;
use crate::remote_ui::{
    HostFormDraft, RemoteModal, auth_badge, build_connect_options, can_auto_reconnect,
    compute_node_conflicts, masked_secret, next_backoff_ms, resolve_non_interactive_credentials,
    shell_badge,
};
use crate::settings_overlay::{SettingsPage, render_settings_overlay};
use crate::switcher::{SwitcherItem, SwitcherState, local_computer_name};
use crate::terminal_view::{
    TerminalBuffer, normalize_paste_bytes, render_chunk_lines, render_snapshot_rows,
};
use crate::theme::{self, Palette, ThemeMode};
use crate::tray::{
    TrayEvent, TrayHandle, TrayNotification, TrayOptions, install_for_window,
    notify_level_for_alert,
};

const QUICK_BAUDS: &[u32] = &[9_600, 115_200, 921_600, 1_500_000];

/// Thin GPUI desktop workbench view.
#[expect(
    clippy::struct_excessive_bools,
    reason = "top-level GPUI view tracks independent modal, search, and focus flags"
)]
pub struct Workbench {
    pub(crate) core: Arc<CoreHandle>,
    events: Option<broadcast::Receiver<ServerEvent>>,
    focus: FocusHandle,
    focus_pending: bool,
    frames: Arc<AtomicUsize>,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) lang: Lang,
    pub(crate) settings: SettingsFile,
    settings_revision: u64,
    pub(crate) duts_file: DutsFile,
    pub(crate) duts: Vec<DutConfig>,
    duts_revision: u64,
    node_conflicts: Vec<ResourceConflict>,
    sessions: Vec<SessionSummaryDto>,
    ports: Vec<PortInfoDto>,
    /// Open DUT tabs in the titlebar; `active_tab_dut == None` shows the clean Home canvas.
    open_tabs: Vec<String>,
    active_tab_dut: Option<String>,
    pub(crate) selected_dut_id: Option<String>,
    terminals: HashMap<String, TerminalBuffer>,
    node_summary: Option<DutNodeSummary>,
    pub(crate) mcp_status: Option<McpStatusDto>,
    pub(crate) mcp_export: Option<ExportedClientConfigDto>,
    pub(crate) agent_sessions: Vec<AgentSessionSummaryDto>,
    pub(crate) agent_transcript: Vec<TranscriptEntryDto>,
    pub(crate) adb_devices: Vec<Value>,
    pub(crate) tools_status: Vec<ToolStatusDto>,
    alerts: Vec<AlertItem>,
    pub(crate) holding_relay: Option<(String, String)>,
    pub(crate) status_toast: Option<String>,
    // Full-window Settings overlay
    settings_overlay: Option<SettingsPage>,
    pub(crate) settings_search: String,
    pub(crate) settings_search_focused: bool,
    // Create / Edit DUT connection modal
    connection_modal: Option<ConnectionDraft>,
    // Herdr-style Local / Remote target switcher & client-local host registry
    pub(crate) local_hostname: String,
    pub(crate) hosts_file: HostsFile,
    active_remote_entry: Option<RemoteHostEntry>,
    switcher: SwitcherState,
    pub(crate) host_form: HostFormDraft,
    pub(crate) host_form_open: bool,
    remote_modal: Option<RemoteModal>,
    reconnect_backoff: ReconnectBackoff,
    next_reconnect_at: Option<Instant>,
    // System tray & taskbar flash lifecycle
    self_test: bool,
    tray: Option<TrayHandle>,
    tray_failed: bool,
    tray_tooltip: String,
    close_hook_installed: bool,
    hidden_to_tray: bool,
    quitting: bool,
}

impl std::fmt::Debug for Workbench {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workbench")
            .field("active_tab_dut", &self.active_tab_dut)
            .field("duts_count", &self.duts.len())
            .field("saved_hosts", &self.hosts_file.hosts.len())
            .field("settings_overlay", &self.settings_overlay)
            .finish_non_exhaustive()
    }
}

impl Workbench {
    /// Construct the thin workbench from an already-connected [`CoreHandle`].
    pub fn new(
        cx: &mut Context<Self>,
        core: Arc<CoreHandle>,
        initial_alerts: Vec<AlertItem>,
        frames: Arc<AtomicUsize>,
        self_test: bool,
    ) -> Self {
        let events = core.subscribe_events();
        let focus = cx.focus_handle();
        let hosts_file = load_hosts(core.local_config_dir()).unwrap_or_default();
        let local_hostname = core
            .host_info()
            .map_or_else(local_computer_name, |h| h.hostname);
        let mut view = Self {
            core,
            events,
            focus,
            focus_pending: true,
            frames,
            theme_mode: ThemeMode::Dark,
            lang: Lang::current(),
            settings: duthub_core::store::default_settings(),
            settings_revision: 0,
            duts_file: duthub_core::store::default_duts(),
            duts: Vec::new(),
            duts_revision: 0,
            node_conflicts: Vec::new(),
            sessions: Vec::new(),
            ports: Vec::new(),
            open_tabs: Vec::new(),
            active_tab_dut: None,
            selected_dut_id: None,
            terminals: HashMap::new(),
            node_summary: None,
            mcp_status: None,
            mcp_export: None,
            agent_sessions: Vec::new(),
            agent_transcript: Vec::new(),
            adb_devices: Vec::new(),
            tools_status: Vec::new(),
            alerts: initial_alerts,
            holding_relay: None,
            status_toast: None,
            settings_overlay: None,
            settings_search: String::new(),
            settings_search_focused: false,
            connection_modal: None,
            local_hostname,
            hosts_file,
            active_remote_entry: None,
            switcher: SwitcherState::default(),
            host_form: HostFormDraft::default(),
            host_form_open: false,
            remote_modal: None,
            reconnect_backoff: ReconnectBackoff::default(),
            next_reconnect_at: None,
            self_test,
            tray: None,
            tray_failed: false,
            tray_tooltip: String::new(),
            close_hook_installed: false,
            hidden_to_tray: false,
            quitting: false,
        };
        view.refresh_all();

        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        this.poll_tick(cx);
                        cx.notify();
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        view
    }

    fn palette(&self) -> &'static Palette {
        self.theme_mode.palette()
    }

    fn is_live(&self) -> bool {
        matches!(self.core.connection_state(), ConnectionState::Live { .. })
    }

    pub(crate) fn effective_font_size(&self) -> f32 {
        self.settings
            .terminal
            .font_size
            .unwrap_or(12.5)
            .clamp(9.0, 24.0)
    }

    fn effective_font_family(&self) -> SharedString {
        SharedString::from(
            self.settings
                .terminal
                .font_family
                .clone()
                .unwrap_or_else(|| theme::MONO_FONT.to_owned()),
        )
    }

    pub(crate) fn open_settings_page(&mut self, page: SettingsPage) {
        self.release_active_hold();
        self.switcher.close();
        self.connection_modal = None;
        self.settings_overlay = Some(page);
        self.settings_search_focused = false;
        self.host_form_open = false;
        match page {
            SettingsPage::Agent => {
                self.refresh_mcp();
                self.refresh_agent();
            }
            SettingsPage::UsbDebug | SettingsPage::ToolDownloads => {
                self.refresh_usb_and_tools();
            }
            SettingsPage::Relay => {
                self.refresh_node_summary();
            }
            SettingsPage::RemoteHosts => {
                self.hosts_file = load_hosts(self.core.local_config_dir()).unwrap_or_default();
            }
            _ => {
                self.refresh_config();
            }
        }
    }

    pub(crate) fn close_settings(&mut self) {
        self.release_active_hold();
        self.settings_overlay = None;
        self.settings_search.clear();
        self.settings_search_focused = false;
        self.host_form_open = false;
        self.focus_pending = true;
    }

    /// Refresh all state from the connected `duthubd`.
    pub fn refresh_all(&mut self) {
        self.refresh_config();
        self.refresh_sessions_and_ports();
        if let Some(dut_id) = self.active_tab_dut.clone() {
            self.refresh_screen_for(&dut_id);
        }
        self.refresh_mcp();
        self.refresh_node_summary();
        self.refresh_agent();
        self.refresh_usb_and_tools();
    }

    fn refresh_config(&mut self) {
        match self.core.config_get() {
            Ok(snap) => {
                self.theme_mode = ThemeMode::from_setting(&snap.settings.appearance.theme);
                self.lang = Lang::from_setting(&snap.settings.appearance.language);
                self.lang.activate();
                self.settings = snap.settings;
                self.settings_revision = snap.settings_revision;
                self.node_conflicts = compute_node_conflicts(&snap.duts);
                self.duts.clone_from(&snap.duts.duts);
                self.duts_file = snap.duts;
                self.duts_revision = snap.duts_revision;
                if self.selected_dut_id.is_none()
                    || !self
                        .duts
                        .iter()
                        .any(|d| Some(d.id.as_str()) == self.selected_dut_id.as_deref())
                {
                    self.selected_dut_id = self.duts.first().map(|d| d.id.clone());
                }
            }
            Err(err) => {
                self.status_toast = Some(format!("config.get: {err}"));
            }
        }
    }

    fn refresh_sessions_and_ports(&mut self) {
        if let Ok(sessions) = self.core.session_list() {
            for s in &sessions {
                if !self.open_tabs.contains(&s.dut_id) && self.duts.iter().any(|d| d.id == s.dut_id)
                {
                    self.open_tabs.push(s.dut_id.clone());
                }
            }
            self.sessions = sessions;
        }
        if let Ok(ports) = self.core.ports_list() {
            self.ports = ports;
        }
    }

    fn refresh_screen_for(&mut self, dut_id: &str) {
        if let Ok(payload) = self.core.session_screen_full(dut_id) {
            let buf = self.terminals.entry(dut_id.to_owned()).or_default();
            if buf.line_ending.is_empty() {
                buf.line_ending = "lf";
            }
            buf.screen_text = payload.screen_text;
            if payload.seq > buf.seq {
                buf.seq = payload.seq;
            }
            if let Some(snap) = payload.snapshot {
                buf.update_snapshot(payload.seq, snap);
            }
            if !payload.recent_chunks.is_empty() {
                buf.merge_chunks(payload.recent_chunks);
            }
        }
    }

    fn refresh_node_summary(&mut self) {
        let Some(dut_id) = self.selected_dut_id.clone() else {
            self.node_summary = None;
            return;
        };
        self.node_summary = self.core.node_describe(&dut_id).ok();
    }

    fn refresh_mcp(&mut self) {
        self.mcp_status = self.core.mcp_status().ok();
        self.mcp_export = self
            .core
            .mcp_export_config(self.selected_dut_id.as_deref())
            .ok();
    }

    pub(crate) fn refresh_agent(&mut self) {
        if let Ok(list) = self.core.agent_session_list() {
            self.agent_sessions = list;
        }
        if let Some(dut_id) = self.selected_dut_id.clone()
            && let Ok(entries) = self.core.agent_transcript(&dut_id)
        {
            self.agent_transcript = entries;
        }
    }

    pub(crate) fn refresh_usb_and_tools(&mut self) {
        if let Ok(devs) = self.core.adb_list_devices() {
            self.adb_devices = devs;
        }
        if let Ok(tools) = self.core.tools_status() {
            self.tools_status = tools;
        }
    }

    fn poll_tick(&mut self, cx: &mut Context<Self>) {
        // Drain system-tray events (Show / Quit / IconLost).
        if let Some(tray) = self.tray.as_ref() {
            let events = tray.drain_events();
            for ev in events {
                match ev {
                    TrayEvent::Show | TrayEvent::IconLost => {
                        let _ = tray.show_main();
                        tray.stop_taskbar_flash();
                        tray.set_alert(false);
                        self.hidden_to_tray = false;
                        self.focus_pending = true;
                    }
                    TrayEvent::Quit => {
                        self.quitting = true;
                        tray.remove();
                        cx.quit();
                        return;
                    }
                }
            }
        }

        let mut need_screen_duts: Vec<String> = Vec::new();
        let mut need_sessions = false;
        let mut need_config = false;
        let mut need_agent = false;
        let mut need_tools = false;
        let mut need_reconnect = false;
        let mut new_alerts: Vec<AlertItem> = Vec::new();

        if let Some(rx) = self.events.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(ServerEvent::Serial(env)) => {
                        if let Some(dut_id) = env.dut_id.clone() {
                            let buf = self.terminals.entry(dut_id.clone()).or_default();
                            if buf.line_ending.is_empty() {
                                buf.line_ending = "lf";
                            }
                            match env.event {
                                UiEvent::SerialScreen { screen } => {
                                    buf.update_snapshot(env.seq, (*screen).clone());
                                    buf.disconnected_reason = None;
                                }
                                UiEvent::SerialChunk { text, style } => {
                                    buf.push_chunk(env.seq, text, style);
                                }
                                UiEvent::SerialDisconnected { reason } => {
                                    buf.push_chunk(
                                        env.seq,
                                        format!("[serial] disconnected: {reason}"),
                                        duthub_core::ipc::ChunkStyle::Error,
                                    );
                                    buf.disconnected_reason = Some(reason.clone());
                                    self.status_toast = Some(format!("{dut_id}: {reason}"));
                                    need_sessions = true;
                                }
                                _ => {
                                    need_screen_duts.push(dut_id);
                                }
                            }
                        }
                    }
                    Ok(ServerEvent::ConfigChanged { .. }) => {
                        need_config = true;
                    }
                    Ok(ServerEvent::Alert { item }) => {
                        new_alerts.push(item.clone());
                        if let Some(existing) = self
                            .alerts
                            .iter_mut()
                            .find(|a| a.dut_id == item.dut_id && a.source == item.source)
                        {
                            *existing = item;
                        } else {
                            self.alerts.push(item);
                        }
                    }
                    Ok(ServerEvent::AlertResolved { dut_id, source }) => {
                        self.alerts
                            .retain(|a| !(a.dut_id == dut_id && a.source == source));
                        if self.alerts.is_empty()
                            && let Some(tray) = self.tray.as_ref()
                        {
                            tray.set_alert(false);
                            tray.stop_taskbar_flash();
                        }
                    }
                    Ok(ServerEvent::Agent { .. }) => {
                        need_agent = true;
                    }
                    Ok(ServerEvent::ToolProgress {
                        tool_id, message, ..
                    }) => {
                        self.status_toast = Some(format!("{tool_id}: {message}"));
                        need_tools = true;
                    }
                    Ok(ServerEvent::DaemonStopping) => {
                        self.core.mark_stale("daemon stopping");
                        need_reconnect = true;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                        need_config = true;
                        need_sessions = true;
                        if let Some(id) = self.active_tab_dut.clone() {
                            need_screen_duts.push(id);
                        }
                    }
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Closed) => {
                        self.core.mark_stale("IPC connection closed");
                        need_reconnect = true;
                        break;
                    }
                }
            }
        }

        // Trigger taskbar flash, tray blink, and balloon notifications for new alerts.
        if !new_alerts.is_empty()
            && !self.settings.alerts.mute_taskbar_alerts
            && let Some(tray) = self.tray.as_ref()
        {
            tray.flash_taskbar();
            tray.set_alert(true);
            if self.hidden_to_tray || tray.main_minimized() {
                for item in &new_alerts {
                    let (title, detail) = localize_alert(item, self.lang);
                    tray.notify_balloon(&TrayNotification {
                        title,
                        body: detail,
                        level: notify_level_for_alert(item.level),
                        respect_quiet_time: true,
                    });
                }
            }
        }

        if need_reconnect {
            self.schedule_reconnect_if_allowed();
        }

        if let Some(when) = self.next_reconnect_at
            && Instant::now() >= when
        {
            self.next_reconnect_at = None;
            if let Some(entry) = self.active_remote_entry.clone() {
                let cached = Self::load_cached_secret(&entry);
                if can_auto_reconnect(&entry, &self.core.connection_state(), cached.is_some())
                    && let Some(creds) = resolve_non_interactive_credentials(&entry, cached)
                {
                    let _ = self.finish_remote_connect(&entry, creds, false);
                }
            }
        }

        if !self.is_live() {
            return;
        }
        if need_config {
            self.refresh_config();
            self.refresh_sessions_and_ports();
            self.refresh_mcp();
        } else if need_sessions {
            self.refresh_sessions_and_ports();
        }
        if let Some(active) = self.active_tab_dut.clone()
            && (need_screen_duts.iter().any(|d| d == &active) || self.is_dut_open(&active))
        {
            self.refresh_screen_for(&active);
        }
        if need_agent && self.settings_overlay == Some(SettingsPage::Agent) {
            self.refresh_agent();
        }
        if need_tools && self.settings_overlay == Some(SettingsPage::ToolDownloads) {
            self.refresh_usb_and_tools();
        }
    }

    fn load_cached_secret(entry: &RemoteHostEntry) -> Option<String> {
        if !entry.remember_secret {
            return None;
        }
        let store = default_secret_store();
        load_host_password(store.as_ref(), &entry.id).ok().flatten()
    }

    fn schedule_reconnect_if_allowed(&mut self) {
        if let Some(entry) = &self.active_remote_entry {
            let cached = Self::load_cached_secret(entry).is_some();
            if can_auto_reconnect(entry, &self.core.connection_state(), cached) {
                let delay_ms = next_backoff_ms(&mut self.reconnect_backoff);
                self.next_reconnect_at = Some(Instant::now() + Duration::from_millis(delay_ms));
            }
        }
    }

    pub(crate) fn switch_to_local(&mut self) {
        self.release_active_hold();
        self.switcher.close();
        self.remote_modal = None;
        self.active_remote_entry = None;
        self.next_reconnect_at = None;
        self.reconnect_backoff.reset();
        match self.core.connect_local(self.lang.code()) {
            Ok(alerts) => {
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.selected_dut_id = None;
                self.terminals.clear();
                self.refresh_all();
                self.status_toast = Some(i18n::label("remoteLocalTarget").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Local connect failed: {err}"));
            }
        }
    }

    /// Restart the local `duthubd` server in place (no Stop Server action exposed).
    pub(crate) fn restart_local_server(&mut self) {
        self.release_active_hold();
        self.switcher.close();
        self.remote_modal = None;
        self.active_remote_entry = None;
        self.next_reconnect_at = None;
        self.reconnect_backoff.reset();
        if !self.core.target().is_remote {
            let _ = self.core.daemon_shutdown();
            std::thread::sleep(Duration::from_millis(250));
        }
        match self.core.connect_local(self.lang.code()) {
            Ok(alerts) => {
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.terminals.clear();
                self.refresh_all();
                self.status_toast = Some(i18n::label("localServerRestarted").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Restart local server failed: {err}"));
            }
        }
    }

    pub(crate) fn initiate_remote_connect(&mut self, entry: RemoteHostEntry) {
        self.release_active_hold();
        self.switcher.close();
        let cached = Self::load_cached_secret(&entry);
        if let Some(creds) = resolve_non_interactive_credentials(&entry, cached) {
            let _ = self.finish_remote_connect(&entry, creds, true);
        } else {
            self.remote_modal = Some(RemoteModal::PasswordPrompt {
                remember: entry.remember_secret,
                entry,
                is_passphrase: false,
                secret: Zeroizing::new(String::new()),
                error: None,
            });
            self.focus_pending = true;
        }
    }

    fn finish_remote_connect(
        &mut self,
        entry: &RemoteHostEntry,
        credentials: SshCredentials,
        interactive: bool,
    ) -> bool {
        let opts = build_connect_options(entry, credentials, self.core.local_config_dir());
        let target = TargetIdentity::remote(&entry.id, &entry.label, &entry.address);
        match self.core.connect_remote_target(target, opts) {
            Ok(alerts) => {
                self.active_remote_entry = Some(entry.clone());
                self.remote_modal = None;
                self.reconnect_backoff.reset();
                self.next_reconnect_at = None;
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.selected_dut_id = None;
                self.terminals.clear();
                self.refresh_all();
                self.status_toast = Some(format!("Connected to {}", entry.label));
                true
            }
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("host key mismatch") {
                    self.remote_modal = Some(RemoteModal::HostKeyMismatch {
                        host: entry.address.clone(),
                        expected: "recorded fingerprint".to_owned(),
                        presented: msg,
                    });
                } else if interactive {
                    self.status_toast = Some(format!("SSH connect failed: {msg}"));
                } else {
                    self.schedule_reconnect_if_allowed();
                }
                false
            }
        }
    }

    fn submit_password_modal(&mut self) {
        let Some(RemoteModal::PasswordPrompt {
            entry,
            is_passphrase,
            secret,
            remember,
            ..
        }) = self.remote_modal.take()
        else {
            return;
        };

        if remember {
            let store = default_secret_store();
            let _ = save_host_password(store.as_ref(), &entry.id, &secret);
            if let Some(saved) = self.hosts_file.hosts.iter_mut().find(|h| h.id == entry.id) {
                saved.remember_secret = true;
                let _ = save_hosts(self.core.local_config_dir(), &self.hosts_file);
            }
        }

        let creds = if is_passphrase {
            if let duthub_remote::AuthPreference::KeyFile { path } = &entry.auth {
                SshCredentials::KeyFile {
                    path: std::path::PathBuf::from(path),
                    passphrase: Some(SecretString::new((*secret).clone())),
                }
            } else {
                SshCredentials::DefaultKeys
            }
        } else {
            SshCredentials::Password {
                password: SecretString::new((*secret).clone()),
            }
        };

        if !self.finish_remote_connect(&entry, creds, true) && self.remote_modal.is_none() {
            self.remote_modal = Some(RemoteModal::PasswordPrompt {
                entry,
                is_passphrase,
                secret: Zeroizing::new(String::new()),
                remember,
                error: Some("Authentication failed; please check credentials.".to_owned()),
            });
        }
    }

    pub(crate) fn save_host_form(&mut self) {
        match self.host_form.into_entry() {
            Ok(entry) => {
                if let Some(existing) = self.hosts_file.hosts.iter_mut().find(|h| h.id == entry.id)
                {
                    *existing = entry;
                } else {
                    self.hosts_file.hosts.push(entry);
                }
                if let Err(err) = save_hosts(self.core.local_config_dir(), &self.hosts_file) {
                    self.status_toast = Some(format!("Save hosts.json failed: {err}"));
                } else {
                    self.host_form = HostFormDraft::default();
                    self.host_form_open = false;
                    self.status_toast = Some("Saved remote host".to_owned());
                }
            }
            Err(err) => {
                self.status_toast = Some(err);
            }
        }
    }

    pub(crate) fn delete_saved_host(&mut self, host_id: &str) {
        self.hosts_file.hosts.retain(|h| h.id != host_id);
        let store = default_secret_store();
        delete_host_secrets(store.as_ref(), host_id);
        let _ = save_hosts(self.core.local_config_dir(), &self.hosts_file);
    }

    fn is_dut_open(&self, dut_id: &str) -> bool {
        self.sessions.iter().any(|s| s.dut_id == dut_id)
    }

    fn open_dut_tab(&mut self, dut_id: &str, auto_connect: bool) {
        self.release_active_hold();
        self.switcher.close();
        self.settings_overlay = None;
        self.connection_modal = None;
        if !self.open_tabs.iter().any(|id| id == dut_id) {
            self.open_tabs.push(dut_id.to_owned());
        }
        self.active_tab_dut = Some(dut_id.to_owned());
        self.selected_dut_id = Some(dut_id.to_owned());
        self.focus_pending = true;

        if auto_connect && self.is_live() && !self.is_dut_open(dut_id) {
            self.open_session_for(dut_id);
        } else {
            self.refresh_screen_for(dut_id);
        }
        self.refresh_node_summary();
    }

    fn close_dut_tab(&mut self, dut_id: &str) {
        self.release_active_hold();
        if self.is_dut_open(dut_id) {
            let _ = self.core.session_close(dut_id);
        }
        self.open_tabs.retain(|id| id != dut_id);
        if self.active_tab_dut.as_deref() == Some(dut_id) {
            self.active_tab_dut = self.open_tabs.last().cloned();
        }
        self.refresh_sessions_and_ports();
    }

    fn open_session_for(&mut self, dut_id: &str) {
        let dut = self.duts.iter().find(|d| d.id == dut_id).cloned();
        let demo = dut
            .as_ref()
            .is_none_or(|d| d.serial.port.is_empty() || d.serial.port.eq_ignore_ascii_case("demo"));
        let res = self.core.session_open(
            dut_id,
            dut.as_ref().map(|d| d.name.as_str()),
            dut.as_ref().map(|d| d.serial.port.as_str()),
            dut.as_ref().map(|d| d.serial.baud),
            demo,
        );
        match res {
            Ok(_) => {
                let buf = self.terminals.entry(dut_id.to_owned()).or_default();
                buf.disconnected_reason = None;
                self.status_toast = Some(format!(
                    "Opening {} ({})",
                    dut.as_ref().map_or(dut_id, |d| d.name.as_str()),
                    dut.as_ref().map_or("DEMO", |d| d.serial.port.as_str())
                ));
            }
            Err(err) => {
                self.status_toast = Some(format!("Open failed: {err}"));
            }
        }
        self.refresh_sessions_and_ports();
        self.refresh_screen_for(dut_id);
        self.focus_pending = true;
    }

    fn toggle_active_session(&mut self) {
        if !self.is_live() {
            return;
        }
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        if self.is_dut_open(&dut_id) {
            match self.core.session_close(&dut_id) {
                Ok(()) => {
                    self.status_toast = Some(format!("Closed session {dut_id}"));
                }
                Err(err) => self.status_toast = Some(format!("Close failed: {err}")),
            }
            self.refresh_sessions_and_ports();
        } else {
            self.open_session_for(&dut_id);
        }
    }

    fn cycle_active_baud(&mut self) {
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        let current = self
            .duts
            .iter()
            .find(|d| d.id == dut_id)
            .map_or(115_200, |d| d.serial.baud);
        let pos = QUICK_BAUDS
            .iter()
            .position(|&b| b == current)
            .map_or(0, |idx| (idx + 1) % QUICK_BAUDS.len());
        let next_baud = QUICK_BAUDS[pos];
        if self.is_dut_open(&dut_id) {
            let _ = self.core.session_set_baud(&dut_id, next_baud);
        }
        if let Some(mut dut) = self.duts.iter().find(|d| d.id == dut_id).cloned() {
            dut.serial.baud = next_baud;
            let _ = self.core.config_upsert_dut(&dut, Some(self.duts_revision));
            self.refresh_config();
        }
        self.status_toast = Some(format!("Baud: {next_baud}"));
    }

    fn cycle_active_ending(&mut self) {
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        let buf = self.terminals.entry(dut_id.clone()).or_default();
        let next = match buf.line_ending {
            "lf" => "crlf",
            "crlf" => "off",
            _ => "lf",
        };
        buf.line_ending = next;
        if self.is_dut_open(&dut_id) {
            let _ = self.core.session_set_ending(&dut_id, next);
        }
    }

    fn begin_create_connection(&mut self) {
        self.switcher.close();
        self.settings_overlay = None;
        self.refresh_sessions_and_ports();
        let default_port = self.ports.first().map(|p| p.port_name.as_str());
        self.connection_modal = Some(ConnectionDraft::new_blank(default_port));
        self.focus_pending = true;
    }

    fn begin_edit_connection(&mut self, dut: &DutConfig) {
        self.switcher.close();
        self.settings_overlay = None;
        self.refresh_sessions_and_ports();
        self.connection_modal = Some(ConnectionDraft::from_dut(dut));
        self.focus_pending = true;
    }

    fn submit_connection_modal(&mut self) {
        let Some(draft) = self.connection_modal.clone() else {
            return;
        };
        match draft.build() {
            Ok(dut) => match self.core.config_upsert_dut(&dut, Some(self.duts_revision)) {
                Ok(()) => {
                    self.connection_modal = None;
                    self.selected_dut_id = Some(dut.id.clone());
                    self.refresh_config();
                    self.refresh_mcp();
                    self.status_toast = Some(format!("Saved DUT {}", dut.name));
                }
                Err(err) => {
                    if let Some(m) = self.connection_modal.as_mut() {
                        m.error = Some(err.to_string());
                    }
                }
            },
            Err(err) => {
                if let Some(m) = self.connection_modal.as_mut() {
                    m.error = Some(err);
                }
            }
        }
    }

    fn delete_dut(&mut self, dut_id: &str) {
        if !self.is_live() {
            return;
        }
        self.close_dut_tab(dut_id);
        match self
            .core
            .config_remove_dut(dut_id, Some(self.duts_revision))
        {
            Ok(()) => {
                self.refresh_config();
                self.refresh_mcp();
                self.status_toast = Some("Deleted DUT".to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Delete failed: {err}"));
            }
        }
    }

    pub(crate) fn run_recipe(&mut self, recipe: &str) {
        if !self.is_live() {
            return;
        }
        let Some(dut_id) = self.selected_dut_id.clone() else {
            return;
        };
        match self.core.node_run_recipe(&dut_id, recipe) {
            Ok(_) => self.status_toast = Some(format!("Executed recipe '{recipe}' on {dut_id}")),
            Err(err) => self.status_toast = Some(format!("Recipe '{recipe}' failed: {err}")),
        }
    }

    pub(crate) fn start_hold(&mut self, role: &str) {
        if !self.is_live() {
            return;
        }
        let Some(dut_id) = self.selected_dut_id.clone() else {
            return;
        };
        if self.core.relay_hold_start(&dut_id, role).is_ok() {
            self.holding_relay = Some((dut_id, role.to_owned()));
        }
    }

    pub(crate) fn release_active_hold(&mut self) {
        if let Some((dut_id, role)) = self.holding_relay.take() {
            let _ = self.core.relay_hold_stop(&dut_id, &role);
        }
    }

    fn persist_settings(&mut self, next: SettingsFile) {
        self.settings = next;
        if self.is_live() {
            if let Err(err) = self
                .core
                .config_save_settings(&self.settings, Some(self.settings_revision))
            {
                self.status_toast = Some(format!("Save settings failed: {err}"));
            } else {
                self.refresh_config();
                self.refresh_mcp();
            }
        }
    }

    pub(crate) fn toggle_lan_access(&mut self) {
        let mut next = self.settings.clone();
        next.agent_access.lan_access = !next.agent_access.lan_access;
        self.persist_settings(next);
    }

    pub(crate) fn toggle_theme(&mut self) {
        let mut next = self.settings.clone();
        let new_theme = match self.theme_mode {
            ThemeMode::Dark => "light",
            ThemeMode::Light => "dark",
        };
        new_theme.clone_into(&mut next.appearance.theme);
        self.theme_mode = ThemeMode::from_setting(new_theme);
        self.persist_settings(next);
    }

    pub(crate) fn toggle_language(&mut self) {
        let next_lang = self.lang.toggled();
        next_lang.activate();
        self.lang = next_lang;
        let mut next = self.settings.clone();
        next_lang.code().clone_into(&mut next.appearance.language);
        self.persist_settings(next);
    }

    pub(crate) fn toggle_show_command_bar(&mut self) {
        let mut next = self.settings.clone();
        next.terminal.show_command_bar = !next.terminal.show_command_bar;
        self.persist_settings(next);
    }

    pub(crate) fn toggle_taskbar_alerts(&mut self) {
        let mut next = self.settings.clone();
        next.alerts.mute_taskbar_alerts = !next.alerts.mute_taskbar_alerts;
        self.persist_settings(next);
    }

    pub(crate) fn cycle_terminal_font(&mut self, choices: &[(&str, Option<&str>)]) {
        let current = self.settings.terminal.font_family.as_deref();
        let idx = choices
            .iter()
            .position(|(_, fam)| *fam == current)
            .map_or(0, |i| (i + 1) % choices.len());
        let mut next = self.settings.clone();
        next.terminal.font_family = choices[idx].1.map(str::to_owned);
        self.persist_settings(next);
    }

    pub(crate) fn adjust_font_size(&mut self, delta: f32) {
        let current = self.effective_font_size();
        let updated = (current + delta).clamp(9.0, 24.0);
        let mut next = self.settings.clone();
        next.terminal.font_size = Some(updated);
        self.persist_settings(next);
    }

    pub(crate) fn reset_font_size(&mut self) {
        let mut next = self.settings.clone();
        next.terminal.font_size = Some(12.5);
        self.persist_settings(next);
    }

    pub(crate) fn adjust_scrollback(&mut self, delta: i32) {
        let current =
            i32::try_from(self.settings.serial.scrollback_rows.unwrap_or(1000)).unwrap_or(1000);
        let updated = u32::try_from((current + delta).clamp(200, 20_000)).unwrap_or(1000);
        let mut next = self.settings.clone();
        next.serial.scrollback_rows = Some(updated);
        self.persist_settings(next);
    }

    pub(crate) fn toggle_copy_on_select(&mut self) {
        let mut next = self.settings.clone();
        next.serial.copy_on_select = !next.serial.copy_on_select;
        self.persist_settings(next);
    }

    pub(crate) fn toggle_paste_on_right_click(&mut self) {
        let mut next = self.settings.clone();
        next.serial.paste_on_right_click = !next.serial.paste_on_right_click;
        self.persist_settings(next);
    }

    pub(crate) fn cycle_download_proxy(&mut self) {
        let mut next = self.settings.clone();
        next.tools.download.proxy.mode = match next.tools.download.proxy.mode {
            DownloadProxyMode::Env => DownloadProxyMode::Off,
            DownloadProxyMode::Off => DownloadProxyMode::Custom,
            DownloadProxyMode::Custom => DownloadProxyMode::Env,
        };
        self.persist_settings(next);
    }

    pub(crate) fn install_tool(&mut self, tool_id: &str, force: bool) {
        match self.core.tools_install(tool_id, force) {
            Ok(()) => {
                self.status_toast = Some(format!("Started downloading {tool_id}"));
                self.refresh_usb_and_tools();
            }
            Err(err) => {
                self.status_toast = Some(format!("Tool install failed: {err}"));
            }
        }
    }

    fn ack_alert(&mut self, dut_id: &str, source: AlertSource) {
        if self.core.alert_ack(dut_id, source).is_ok() {
            self.alerts
                .retain(|a| !(a.dut_id == dut_id && a.source == source));
            if self.alerts.is_empty()
                && let Some(tray) = self.tray.as_ref()
            {
                tray.set_alert(false);
                tray.stop_taskbar_flash();
            }
        }
    }

    fn handle_window_should_close(&mut self) -> bool {
        if self.self_test || self.quitting {
            if let Some(tray) = self.tray.as_ref() {
                tray.remove();
            }
            return true;
        }
        if let Some(tray) = self.tray.as_ref()
            && tray.hide_main()
        {
            self.hidden_to_tray = true;
            return false;
        }
        true
    }

    fn activate_switcher_item(&mut self, item: SwitcherItem) {
        match item {
            SwitcherItem::Local { .. } => self.switch_to_local(),
            SwitcherItem::Remote(entry) => self.initiate_remote_connect(entry),
        }
    }

    fn handle_key_event(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let key_char = event.keystroke.key_char.as_deref();
        let ctrl = event.keystroke.modifiers.control;
        let shift = event.keystroke.modifiers.shift;

        // Global shortcut: Ctrl+Shift+K toggles the Herdr-style Local/Remote switcher.
        if ctrl && shift && key.eq_ignore_ascii_case("k") {
            self.switcher.toggle();
            self.focus_pending = true;
            return;
        }

        // Priority 1: Remote password / TOFU modal
        if let Some(modal) = self.remote_modal.as_mut() {
            match modal {
                RemoteModal::PasswordPrompt { secret, .. } => {
                    if key == "escape" {
                        self.remote_modal = None;
                    } else if key == "enter" {
                        self.submit_password_modal();
                    } else if key == "backspace" {
                        secret.pop();
                    } else if let Some(ch) = key_char
                        && !ch.is_empty()
                        && !ch.chars().any(char::is_control)
                    {
                        secret.push_str(ch);
                    }
                }
                RemoteModal::TofuPrompt { .. } | RemoteModal::HostKeyMismatch { .. } => {
                    if key == "escape" {
                        self.remote_modal = None;
                    }
                }
            }
            return;
        }

        // Priority 2: Floating Herdr host switcher popover
        if self.switcher.open {
            let items = self
                .switcher
                .filtered_items(&self.local_hostname, &self.hosts_file.hosts);
            match key {
                "escape" => self.switcher.close(),
                "up" => self.switcher.move_selection(-1, items.len()),
                "down" => self.switcher.move_selection(1, items.len()),
                "enter" => {
                    if let Some(chosen) = items.get(self.switcher.selected).cloned() {
                        self.activate_switcher_item(chosen);
                    }
                }
                _ => self.switcher.apply_text_key(key, key_char),
            }
            return;
        }

        // Priority 3: Create / Edit DUT connection modal
        if let Some(draft) = self.connection_modal.as_mut() {
            if key == "escape" {
                self.connection_modal = None;
            } else if key == "enter" {
                self.submit_connection_modal();
            } else {
                draft.apply_key(key, key_char);
            }
            return;
        }

        // Priority 4: Settings overlay keyboard handling
        if let Some(page) = self.settings_overlay {
            if key == "escape" {
                self.close_settings();
                return;
            }
            if self.settings_search_focused {
                if key == "backspace" {
                    self.settings_search.pop();
                } else if let Some(ch) = key_char
                    && !ch.is_empty()
                    && !ch.chars().any(char::is_control)
                {
                    self.settings_search.push_str(ch);
                }
                return;
            }
            if page == SettingsPage::RemoteHosts && self.host_form_open {
                if key == "enter" {
                    self.save_host_form();
                } else {
                    self.host_form.apply_key(key, key_char);
                }
                return;
            }
            return;
        }

        // Priority 5: Active serial terminal tab shortcuts & keyboard forwarding
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };

        // Ctrl+F toggles terminal find bar
        if ctrl && !shift && key.eq_ignore_ascii_case("f") {
            let buf = self.terminals.entry(dut_id).or_default();
            buf.find_open = !buf.find_open;
            if !buf.find_open {
                buf.find_query.clear();
            }
            return;
        }

        // Ctrl + / - / 0 terminal font zoom
        if ctrl && (key == "=" || key == "+") {
            self.adjust_font_size(0.5);
            return;
        }
        if ctrl && key == "-" {
            self.adjust_font_size(-0.5);
            return;
        }
        if ctrl && key == "0" {
            self.reset_font_size();
            return;
        }

        // Find bar text input when open
        if let Some(buf) = self.terminals.get_mut(&dut_id)
            && buf.find_open
        {
            if key == "escape" {
                buf.find_open = false;
                buf.find_query.clear();
            } else if key == "backspace" {
                buf.find_query.pop();
            } else if let Some(ch) = key_char
                && !ch.is_empty()
                && !ch.chars().any(char::is_control)
            {
                buf.find_query.push_str(ch);
            }
            return;
        }

        // Ctrl+Shift+C copy terminal text
        if ctrl && shift && key.eq_ignore_ascii_case("c") {
            if let Some(buf) = self.terminals.get(&dut_id) {
                let text = buf.plain_text();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.status_toast = Some("Copied terminal buffer".to_owned());
            }
            return;
        }

        // Ctrl+V paste normalized text into open serial port
        if ctrl && key.eq_ignore_ascii_case("v") {
            if self.is_live()
                && self.is_dut_open(&dut_id)
                && let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
            {
                let bytes = normalize_paste_bytes(&text);
                let _ = self.core.session_write_bytes(&dut_id, &bytes);
            }
            return;
        }

        if !self.is_live() || !self.is_dut_open(&dut_id) {
            return;
        }

        let bytes: Option<Vec<u8>> = match key {
            "enter" => Some(vec![b'\r']),
            "backspace" => Some(vec![0x7f]),
            "tab" => Some(vec![b'\t']),
            "escape" => Some(vec![0x1b]),
            "up" => Some(b"\x1b[A".to_vec()),
            "down" => Some(b"\x1b[B".to_vec()),
            "right" => Some(b"\x1b[C".to_vec()),
            "left" => Some(b"\x1b[D".to_vec()),
            _ if ctrl && key.len() == 1 => {
                let b = key.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    Some(vec![b - b'a' + 1])
                } else {
                    None
                }
            }
            _ => key_char
                .filter(|s| !s.is_empty())
                .map(|s| s.as_bytes().to_vec()),
        };
        if let Some(raw) = bytes {
            let _ = self.core.session_write_bytes(&dut_id, &raw);
            self.refresh_screen_for(&dut_id);
        }
    }

    // ------------------------------------------------------------------
    // Titlebar (38px, matching Screenshots 1 & 3)
    // ------------------------------------------------------------------

    fn render_titlebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let target = self.core.target();
        let (trigger_icon, top_label, sub_label) = if target.is_remote {
            (
                "server",
                target.label.clone(),
                target
                    .address
                    .clone()
                    .unwrap_or_else(|| "remote".to_owned()),
            )
        } else {
            (
                "laptop",
                i18n::label("remoteThisComputer").to_owned(),
                self.local_hostname.clone(),
            )
        };
        let state_dot = match self.core.connection_state() {
            ConnectionState::Live { .. } => p.accent,
            ConnectionState::Connecting => p.warn,
            _ => p.red,
        };

        let mut tabs_row = div().flex().items_center().gap(px(4.0)).occlude();
        for dut_id in &self.open_tabs {
            let active = self.active_tab_dut.as_deref() == Some(dut_id.as_str());
            let open = self.is_dut_open(dut_id);
            let title = self
                .duts
                .iter()
                .find(|d| d.id == *dut_id)
                .map_or_else(|| dut_id.clone(), |d| d.name.clone());
            let open_id = dut_id.clone();
            let close_id = dut_id.clone();
            tabs_row = tabs_row.child(
                div()
                    .id(SharedString::from(format!("tab-{dut_id}")))
                    .h(px(28.0))
                    .px(px(10.0))
                    .rounded(px(6.0))
                    .bg(if active { p.surface } else { p.rail })
                    .border_1()
                    .border_color(if active { p.border } else { p.rail })
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(if open {
                        p.accent
                    } else {
                        p.faint
                    }))
                    .child(icon("terminal").size(px(13.0)).text_color(p.muted))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if active { p.text } else { p.muted })
                            .child(title),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("tab-close-{dut_id}")))
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded(px(4.0))
                            .hover(|s| s.bg(p.raised))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon("x").size(px(11.0)).text_color(p.muted))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    cx.stop_propagation();
                                    this.close_dut_tab(&close_id);
                                    cx.notify();
                                }),
                            ),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.open_dut_tab(&open_id, false);
                            cx.notify();
                        }),
                    ),
            );
        }

        div()
            .h(px(38.0))
            .min_h(px(38.0))
            .flex_none()
            .px(px(8.0))
            .bg(p.rail)
            .border_b_1()
            .border_color(p.line)
            .flex()
            .items_center()
            .gap(px(4.0))
            .window_control_area(WindowControlArea::Drag)
            .child(
                // Hamburger menu -> Settings center
                div()
                    .id("tb-menu")
                    .w(px(28.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .occlude()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("menu").size(px(15.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(SettingsPage::General);
                            cx.notify();
                        }),
                    ),
            )
            .child(
                // Home / Tabs icon
                div()
                    .id("tb-home")
                    .w(px(28.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .occlude()
                    .bg(if self.active_tab_dut.is_none() {
                        p.raised
                    } else {
                        p.rail
                    })
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("tab-search").size(px(15.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.active_tab_dut = None;
                            this.settings_overlay = None;
                            cx.notify();
                        }),
                    ),
            )
            .child(div().w(px(1.0)).h(px(16.0)).mx(px(3.0)).bg(p.border))
            .child(
                // Herdr-style compact 2-line target switcher trigger (Screenshot 3 red arrow!)
                div()
                    .id("tb-host-switcher")
                    .h(px(30.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .occlude()
                    .bg(if self.switcher.open { p.raised } else { p.rail })
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .child(icon(trigger_icon).size(px(14.0)).text_color(state_dot))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(top_label),
                            )
                            .child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.muted)
                                    .child(sub_label),
                            ),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.switcher.toggle();
                            this.focus_pending = true;
                            cx.notify();
                        }),
                    ),
            )
            .child(tabs_row)
            .child(
                // '+' New Connection button
                div()
                    .id("tb-plus")
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .occlude()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("plus").size(px(14.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.begin_create_connection();
                            cx.notify();
                        }),
                    ),
            )
            .child(div().flex_1())
            .child(
                // Right-side Windows window controls (-, [], X)
                div()
                    .flex()
                    .items_center()
                    .occlude()
                    .child(
                        div()
                            .id("win-min")
                            .w(px(36.0))
                            .h(px(30.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .window_control_area(WindowControlArea::Min)
                            .child(icon("minus").size(px(12.0)).text_color(p.muted)),
                    )
                    .child(
                        div()
                            .id("win-max")
                            .w(px(36.0))
                            .h(px(30.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .window_control_area(WindowControlArea::Max)
                            .child(icon("maximize").size(px(11.0)).text_color(p.muted)),
                    )
                    .child(
                        div()
                            .id("win-close")
                            .w(px(36.0))
                            .h(px(30.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(p.red))
                            .flex()
                            .items_center()
                            .justify_center()
                            .window_control_area(WindowControlArea::Close)
                            .child(icon("x").size(px(12.0)).text_color(p.muted)),
                    ),
            )
    }

    // ------------------------------------------------------------------
    // Herdr-style floating Filter & Switch Popover (Screenshot 3 red box!)
    // ------------------------------------------------------------------

    fn render_switcher_popover(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self
            .switcher
            .filtered_items(&self.local_hostname, &self.hosts_file.hosts);
        let active_target_id = self.core.target().id;

        let mut list = div().flex().flex_col().gap(px(4.0)).p(px(6.0));
        for (idx, item) in items.into_iter().enumerate() {
            let selected = idx == self.switcher.selected;
            let is_active = item.target_id() == active_target_id;
            let (group_icon, group_header, row_title, row_sub) = match &item {
                SwitcherItem::Local { hostname } => (
                    "laptop",
                    hostname.clone(),
                    i18n::label("remoteThisComputer").to_owned(),
                    "Local".to_owned(),
                ),
                SwitcherItem::Remote(entry) => (
                    "server",
                    entry.label.clone(),
                    entry.address.clone(),
                    format!("{} · {}", auth_badge(&entry.auth), shell_badge(entry.shell)),
                ),
            };
            let chosen = item.clone();
            list = list
                .child(
                    div()
                        .px(px(8.0))
                        .pt(px(6.0))
                        .pb(px(2.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(icon(group_icon).size(px(12.0)).text_color(p.muted))
                        .child(div().text_xs().text_color(p.muted).child(group_header)),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("sw-item-{idx}")))
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .bg(if selected { p.raised } else { p.surface })
                        .hover(|s| s.bg(p.hover))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(13.0))
                                        .text_color(p.text)
                                        .child(row_title),
                                )
                                .child(div().text_xs().text_color(p.faint).child(row_sub)),
                        )
                        .when(is_active, |el| {
                            el.child(icon("check").size(px(13.0)).text_color(p.accent))
                        })
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                cx.stop_propagation();
                                this.activate_switcher_item(chosen.clone());
                                cx.notify();
                            }),
                        ),
                );
        }

        div()
            .id("switcher-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui_kit::Rgba {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.35,
            })
            .flex()
            .items_start()
            .justify_center()
            .pt(px(84.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                    this.switcher.close();
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("switcher-card")
                    .w(px(460.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        // Top search input: "Filter or create..."
                        div().p(px(8.0)).border_b_1().border_color(p.line).child(
                            div()
                                .px(px(10.0))
                                .py(px(7.0))
                                .rounded(px(6.0))
                                .bg(p.term)
                                .border_1()
                                .border_color(p.accent)
                                .text_size(px(13.0))
                                .text_color(if self.switcher.query.is_empty() {
                                    p.muted
                                } else {
                                    p.text
                                })
                                .child(if self.switcher.query.is_empty() {
                                    i18n::label("switcherFilterPlaceholder").to_owned()
                                } else {
                                    self.switcher.query.clone()
                                }),
                        ),
                    )
                    .child(list)
                    .child(
                        // Footer: Add Remote Host... + Ctrl+Shift+K badge
                        div()
                            .id("sw-add-remote")
                            .px(px(12.0))
                            .py(px(9.0))
                            .border_t_1()
                            .border_color(p.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(i18n::label("switcherAddRemote")),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(p.raised)
                                    .border_1()
                                    .border_color(p.border)
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child("Ctrl+Shift+K"),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    cx.stop_propagation();
                                    this.open_settings_page(SettingsPage::RemoteHosts);
                                    this.host_form = HostFormDraft::default();
                                    this.host_form_open = true;
                                    cx.notify();
                                }),
                            ),
                    ),
            )
    }

    // ------------------------------------------------------------------
    // Minimal Clean Home Page (exact match of Screenshot 1!)
    // ------------------------------------------------------------------

    fn render_home_canvas(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut cards = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .justify_center()
            .gap(px(14.0))
            .mt(px(28.0))
            .max_w(px(960.0));

        for dut in &self.duts {
            let open = self.is_dut_open(&dut.id);
            let dut_open_id = dut.id.clone();
            let dut_edit = dut.clone();
            let dut_del_id = dut.id.clone();
            let adb_enabled = dut.adb.mode != "disabled" && !dut.adb.mode.is_empty();

            cards = cards.child(
                div()
                    .id(SharedString::from(format!("home-card-{}", dut.id)))
                    .w(px(196.0))
                    .p(px(14.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(if open { p.accent } else { p.border })
                    .cursor_pointer()
                    .hover(|s| s.border_color(p.accent).bg(p.raised))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .w(px(24.0))
                                            .h(px(24.0))
                                            .rounded(px(6.0))
                                            .bg(p.raised)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                icon("terminal")
                                                    .size(px(13.0))
                                                    .text_color(p.accent),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(dut.name.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("edit-{}", dut.id)))
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .rounded(px(4.0))
                                            .hover(|s| s.bg(p.hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                icon("more-horizontal")
                                                    .size(px(13.0))
                                                    .text_color(p.muted),
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, _: &MouseDownEvent, _w, cx| {
                                                        cx.stop_propagation();
                                                        this.begin_edit_connection(&dut_edit);
                                                        cx.notify();
                                                    },
                                                ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("del-{}", dut.id)))
                                            .w(px(22.0))
                                            .h(px(22.0))
                                            .rounded(px(4.0))
                                            .hover(|s| s.bg(p.hover))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon("trash").size(px(12.0)).text_color(p.muted))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, _: &MouseDownEvent, _w, cx| {
                                                        cx.stop_propagation();
                                                        this.delete_dut(&dut_del_id);
                                                        cx.notify();
                                                    },
                                                ),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{} · {}", dut.serial.port, dut.serial.baud)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(p.raised)
                                    .text_size(px(10.5))
                                    .text_color(if open { p.accent } else { p.muted })
                                    .child(format!(
                                        "● {}",
                                        if open {
                                            i18n::label("online")
                                        } else {
                                            i18n::label("offline")
                                        }
                                    )),
                            )
                            .when(adb_enabled, |el| {
                                el.child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(p.raised)
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child("ADB"),
                                )
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.open_dut_tab(&dut_open_id, true);
                            cx.notify();
                        }),
                    ),
            );
        }

        div()
            .id("home-scroll")
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(64.0))
            .pb(px(36.0))
            .px(px(24.0))
            .child(
                img("brand/app-256.png")
                    .size(px(92.0))
                    .rounded(px(22.0))
                    .shadow_md(),
            )
            .child(
                div()
                    .mt(px(40.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(14.0))
                    .child(
                        div()
                            .id("home-create-conn")
                            .h(px(48.0))
                            .min_w(px(228.0))
                            .px(px(20.0))
                            .rounded(px(10.0))
                            .bg(gpui_kit::Rgba {
                                r: 17.0 / 255.0,
                                g: 61.0 / 255.0,
                                b: 60.0 / 255.0,
                                a: 1.0,
                            })
                            .border_1()
                            .border_color(p.accent)
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(gpui_kit::Rgba {
                                    r: 23.0 / 255.0,
                                    g: 79.0 / 255.0,
                                    b: 77.0 / 255.0,
                                    a: 1.0,
                                })
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(8.0))
                            .child(icon("plus").size(px(15.0)).text_color(p.accent))
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(i18n::label("createConnection")),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.begin_create_connection();
                                    cx.notify();
                                }),
                            ),
                    ),
            )
            .when(!self.node_conflicts.is_empty(), |el| {
                let count = self.node_conflicts.len().to_string();
                el.child(
                    div()
                        .mt(px(14.0))
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(p.warn)
                        .text_xs()
                        .text_color(p.accent_contrast)
                        .child(i18n::message("nodeConflictsBadge", &[("count", &count)])),
                )
            })
            .child(cards)
    }

    // ------------------------------------------------------------------
    // Working Real ANSI Colored Serial Terminal View
    // ------------------------------------------------------------------

    fn render_terminal_tab(
        &self,
        dut_id: &str,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = self.is_dut_open(dut_id);
        let dut = self.duts.iter().find(|d| d.id == dut_id);
        let port_label = dut.map_or("DEMO", |d| d.serial.port.as_str());
        let baud_label = dut.map_or(115_200, |d| d.serial.baud);
        let buf = self.terminals.get(dut_id);
        let seq = buf.map_or(0, |b| b.seq);
        let ending_label = match buf.map_or("lf", |b| b.line_ending) {
            "crlf" => "\\r\\n",
            "off" => "OFF",
            _ => "\\n",
        };
        let find_open = buf.is_some_and(|b| b.find_open);
        let find_query = buf.map_or_else(String::new, |b| b.find_query.clone());
        let find_count = buf.map_or(0, TerminalBuffer::find_match_count);
        let font_size = self.effective_font_size();
        let font_family = self.effective_font_family();

        let mut viewport_content = div().flex().flex_col().w_full().gap(px(1.0));
        let has_snapshot_rows = buf
            .and_then(|b| b.snapshot.as_ref())
            .is_some_and(|s| !s.rows.is_empty());

        if let Some(b) = buf {
            if has_snapshot_rows && let Some(snap) = &b.snapshot {
                // Always show recent error/status chunks at top if disconnected,
                // then render the full colored ANSI terminal screen.
                if b.disconnected_reason.is_some() && !b.chunks.is_empty() {
                    let tail_start = b.chunks.len().saturating_sub(4);
                    viewport_content = viewport_content.children(render_chunk_lines(
                        &b.chunks[tail_start..],
                        p,
                        font_size,
                    ));
                }
                viewport_content = viewport_content.children(render_snapshot_rows(
                    snap,
                    p,
                    font_size,
                    &find_query,
                ));
            } else if !b.chunks.is_empty() {
                viewport_content =
                    viewport_content.children(render_chunk_lines(&b.chunks, p, font_size));
            } else if !b.screen_text.trim().is_empty() {
                viewport_content = viewport_content.child(
                    div()
                        .text_size(px(font_size))
                        .text_color(p.term_fg)
                        .child(b.screen_text.clone()),
                );
            } else {
                viewport_content = viewport_content.child(
                    div()
                        .text_size(px(font_size))
                        .text_color(p.muted)
                        .child(if open {
                            i18n::label("terminalWaiting")
                        } else {
                            i18n::label("terminalSelectHint")
                        }),
                );
            }
        } else {
            viewport_content =
                viewport_content.child(div().text_size(px(font_size)).text_color(p.muted).child(
                    if open {
                        i18n::label("terminalWaiting")
                    } else {
                        i18n::label("terminalSelectHint")
                    },
                ));
        }

        let dut_id_for_find = dut_id.to_owned();
        div()
            .flex_1()
            .w_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(
                // Compact terminal control bar
                div()
                    .h(px(36.0))
                    .flex_none()
                    .px(px(12.0))
                    .bg(p.surface)
                    .border_b_1()
                    .border_color(p.line)
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("term-toggle-open")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(if open { p.red } else { p.accent })
                            .text_xs()
                            .text_color(p.accent_contrast)
                            .cursor_pointer()
                            .child(if open {
                                i18n::label("terminalClose")
                            } else {
                                i18n::label("terminalOpen")
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_active_session();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text)
                            .child(port_label.to_owned()),
                    )
                    .child(
                        div()
                            .id("term-baud-btn")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(p.raised)
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text)
                            .child(format!("{baud_label} ▾"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.cycle_active_baud();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("term-ending-btn")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(p.raised)
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.muted)
                            .child(ending_label)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.cycle_active_ending();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("term-reboot-btn")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(p.raised)
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text)
                            .child("Reboot")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.run_recipe("reboot");
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("term-hold-pkey")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(if self.holding_relay.is_some() {
                                p.warn
                            } else {
                                p.raised
                            })
                            .border_1()
                            .border_color(p.border)
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.text)
                            .child("Hold Power")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.start_hold("power_key");
                                    cx.notify();
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                                    this.release_active_hold();
                                    cx.notify();
                                }),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                                    this.release_active_hold();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("term-find-btn")
                            .ml_auto()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(if find_open { p.accent_weak } else { p.raised })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(icon("search").size(px(12.0)).text_color(p.muted))
                            .child(div().text_xs().text_color(p.muted).child("Ctrl+F"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    let b =
                                        this.terminals.entry(dut_id_for_find.clone()).or_default();
                                    b.find_open = !b.find_open;
                                    this.focus_pending = true;
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.faint)
                            .child(format!("seq {seq}")),
                    ),
            )
            .when(find_open, |el| {
                el.child(
                    div()
                        .h(px(32.0))
                        .flex_none()
                        .px(px(12.0))
                        .bg(p.raised)
                        .border_b_1()
                        .border_color(p.border)
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(icon("search").size(px(12.0)).text_color(p.accent))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if find_query.is_empty() {
                                    p.muted
                                } else {
                                    p.text
                                })
                                .child(if find_query.is_empty() {
                                    "Type to search terminal (Esc to close)...".to_owned()
                                } else {
                                    find_query
                                }),
                        )
                        .child(
                            div()
                                .ml_auto()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!("{find_count} matches")),
                        ),
                )
            })
            .child(
                div()
                    .id("serial-viewport")
                    .flex_1()
                    .w_full()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(px(12.0))
                    .bg(p.term)
                    .font_family(font_family)
                    .cursor_text()
                    .child(viewport_content)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            cx.notify();
                        }),
                    ),
            )
    }

    // ------------------------------------------------------------------
    // Create / Edit DUT Connection Modal
    // ------------------------------------------------------------------

    fn render_connection_modal(
        &self,
        draft: &ConnectionDraft,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let title = if draft.editing_id.is_some() {
            i18n::label("connectionEditTitle")
        } else {
            i18n::label("connectionCreateTitle")
        };

        let field_box =
            |id: &'static str, label: &'static str, val: String, field: ConnectionField| {
                let active = draft.active_field == field;
                div()
                    .id(id)
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(6.0))
                    .bg(p.term)
                    .border_1()
                    .border_color(if active { p.accent } else { p.border })
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_xs().text_color(p.faint).child(label))
                    .child(div().text_xs().text_color(p.text).child(if val.is_empty() {
                        "…".to_owned()
                    } else {
                        val
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            if let Some(d) = this.connection_modal.as_mut() {
                                d.active_field = field;
                            }
                            cx.notify();
                        }),
                    )
            };

        let mut port_chips = div().flex().flex_wrap().gap(px(6.0));
        for port in &self.ports {
            let port_name = port.port_name.clone();
            let selected = draft.port == port_name;
            port_chips = port_chips.child(
                div()
                    .id(SharedString::from(format!("pick-port-{port_name}")))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .bg(if selected { p.accent_weak } else { p.raised })
                    .border_1()
                    .border_color(if selected { p.accent } else { p.border })
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if selected { p.accent } else { p.text })
                    .child(port_name.clone())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            if let Some(d) = this.connection_modal.as_mut() {
                                d.port.clone_from(&port_name);
                            }
                            cx.notify();
                        }),
                    ),
            );
        }
        port_chips = port_chips.child(
            div()
                .id("pick-port-demo")
                .px(px(8.0))
                .py(px(3.0))
                .rounded(px(5.0))
                .bg(if draft.port.eq_ignore_ascii_case("demo") {
                    p.accent_weak
                } else {
                    p.raised
                })
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .text_xs()
                .text_color(p.muted)
                .child("DEMO")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        if let Some(d) = this.connection_modal.as_mut() {
                            "DEMO".clone_into(&mut d.port);
                        }
                        cx.notify();
                    }),
                ),
        );

        let mut baud_chips = div().flex().flex_wrap().gap(px(6.0));
        for &b in STANDARD_BAUDS {
            let b_str = b.to_string();
            let selected = draft.baud_text == b_str;
            baud_chips = baud_chips.child(
                div()
                    .id(SharedString::from(format!("pick-baud-{b}")))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(5.0))
                    .bg(if selected { p.accent_weak } else { p.raised })
                    .border_1()
                    .border_color(if selected { p.accent } else { p.border })
                    .cursor_pointer()
                    .text_xs()
                    .text_color(if selected { p.accent } else { p.text })
                    .child(b_str.clone())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                            if let Some(d) = this.connection_modal.as_mut() {
                                d.baud_text.clone_from(&b_str);
                            }
                            cx.notify();
                        }),
                    ),
            );
        }

        div()
            .id("conn-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(p.backdrop)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                    this.connection_modal = None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("conn-modal-card")
                    .w(px(460.0))
                    .p(px(18.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_this, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(title),
                    )
                    .child(field_box(
                        "conn-field-name",
                        i18n::label("connectionNameLabel"),
                        draft.name.clone(),
                        ConnectionField::Name,
                    ))
                    .child(field_box(
                        "conn-field-port",
                        i18n::label("connectionPortLabel"),
                        draft.port.clone(),
                        ConnectionField::Port,
                    ))
                    .child(port_chips)
                    .child(field_box(
                        "conn-field-baud",
                        i18n::label("connectionBaudLabel"),
                        draft.baud_text.clone(),
                        ConnectionField::Baud,
                    ))
                    .child(baud_chips)
                    .child(
                        div()
                            .id("conn-toggle-adb")
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!(
                                "[{}] ADB / USB Debug",
                                if draft.adb_enabled { "x" } else { " " }
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    cx.stop_propagation();
                                    if let Some(d) = this.connection_modal.as_mut() {
                                        d.adb_enabled = !d.adb_enabled;
                                    }
                                    cx.notify();
                                }),
                            ),
                    )
                    .when_some(draft.error.clone(), |el, err| {
                        el.child(div().text_xs().text_color(p.red).child(err))
                    })
                    .child(
                        div()
                            .pt(px(6.0))
                            .flex()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("conn-cancel")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteCancel"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            cx.stop_propagation();
                                            this.connection_modal = None;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("conn-save")
                                    .px(px(14.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_xs()
                                    .text_color(p.accent_contrast)
                                    .cursor_pointer()
                                    .child(i18n::label("connectionSave"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            cx.stop_propagation();
                                            this.submit_connection_modal();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    ),
            )
    }

    // ------------------------------------------------------------------
    // Banners, Remote Password / TOFU Modal, Alerts & Bottom Bar
    // ------------------------------------------------------------------

    fn render_remote_banners(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stack = div().flex().flex_col();
        let target = self.core.target();

        if target.is_remote {
            let host_str = target.address.unwrap_or_else(|| target.label.clone());
            let text = i18n::message(
                "remoteScopeBanner",
                &[("label", &target.label), ("host", &host_str)],
            );
            stack = stack.child(
                div()
                    .px(px(12.0))
                    .py(px(4.0))
                    .bg(p.accent_weak)
                    .border_b_1()
                    .border_color(p.accent)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(div().text_xs().text_color(p.text).child(text))
                    .child(
                        div()
                            .id("btn-back-local")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(p.surface)
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
                            .child(i18n::label("remoteBackToLocal"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.switch_to_local();
                                    cx.notify();
                                }),
                            ),
                    ),
            );
        }

        if let ConnectionState::Stale { last_error } = self.core.connection_state() {
            let text = i18n::message("remoteStaleBanner", &[("error", &last_error)]);
            stack = stack.child(
                div()
                    .px(px(12.0))
                    .py(px(5.0))
                    .bg(p.warn)
                    .text_color(p.accent_contrast)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().child(text))
                    .child(
                        div()
                            .id("btn-reconnect-now")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(p.bg)
                            .text_color(p.text)
                            .text_xs()
                            .cursor_pointer()
                            .child(i18n::label("remoteReconnectNow"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    if let Some(entry) = this.active_remote_entry.clone() {
                                        this.initiate_remote_connect(entry);
                                    } else {
                                        this.switch_to_local();
                                    }
                                    cx.notify();
                                }),
                            ),
                    ),
            );
        }

        stack
    }

    fn render_alerts(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut bar = div().flex().flex_col();
        for item in &self.alerts {
            let (title, detail) = localize_alert(item, self.lang);
            let dut_id = item.dut_id.clone();
            let source = item.source;
            bar = bar.child(
                div()
                    .px(px(12.0))
                    .py(px(5.0))
                    .bg(p.red)
                    .text_color(p.accent_contrast)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .child(format!("[{}] {} — {}", item.dut_id, title, detail)),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("ack-{}", item.id)))
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(p.bg)
                            .text_color(p.text)
                            .text_xs()
                            .cursor_pointer()
                            .child("Ack")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    this.ack_alert(&dut_id, source);
                                    cx.notify();
                                }),
                            ),
                    ),
            );
        }
        bar
    }

    fn render_remote_modal(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let modal = self.remote_modal.as_ref()?;
        let body = match modal {
            RemoteModal::PasswordPrompt {
                entry,
                is_passphrase,
                secret,
                remember,
                error,
            } => {
                let detail = i18n::message(
                    if *is_passphrase {
                        "remotePassphrasePromptDetail"
                    } else {
                        "remotePasswordPromptDetail"
                    },
                    &[("address", &entry.address)],
                );
                let masked = masked_secret(secret);
                let rem = *remember;
                div()
                    .w(px(420.0))
                    .p(px(16.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.accent)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.text)
                            .child(i18n::label("remotePasswordPromptTitle")),
                    )
                    .child(div().text_xs().text_color(p.muted).child(detail))
                    .child(
                        div()
                            .px(px(10.0))
                            .py(px(8.0))
                            .rounded(px(6.0))
                            .bg(p.term)
                            .border_1()
                            .border_color(p.border)
                            .text_sm()
                            .text_color(p.term_fg)
                            .child(if masked.is_empty() {
                                "(type password and press Enter)".to_owned()
                            } else {
                                masked
                            }),
                    )
                    .when_some(error.clone(), |el, err_text| {
                        el.child(div().text_xs().text_color(p.red).child(err_text))
                    })
                    .child(
                        div()
                            .id("chk-remember-secret")
                            .cursor_pointer()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!(
                                "[{}] {}",
                                if rem { "x" } else { " " },
                                i18n::label("remoteRememberSecret")
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    if let Some(RemoteModal::PasswordPrompt { remember, .. }) =
                                        this.remote_modal.as_mut()
                                    {
                                        *remember = !*remember;
                                    }
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("btn-modal-cancel")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteCancel"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.remote_modal = None;
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-modal-submit")
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_xs()
                                    .text_color(p.accent_contrast)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteConnect"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.submit_password_modal();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            RemoteModal::HostKeyMismatch {
                expected,
                presented,
                ..
            } => {
                let detail = i18n::message(
                    "remoteHostKeyMismatchDetail",
                    &[("expected", expected), ("presented", presented)],
                );
                div()
                    .w(px(460.0))
                    .p(px(16.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.red)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.red)
                            .child(i18n::label("remoteHostKeyMismatchTitle")),
                    )
                    .child(div().text_xs().text_color(p.text).child(detail))
                    .child(
                        div()
                            .id("btn-mismatch-close")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.raised)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
                            .child(i18n::label("remoteCancel"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.remote_modal = None;
                                    cx.notify();
                                }),
                            ),
                    )
                    .into_any_element()
            }
            RemoteModal::TofuPrompt { entry, fingerprint } => {
                let detail = i18n::message(
                    "remoteTofuDetail",
                    &[("host", &entry.address), ("fingerprint", fingerprint)],
                );
                div()
                    .w(px(440.0))
                    .p(px(16.0))
                    .rounded(px(10.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.warn)
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.warn)
                            .child(i18n::label("remoteTofuTitle")),
                    )
                    .child(div().text_xs().text_color(p.text).child(detail))
                    .child(
                        div()
                            .id("btn-tofu-close")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.raised)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
                            .child(i18n::label("remoteCancel"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.remote_modal = None;
                                    cx.notify();
                                }),
                            ),
                    )
                    .into_any_element()
            }
        };

        Some(
            div()
                .absolute()
                .inset_0()
                .bg(p.backdrop)
                .flex()
                .items_center()
                .justify_center()
                .child(body),
        )
    }

    fn render_bottom_bar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .h(px(36.0))
            .flex_none()
            .px(px(8.0))
            .bg(p.rail)
            .border_t_1()
            .border_color(p.line)
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("bb-connection")
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("link").size(px(14.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.begin_create_connection();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(p.faint)
                    .child(self.status_toast.clone().unwrap_or_default()),
            )
            .child(
                div()
                    .id("bb-agent")
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("spark").size(px(14.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(SettingsPage::Agent);
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .id("bb-shield")
                    .w(px(26.0))
                    .h(px(26.0))
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("shield").size(px(14.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(SettingsPage::RemoteHosts);
                            cx.notify();
                        }),
                    ),
            )
    }
}

impl Focusable for Workbench {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames.fetch_add(1, Ordering::Relaxed);
        if !self.close_hook_installed {
            self.close_hook_installed = true;
            let weak = cx.weak_entity();
            window.on_window_should_close(cx, move |_window, cx| {
                weak.update(cx, |this, _cx| this.handle_window_should_close())
                    .unwrap_or(true)
            });
        }
        if !self.self_test && !self.quitting && self.tray.is_none() && !self.tray_failed {
            match install_for_window(
                window,
                TrayOptions {
                    tooltip: i18n::label("trayTooltip").to_owned(),
                    show_label: i18n::label("trayShowMain").to_owned(),
                    quit_label: i18n::label("trayQuit").to_owned(),
                },
            ) {
                Ok(tray) => {
                    let _ = tray.set_icon_visible(true);
                    i18n::label("trayTooltip").clone_into(&mut self.tray_tooltip);
                    self.tray = Some(tray);
                }
                Err(err) => {
                    self.tray_failed = true;
                    tracing::warn!(%err, "system tray install unavailable");
                }
            }
        }
        let current_tip = i18n::label("trayTooltip");
        if self.tray_tooltip != current_tip {
            current_tip.clone_into(&mut self.tray_tooltip);
            if let Some(tray) = self.tray.as_ref() {
                tray.set_tooltip(current_tip);
                tray.set_menu_labels(i18n::label("trayShowMain"), i18n::label("trayQuit"));
            }
        }
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus, cx);
        }
        let p = self.palette();

        let main_area = if let Some(dut_id) = self.active_tab_dut.clone() {
            self.render_terminal_tab(&dut_id, p, cx).into_any_element()
        } else {
            self.render_home_canvas(p, cx).into_any_element()
        };

        div()
            .id("workbench-root")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .font_family(theme::UI_FONT)
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _w, cx| {
                this.handle_key_event(event, cx);
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.release_active_hold();
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.release_active_hold();
                    cx.notify();
                }),
            )
            .child(self.render_titlebar(p, cx))
            .child(self.render_remote_banners(p, cx))
            .child(self.render_alerts(p, cx))
            .child(main_area)
            .child(self.render_bottom_bar(p, cx))
            .when_some(self.settings_overlay, |el, page| {
                el.child(render_settings_overlay(self, page, p, cx))
            })
            .when_some(self.connection_modal.as_ref(), |el, draft| {
                el.child(self.render_connection_modal(draft, p, cx))
            })
            .when(self.switcher.open, |el| {
                el.child(self.render_switcher_popover(p, cx))
            })
            .when_some(
                self.render_remote_modal(p, cx),
                gpui_kit::ParentElement::child,
            )
    }
}
