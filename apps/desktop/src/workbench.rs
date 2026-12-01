//! Thin GPUI workbench view driven exclusively by [`crate::core_handle::CoreHandle`].
//!
//! Zero direct hardware, serial, MCP, or Agent ownership: every operation is
//! dispatched as a typed RPC to the connected local or SSH-remote `duthubd`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use duthub_core::alerts::{AlertItem, AlertSource};
use duthub_core::keys::default_secret_store;
use duthub_core::model::{DutConfig, SettingsFile};
use duthub_core::node::{DutNodeSummary, ResourceConflict};
use duthub_proto::ServerEvent;
use duthub_proto::dto::{
    AgentSessionSummaryDto, ExportedClientConfigDto, McpStatusDto, PortInfoDto, SessionSummaryDto,
    TranscriptEntryDto,
};
use duthub_remote::{
    ConnectionState, HostsFile, ReconnectBackoff, RemoteHostEntry, SecretString, SshCredentials,
    delete_host_secrets, load_host_password, load_hosts, save_host_password, save_hosts,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    ClipboardItem, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseUpEvent, ParentElement, Render, SharedString, Styled, Window,
    div, px,
};
use tokio::sync::broadcast;
use zeroize::Zeroizing;

use crate::alert_text::localize_alert;
use crate::core_handle::{CoreHandle, TargetIdentity};
use crate::i18n::{self, Lang};
use crate::remote_ui::{
    AuthKindChoice, HostFormDraft, HostFormField, RemoteModal, auth_badge, build_connect_options,
    can_auto_reconnect, compute_node_conflicts, masked_secret, next_backoff_ms,
    resolve_non_interactive_credentials, shell_badge,
};
use crate::theme::{Palette, ThemeMode};

/// Primary workspace view tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Console,
    NodeControl,
    Agent,
    Mcp,
    Settings,
    RemoteHosts,
}

/// Thin GPUI desktop workbench view.
pub struct Workbench {
    core: Arc<CoreHandle>,
    events: Option<broadcast::Receiver<ServerEvent>>,
    focus: FocusHandle,
    frames: Arc<AtomicUsize>,
    tab: ActiveTab,
    theme_mode: ThemeMode,
    lang: Lang,
    settings: SettingsFile,
    settings_revision: u64,
    duts: Vec<DutConfig>,
    duts_revision: u64,
    node_conflicts: Vec<ResourceConflict>,
    sessions: Vec<SessionSummaryDto>,
    ports: Vec<PortInfoDto>,
    selected_dut_id: Option<String>,
    screen_text: String,
    screen_seq: u64,
    node_summary: Option<DutNodeSummary>,
    mcp_status: Option<McpStatusDto>,
    mcp_export: Option<ExportedClientConfigDto>,
    agent_sessions: Vec<AgentSessionSummaryDto>,
    agent_transcript: Vec<TranscriptEntryDto>,
    alerts: Vec<AlertItem>,
    holding_relay: Option<(String, String)>,
    status_toast: Option<String>,
    // Rex / Herdr client-local remote host registry & switcher state
    hosts_file: HostsFile,
    active_remote_entry: Option<RemoteHostEntry>,
    switcher_open: bool,
    host_form: HostFormDraft,
    remote_modal: Option<RemoteModal>,
    reconnect_backoff: ReconnectBackoff,
    next_reconnect_at: Option<Instant>,
}

impl std::fmt::Debug for Workbench {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Workbench")
            .field("tab", &self.tab)
            .field("selected_dut_id", &self.selected_dut_id)
            .field("duts_count", &self.duts.len())
            .field("saved_hosts", &self.hosts_file.hosts.len())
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
    ) -> Self {
        let events = core.subscribe_events();
        let focus = cx.focus_handle();
        let hosts_file = load_hosts(core.local_config_dir()).unwrap_or_default();
        let mut view = Self {
            core,
            events,
            focus,
            frames,
            tab: ActiveTab::Console,
            theme_mode: ThemeMode::Dark,
            lang: Lang::current(),
            settings: duthub_core::store::default_settings(),
            settings_revision: 0,
            duts: Vec::new(),
            duts_revision: 0,
            node_conflicts: Vec::new(),
            sessions: Vec::new(),
            ports: Vec::new(),
            selected_dut_id: None,
            screen_text: String::new(),
            screen_seq: 0,
            node_summary: None,
            mcp_status: None,
            mcp_export: None,
            agent_sessions: Vec::new(),
            agent_transcript: Vec::new(),
            alerts: initial_alerts,
            holding_relay: None,
            status_toast: None,
            hosts_file,
            active_remote_entry: None,
            switcher_open: false,
            host_form: HostFormDraft::default(),
            remote_modal: None,
            reconnect_backoff: ReconnectBackoff::default(),
            next_reconnect_at: None,
        };
        view.refresh_all();

        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        this.poll_tick();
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

    /// Switch active primary tab and refresh view-specific data from `duthubd`.
    pub fn set_tab(&mut self, tab: ActiveTab) {
        self.release_active_hold();
        self.switcher_open = false;
        self.tab = tab;
        match tab {
            ActiveTab::Console => self.refresh_screen(),
            ActiveTab::NodeControl => self.refresh_node_summary(),
            ActiveTab::Agent => self.refresh_agent(),
            ActiveTab::Mcp => self.refresh_mcp(),
            ActiveTab::Settings => self.refresh_config(),
            ActiveTab::RemoteHosts => {
                self.hosts_file = load_hosts(self.core.local_config_dir()).unwrap_or_default();
            }
        }
    }

    /// Refresh all state from the connected `duthubd`.
    pub fn refresh_all(&mut self) {
        self.refresh_config();
        self.refresh_sessions_and_ports();
        self.refresh_screen();
        self.refresh_mcp();
        self.refresh_node_summary();
        self.refresh_agent();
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
                self.duts = snap.duts.duts;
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
            if self.selected_dut_id.is_none() {
                self.selected_dut_id = sessions.first().map(|s| s.dut_id.clone());
            }
            self.sessions = sessions;
        }
        if let Ok(ports) = self.core.ports_list() {
            self.ports = ports;
        }
    }

    fn refresh_screen(&mut self) {
        let Some(dut_id) = self.selected_dut_id.clone() else {
            self.screen_text.clear();
            self.screen_seq = 0;
            return;
        };
        if let Ok((screen, seq)) = self.core.session_screen(&dut_id) {
            self.screen_text = screen;
            self.screen_seq = seq;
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

    fn refresh_agent(&mut self) {
        if let Ok(list) = self.core.agent_session_list() {
            self.agent_sessions = list;
        }
        if let Some(dut_id) = self.selected_dut_id.clone()
            && let Ok(entries) = self.core.agent_transcript(&dut_id)
        {
            self.agent_transcript = entries;
        }
    }

    fn poll_tick(&mut self) {
        let mut need_screen = false;
        let mut need_config = false;
        let mut need_agent = false;
        let mut need_reconnect = false;

        if let Some(rx) = self.events.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(ServerEvent::Serial(env)) => {
                        if env.dut_id.as_deref() == self.selected_dut_id.as_deref() {
                            need_screen = true;
                        }
                    }
                    Ok(ServerEvent::ConfigChanged { .. }) => {
                        need_config = true;
                    }
                    Ok(ServerEvent::Alert { item }) => {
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
                    }
                    Ok(ServerEvent::Agent { .. }) => {
                        need_agent = true;
                    }
                    Ok(ServerEvent::DaemonStopping) => {
                        self.core.mark_stale("daemon stopping");
                        need_reconnect = true;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                        need_config = true;
                        need_screen = true;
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

        if need_reconnect {
            self.schedule_reconnect_if_allowed();
        }

        // Background non-interactive reconnect for stale remote targets.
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
        }
        if need_screen || self.tab == ActiveTab::Console {
            self.refresh_screen();
        }
        if need_agent && self.tab == ActiveTab::Agent {
            self.refresh_agent();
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

    fn switch_to_local(&mut self) {
        self.release_active_hold();
        self.switcher_open = false;
        self.remote_modal = None;
        self.active_remote_entry = None;
        self.next_reconnect_at = None;
        self.reconnect_backoff.reset();
        match self.core.connect_local(self.lang.code()) {
            Ok(alerts) => {
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.selected_dut_id = None;
                self.screen_text.clear();
                self.refresh_all();
                self.status_toast = Some(i18n::label("remoteLocalTarget").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Local connect failed: {err}"));
            }
        }
    }

    fn initiate_remote_connect(&mut self, entry: RemoteHostEntry) {
        self.release_active_hold();
        self.switcher_open = false;
        let cached = Self::load_cached_secret(&entry);
        if let Some(creds) = resolve_non_interactive_credentials(&entry, cached) {
            let _ = self.finish_remote_connect(&entry, creds, true);
        } else {
            // Password required: show non-blocking secure modal.
            self.remote_modal = Some(RemoteModal::PasswordPrompt {
                remember: entry.remember_secret,
                entry,
                is_passphrase: false,
                secret: Zeroizing::new(String::new()),
                error: None,
            });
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
                self.selected_dut_id = None;
                self.screen_text.clear();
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

    fn save_new_host(&mut self) {
        match self.host_form.into_entry() {
            Ok(entry) => {
                self.hosts_file.hosts.push(entry);
                if let Err(err) = save_hosts(self.core.local_config_dir(), &self.hosts_file) {
                    self.status_toast = Some(format!("Save hosts.json failed: {err}"));
                } else {
                    self.host_form = HostFormDraft::default();
                    self.status_toast = Some("Saved remote host".to_owned());
                }
            }
            Err(err) => {
                self.status_toast = Some(err);
            }
        }
    }

    fn delete_saved_host(&mut self, host_id: &str) {
        self.hosts_file.hosts.retain(|h| h.id != host_id);
        let store = default_secret_store();
        delete_host_secrets(store.as_ref(), host_id);
        let _ = save_hosts(self.core.local_config_dir(), &self.hosts_file);
    }

    fn is_dut_open(&self, dut_id: &str) -> bool {
        self.sessions.iter().any(|s| s.dut_id == dut_id)
    }

    fn select_dut(&mut self, dut_id: String) {
        self.release_active_hold();
        self.selected_dut_id = Some(dut_id);
        self.refresh_screen();
        self.refresh_node_summary();
        self.refresh_mcp();
        self.refresh_agent();
    }

    fn toggle_selected_session(&mut self) {
        if !self.is_live() {
            return;
        }
        let Some(dut_id) = self.selected_dut_id.clone() else {
            return;
        };
        if self.is_dut_open(&dut_id) {
            match self.core.session_close(&dut_id) {
                Ok(()) => {
                    self.screen_text.clear();
                    self.status_toast = Some(format!("Closed session {dut_id}"));
                }
                Err(err) => self.status_toast = Some(format!("Close failed: {err}")),
            }
        } else {
            let dut = self.duts.iter().find(|d| d.id == dut_id).cloned();
            let demo = dut.as_ref().is_none_or(|d| {
                d.serial.port.is_empty() || d.serial.port.eq_ignore_ascii_case("demo")
            });
            let res = self.core.session_open(
                &dut_id,
                dut.as_ref().map(|d| d.name.as_str()),
                dut.as_ref().map(|d| d.serial.port.as_str()),
                dut.as_ref().map(|d| d.serial.baud),
                demo,
            );
            match res {
                Ok(_) => self.status_toast = Some(format!("Opened session {dut_id}")),
                Err(err) => self.status_toast = Some(format!("Open failed: {err}")),
            }
        }
        self.refresh_sessions_and_ports();
        self.refresh_screen();
    }

    fn add_demo_dut(&mut self) {
        if !self.is_live() {
            return;
        }
        let idx = self.duts.len() + 1;
        let id = format!("dut-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let Ok(dut) = serde_json::from_value::<DutConfig>(serde_json::json!({
            "id": id,
            "name": format!("DUT {idx}"),
            "serial": { "host": "local", "port": "DEMO", "baud": 115_200 }
        })) else {
            return;
        };
        match self.core.config_upsert_dut(&dut, Some(self.duts_revision)) {
            Ok(()) => {
                self.selected_dut_id = Some(id);
                self.refresh_config();
                self.refresh_mcp();
            }
            Err(err) => self.status_toast = Some(format!("Add DUT failed: {err}")),
        }
    }

    fn run_recipe(&mut self, recipe: &str) {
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

    fn start_hold(&mut self, role: &str) {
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

    fn release_active_hold(&mut self) {
        if let Some((dut_id, role)) = self.holding_relay.take() {
            let _ = self.core.relay_hold_stop(&dut_id, &role);
        }
    }

    fn toggle_lan_access(&mut self) {
        if !self.is_live() {
            return;
        }
        let mut next = self.settings.clone();
        next.agent_access.lan_access = !next.agent_access.lan_access;
        if self
            .core
            .config_save_settings(&next, Some(self.settings_revision))
            .is_ok()
        {
            self.refresh_config();
            self.refresh_mcp();
        }
    }

    fn toggle_theme(&mut self) {
        let mut next = self.settings.clone();
        let new_theme = match self.theme_mode {
            ThemeMode::Dark => "light",
            ThemeMode::Light => "dark",
        };
        new_theme.clone_into(&mut next.appearance.theme);
        self.theme_mode = ThemeMode::from_setting(new_theme);
        if self.is_live() {
            let _ = self
                .core
                .config_save_settings(&next, Some(self.settings_revision));
            self.refresh_config();
        }
    }

    fn toggle_language(&mut self) {
        let next_lang = self.lang.toggled();
        next_lang.activate();
        self.lang = next_lang;
        let mut next = self.settings.clone();
        next_lang.code().clone_into(&mut next.appearance.language);
        if self.is_live() {
            let _ = self
                .core
                .config_save_settings(&next, Some(self.settings_revision));
            self.refresh_config();
        }
    }

    fn ack_alert(&mut self, dut_id: &str, source: AlertSource) {
        if self.core.alert_ack(dut_id, source).is_ok() {
            self.alerts
                .retain(|a| !(a.dut_id == dut_id && a.source == source));
        }
    }

    fn handle_key_event(&mut self, event: &KeyDownEvent) {
        let key = event.keystroke.key.as_str();
        let key_char = event.keystroke.key_char.as_deref();

        // Priority 1: Active remote password/TOFU modal captures keyboard exclusively.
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

        // Priority 2: Remote Hosts form input when that tab is active.
        if self.tab == ActiveTab::RemoteHosts {
            if key == "enter" {
                self.save_new_host();
            } else {
                self.host_form.apply_key(key, key_char);
            }
            return;
        }

        // Priority 3: Live serial console forwarding (suppressed when stale).
        if !self.is_live() || self.tab != ActiveTab::Console {
            return;
        }
        let Some(dut_id) = self.selected_dut_id.clone() else {
            return;
        };
        if !self.is_dut_open(&dut_id) {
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
            _ if event.keystroke.modifiers.control && key.len() == 1 => {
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
            self.refresh_screen();
        }
    }

    fn render_header(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let target = self.core.target();
        let host_badge = self.core.host_info().map_or_else(
            || target.label.clone(),
            |h| {
                let lan = h
                    .lan_ip
                    .as_deref()
                    .map_or_else(String::new, |ip| format!(" · {ip}"));
                format!("{} ({}/{}{lan}) ▾", target.label, h.os, h.arch)
            },
        );
        let state_color = match self.core.connection_state() {
            ConnectionState::Live { .. } => p.accent,
            ConnectionState::Connecting => p.warn,
            _ => p.red,
        };

        let tab_btn = |id: &'static str, label_text: String, tab: ActiveTab| {
            let active = self.tab == tab;
            div()
                .id(id)
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if active { p.accent_weak } else { p.rail })
                .text_color(if active { p.accent } else { p.muted })
                .text_xs()
                .child(label_text)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.set_tab(tab);
                        cx.notify();
                    }),
                )
        };

        div()
            .h(px(44.0))
            .w_full()
            .px(px(12.0))
            .bg(p.rail)
            .border_b_1()
            .border_color(p.border)
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(div().text_sm().text_color(p.text).child("Duthub"))
                    .child(
                        div()
                            .id("btn-target-switcher")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(999.0))
                            .bg(if target.is_remote {
                                p.accent_weak
                            } else {
                                p.raised
                            })
                            .border_1()
                            .border_color(if target.is_remote { p.accent } else { p.border })
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(state_color))
                            .child(div().text_xs().text_color(p.text).child(host_badge))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.switcher_open = !this.switcher_open;
                                    if this.switcher_open {
                                        this.hosts_file = load_hosts(this.core.local_config_dir())
                                            .unwrap_or_default();
                                    }
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(tab_btn(
                        "tab-console",
                        i18n::label("connectionTitle").to_owned(),
                        ActiveTab::Console,
                    ))
                    .child(tab_btn(
                        "tab-node",
                        "DutNode".to_owned(),
                        ActiveTab::NodeControl,
                    ))
                    .child(tab_btn("tab-agent", "Agent".to_owned(), ActiveTab::Agent))
                    .child(tab_btn(
                        "tab-mcp",
                        i18n::label("mcpServiceTitle").to_owned(),
                        ActiveTab::Mcp,
                    ))
                    .child(tab_btn(
                        "tab-settings",
                        i18n::label("settingsTitle").to_owned(),
                        ActiveTab::Settings,
                    ))
                    .child(tab_btn(
                        "tab-remote-hosts",
                        i18n::label("remoteHostsTitle").to_owned(),
                        ActiveTab::RemoteHosts,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("btn-lang")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(p.raised)
                            .text_xs()
                            .text_color(p.muted)
                            .cursor_pointer()
                            .child(self.lang.code())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_language();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-theme")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(p.raised)
                            .text_xs()
                            .text_color(p.muted)
                            .cursor_pointer()
                            .child(match self.theme_mode {
                                ThemeMode::Dark => "Dark",
                                ThemeMode::Light => "Light",
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_theme();
                                    cx.notify();
                                }),
                            ),
                    ),
            )
    }

    fn render_remote_banners(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stack = div().flex().flex_col();
        let target = self.core.target();

        // Persistent Herdr/Rex remote target-scope banner whenever connected to a remote server.
        if target.is_remote {
            let host_str = self.core.host_info().map_or_else(
                || target.address.clone().unwrap_or_default(),
                |h| {
                    let lan = h
                        .lan_ip
                        .as_deref()
                        .map_or_else(String::new, |ip| format!(" · {ip}"));
                    format!("{}/{} {}{lan}", h.os, h.arch, h.hostname)
                },
            );
            let scope_text = i18n::message(
                "remoteScopeBanner",
                &[("label", &target.label), ("host", &host_str)],
            );
            stack = stack.child(
                div()
                    .px(px(12.0))
                    .py(px(6.0))
                    .bg(p.accent_weak)
                    .border_b_1()
                    .border_color(p.accent)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(div().text_xs().text_color(p.accent).child(scope_text))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("btn-banner-local")
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(p.raised)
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
                            )
                            .child(
                                div()
                                    .id("btn-banner-hosts")
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteManageHosts"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.set_tab(ActiveTab::RemoteHosts);
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    ),
            );
        }

        // Stale read-only banner when transport dropped.
        if let ConnectionState::Stale { last_error } = self.core.connection_state() {
            let stale_msg = i18n::message("remoteStaleBanner", &[("error", &last_error)]);
            stack = stack.child(
                div()
                    .px(px(12.0))
                    .py(px(6.0))
                    .bg(p.red)
                    .text_color(p.accent_contrast)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().child(stale_msg))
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

    fn render_switcher_drawer(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let current_id = self.core.target().id;
        let mut rows = div().flex().flex_col().gap(px(4.0));

        // Local machine entry
        let is_local = current_id == "local";
        rows = rows.child(
            div()
                .id("switch-local")
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(if is_local { p.accent_weak } else { p.raised })
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_xs()
                        .text_color(if is_local { p.accent } else { p.text })
                        .child(i18n::label("remoteLocalTarget")),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.switch_to_local();
                        cx.notify();
                    }),
                ),
        );

        // Saved remote servers from client-local hosts.json
        for entry in &self.hosts_file.hosts {
            let active = current_id == entry.id;
            let entry_clone = entry.clone();
            rows = rows.child(
                div()
                    .id(SharedString::from(format!("switch-{}", entry.id)))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(if active { p.accent_weak } else { p.raised })
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if active { p.accent } else { p.text })
                                    .child(entry.label.clone()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(entry.address.clone()),
                            ),
                    )
                    .child(div().text_xs().text_color(p.faint).child(format!(
                        "{} · {}",
                        auth_badge(&entry.auth),
                        shell_badge(entry.shell)
                    )))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.initiate_remote_connect(entry_clone.clone());
                            cx.notify();
                        }),
                    ),
            );
        }

        div()
            .px(px(12.0))
            .py(px(8.0))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(i18n::label("remoteSwitchTarget")),
                    )
                    .child(
                        div()
                            .id("btn-switcher-manage")
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(p.accent_weak)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child(i18n::label("remoteManageHosts"))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.set_tab(ActiveTab::RemoteHosts);
                                    cx.notify();
                                }),
                            ),
                    ),
            )
            .child(rows)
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
                host,
                expected,
                presented,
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
                    .child(div().text_xs().text_color(p.text).child(host.clone()))
                    .child(div().text_xs().text_color(p.muted).child(detail))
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
                .px(px(16.0))
                .py(px(12.0))
                .bg(p.backdrop)
                .flex()
                .items_center()
                .justify_center()
                .child(body),
        )
    }

    fn render_remote_hosts_page(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut host_list = div().flex().flex_col().gap(px(8.0));
        if self.hosts_file.hosts.is_empty() {
            host_list = host_list.child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.muted)
                    .child(i18n::label("remoteNoSavedHosts")),
            );
        } else {
            for entry in &self.hosts_file.hosts {
                let entry_connect = entry.clone();
                let delete_id = entry.id.clone();
                host_list = host_list.child(
                    div()
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(p.text)
                                        .child(entry.label.clone()),
                                )
                                .child(div().text_xs().text_color(p.muted).child(format!(
                                    "{}  ·  {}  ·  shell: {}",
                                    entry.address,
                                    auth_badge(&entry.auth),
                                    shell_badge(entry.shell)
                                ))),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("connect-{}", entry.id)))
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(6.0))
                                        .bg(p.accent)
                                        .text_xs()
                                        .text_color(p.accent_contrast)
                                        .cursor_pointer()
                                        .child(i18n::label("remoteConnect"))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                                this.initiate_remote_connect(entry_connect.clone());
                                                cx.notify();
                                            }),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("delete-{}", entry.id)))
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(6.0))
                                        .bg(p.raised)
                                        .text_xs()
                                        .text_color(p.red)
                                        .cursor_pointer()
                                        .child(i18n::label("remoteDelete"))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                                this.delete_saved_host(&delete_id);
                                                cx.notify();
                                            }),
                                        ),
                                ),
                        ),
                );
            }
        }

        let field_box =
            |id: &'static str, title: &'static str, value: String, field: HostFormField| {
                let active = self.host_form.active_field == field;
                div()
                    .id(id)
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(p.term)
                    .border_1()
                    .border_color(if active { p.accent } else { p.border })
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(div().text_xs().text_color(p.faint).child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.text)
                            .child(if value.is_empty() {
                                "…".to_owned()
                            } else {
                                value
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.host_form.active_field = field;
                            cx.notify();
                        }),
                    )
            };

        let auth_label = match self.host_form.auth_kind {
            AuthKindChoice::Agent => "SSH Agent / Default Keys",
            AuthKindChoice::KeyFile => "Private Key File",
            AuthKindChoice::Password => "Password",
        };

        div()
            .flex_1()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.text)
                            .child(i18n::label("remoteHostsTitle")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(i18n::label("remoteLocalScopeNote")),
                    ),
            )
            .child(host_list)
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.accent)
                            .child(i18n::label("remoteAddHost")),
                    )
                    .child(field_box(
                        "field-host-label",
                        i18n::label("remoteLabelField"),
                        self.host_form.label.clone(),
                        HostFormField::Label,
                    ))
                    .child(field_box(
                        "field-host-addr",
                        i18n::label("remoteAddressField"),
                        self.host_form.address.clone(),
                        HostFormField::Address,
                    ))
                    .when(self.host_form.auth_kind == AuthKindChoice::KeyFile, |el| {
                        el.child(field_box(
                            "field-host-key",
                            i18n::label("remoteKeyPathField"),
                            self.host_form.key_path.clone(),
                            HostFormField::KeyPath,
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("btn-cycle-auth")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(format!(
                                        "{}: {auth_label}",
                                        i18n::label("remoteAuthField")
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.host_form.cycle_auth();
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-cycle-shell")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.raised)
                                    .text_xs()
                                    .text_color(p.text)
                                    .cursor_pointer()
                                    .child(format!(
                                        "{}: {}",
                                        i18n::label("remoteShellField"),
                                        shell_badge(self.host_form.shell)
                                    ))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.host_form.cycle_shell();
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-save-host")
                                    .ml_auto()
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_xs()
                                    .text_color(p.accent_contrast)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteSaveHost"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.save_new_host();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    ),
            )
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
                    .py(px(6.0))
                    .bg(p.red)
                    .text_color(p.accent_contrast)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(format!("[{}] {} — {}", item.dut_id, title, detail))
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

    fn render_sidebar(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div().flex().flex_col().gap(px(4.0));
        for dut in &self.duts {
            let selected = self.selected_dut_id.as_deref() == Some(dut.id.as_str());
            let open = self.is_dut_open(&dut.id);
            let dut_id = dut.id.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("dut-row-{}", dut.id)))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if selected { p.raised } else { p.sidebar })
                    .border_1()
                    .border_color(if selected { p.accent } else { p.line })
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().w(px(7.0)).h(px(7.0)).rounded(px(4.0)).bg(if open {
                                p.accent
                            } else {
                                p.faint
                            }))
                            .child(div().text_sm().text_color(p.text).child(dut.name.clone())),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{} @ {}", dut.serial.port, dut.serial.baud)),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.select_dut(dut_id.clone());
                            cx.notify();
                        }),
                    ),
            );
        }

        let conflict_count = self.node_conflicts.len();
        div()
            .w(px(236.0))
            .h_full()
            .p(px(10.0))
            .bg(p.sidebar)
            .border_r_1()
            .border_color(p.border)
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().text_color(p.muted).child("DUT NODES"))
                    .child(
                        div()
                            .id("btn-add-dut")
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(p.accent_weak)
                            .text_xs()
                            .text_color(p.accent)
                            .cursor_pointer()
                            .child("+ DUT")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.add_demo_dut();
                                    cx.notify();
                                }),
                            ),
                    ),
            )
            .when(conflict_count > 0, |el| {
                let count_str = conflict_count.to_string();
                el.child(
                    div()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(p.warn)
                        .text_xs()
                        .text_color(p.accent_contrast)
                        .child(i18n::message(
                            "nodeConflictsBadge",
                            &[("count", &count_str)],
                        )),
                )
            })
            .child(list)
            .child(
                div()
                    .mt_auto()
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(p.line)
                    .text_xs()
                    .text_color(p.faint)
                    .child(format!("Host ports: {}", self.ports.len())),
            )
    }

    fn render_console_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self
            .selected_dut_id
            .as_deref()
            .is_some_and(|id| self.is_dut_open(id));

        let screen_body = if self.screen_text.trim().is_empty() {
            if open {
                "(session open — waiting for serial output)".to_owned()
            } else {
                "Select a DUT and click Open to attach to the daemon serial session.".to_owned()
            }
        } else {
            self.screen_text.clone()
        };

        let cap_summary = self.node_summary.as_ref().map(|s| {
            let caps: Vec<String> = s.capabilities.iter().map(|c| format!("{c:?}")).collect();
            format!("Capabilities: {}", caps.join(" · "))
        });

        div()
            .flex_1()
            .h_full()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("btn-toggle-session")
                            .px(px(12.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(if open { p.red } else { p.accent })
                            .text_color(p.accent_contrast)
                            .text_xs()
                            .cursor_pointer()
                            .child(if open { "Close" } else { "Open" })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_selected_session();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-reboot")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.raised)
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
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
                            .id("btn-hold-power")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(if self.holding_relay.is_some() {
                                p.warn
                            } else {
                                p.raised
                            })
                            .border_1()
                            .border_color(p.border)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
                            .child("Hold Power Key")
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
                    .when_some(cap_summary, |el, caps| {
                        el.child(div().text_xs().text_color(p.muted).child(caps))
                    })
                    .child(
                        div()
                            .ml_auto()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("seq {}", self.screen_seq)),
                    ),
            )
            .child(
                div()
                    .id("serial-viewport")
                    .flex_1()
                    .w_full()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.term)
                    .border_1()
                    .border_color(p.border)
                    .text_sm()
                    .text_color(if self.is_live() { p.term_fg } else { p.muted })
                    .child(screen_body),
            )
    }

    fn render_node_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let summary_text = self.node_summary.as_ref().map_or_else(
            || "Select a DUT to inspect its unified DutNode topology.".to_owned(),
            |s| {
                serde_json::to_string_pretty(s)
                    .unwrap_or_else(|_| format!("{} ({})", s.name, s.dut_id))
            },
        );
        let recipe_btn = |id: &'static str, label_text: &'static str, recipe: &'static str| {
            div()
                .id(id)
                .px(px(12.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(p.raised)
                .border_1()
                .border_color(p.border)
                .text_xs()
                .text_color(p.text)
                .cursor_pointer()
                .child(label_text)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.run_recipe(recipe);
                        cx.notify();
                    }),
                )
        };

        div()
            .flex_1()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(recipe_btn("rcp-reboot", "Reboot", "reboot"))
                    .child(recipe_btn("rcp-maskrom", "Enter MaskROM", "enter_maskrom"))
                    .child(recipe_btn("rcp-loader", "Enter Loader", "enter_loader"))
                    .child(recipe_btn("rcp-flash", "Flash & Boot", "flash_boot")),
            )
            .child(
                div()
                    .flex_1()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.text)
                    .child(summary_text),
            )
    }

    fn render_mcp_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let lan_enabled = self
            .mcp_status
            .as_ref()
            .map_or(self.settings.agent_access.lan_access, |s| s.lan_access);
        let host_display = self
            .mcp_status
            .as_ref()
            .and_then(|s| s.advertised_host.clone())
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let port_display = self
            .mcp_status
            .as_ref()
            .map_or(self.settings.agent_access.http_port, |s| s.main_port);
        let snippet = self
            .mcp_export
            .as_ref()
            .map_or_else(|| "{}".to_owned(), |e| e.config_json.clone());
        let snippet_for_copy = snippet.clone();

        div()
            .flex_1()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().text_sm().text_color(p.text).child(format!(
                        "Endpoint: http://{host_display}:{port_display}/mcp"
                    )))
                    .child(
                        div()
                            .id("btn-toggle-lan")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(if lan_enabled { p.accent_weak } else { p.raised })
                            .text_xs()
                            .text_color(if lan_enabled { p.accent } else { p.muted })
                            .cursor_pointer()
                            .child(if lan_enabled {
                                "LAN Access: ON"
                            } else {
                                "LAN Access: OFF"
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_lan_access();
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-copy-mcp")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.accent)
                            .text_xs()
                            .text_color(p.accent_contrast)
                            .cursor_pointer()
                            .child("Copy .mcp.json")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        snippet_for_copy.clone(),
                                    ));
                                    this.status_toast = Some("Copied .mcp.json".to_owned());
                                    cx.notify();
                                }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.term)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.term_fg)
                    .child(snippet),
            )
    }

    fn render_agent_view(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let dut_id = self.selected_dut_id.clone();
        let active_status = dut_id.as_deref().and_then(|id| {
            self.agent_sessions
                .iter()
                .find(|s| s.dut_id == id)
                .map(|s| s.status.clone())
        });
        let transcript_text = if self.agent_transcript.is_empty() {
            "No Agent transcript entries yet for this DUT on the target daemon.".to_owned()
        } else {
            self.agent_transcript
                .iter()
                .map(|e| format!("[{}] {}", e.kind, e.text))
                .collect::<Vec<_>>()
                .join("\n")
        };

        div()
            .flex_1()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().text_sm().text_color(p.text).child(format!(
                        "Hosted Agent ({}): {}",
                        self.core.target().label,
                        active_status.as_deref().unwrap_or("stopped")
                    )))
                    .child(
                        div()
                            .id("btn-agent-start")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.accent)
                            .text_xs()
                            .text_color(p.accent_contrast)
                            .cursor_pointer()
                            .child("Start")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    if let Some(id) = this.selected_dut_id.clone() {
                                        if let Err(err) = this.core.agent_session_start(&id) {
                                            this.status_toast =
                                                Some(format!("Agent start failed: {err}"));
                                        }
                                        this.refresh_agent();
                                        cx.notify();
                                    }
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-agent-stop")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(p.raised)
                            .text_xs()
                            .text_color(p.text)
                            .cursor_pointer()
                            .child("Stop")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    if let Some(id) = this.selected_dut_id.clone() {
                                        let _ = this.core.agent_session_stop(&id);
                                        this.refresh_agent();
                                        cx.notify();
                                    }
                                }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.text)
                    .child(transcript_text),
            )
    }

    fn render_settings_view(&self, p: &Palette) -> impl IntoElement {
        let status = self.core.daemon_status().ok();
        let details = format!(
            "Target: {}\nLanguage: {}\nTheme: {}\nMCP Enabled: {}\nMCP LAN Access: {}\nMCP Port: {}\nDaemon Revision: {}\nActive Sessions: {}\nConnected Clients: {}",
            self.core.target().label,
            self.settings.appearance.language,
            self.settings.appearance.theme,
            self.settings.agent_access.enabled,
            self.settings.agent_access.lan_access,
            self.settings.agent_access.http_port,
            self.settings_revision,
            status.as_ref().map_or(0, |s| s.active_sessions),
            status.as_ref().map_or(0, |s| s.connected_clients),
        );
        div().flex_1().p(px(16.0)).child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .text_sm()
                .text_color(p.text)
                .child(details),
        )
    }
}

impl Focusable for Workbench {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Workbench {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frames.fetch_add(1, Ordering::Relaxed);
        let p = self.palette();

        let main_pane = match self.tab {
            ActiveTab::Console => self.render_console_view(p, cx).into_any_element(),
            ActiveTab::NodeControl => self.render_node_view(p, cx).into_any_element(),
            ActiveTab::Agent => self.render_agent_view(p, cx).into_any_element(),
            ActiveTab::Mcp => self.render_mcp_view(p, cx).into_any_element(),
            ActiveTab::Settings => self.render_settings_view(p).into_any_element(),
            ActiveTab::RemoteHosts => self.render_remote_hosts_page(p, cx).into_any_element(),
        };

        div()
            .id("workbench-root")
            .track_focus(&self.focus)
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _w, cx| {
                this.handle_key_event(event);
                cx.notify();
            }))
            .child(self.render_header(p, cx))
            .when(self.switcher_open, |el| {
                el.child(self.render_switcher_drawer(p, cx))
            })
            .child(self.render_remote_banners(p, cx))
            .child(self.render_alerts(p, cx))
            .when_some(
                self.render_remote_modal(p, cx),
                gpui_kit::ParentElement::child,
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .child(self.render_sidebar(p, cx))
                    .child(main_pane),
            )
            .when_some(self.status_toast.clone(), |el, toast| {
                el.child(
                    div()
                        .h(px(26.0))
                        .px(px(12.0))
                        .bg(p.rail)
                        .border_t_1()
                        .border_color(p.border)
                        .flex()
                        .items_center()
                        .text_xs()
                        .text_color(p.muted)
                        .child(toast),
                )
            })
    }
}
