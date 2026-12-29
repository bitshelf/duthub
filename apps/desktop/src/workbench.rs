//! Thin GPUI workbench view driven exclusively by [`crate::core_handle::CoreHandle`].
//!
//! Zero direct hardware, serial, MCP, or Agent ownership: every operation is
//! dispatched as a typed RPC to the connected local or SSH-remote `duthubd`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use duthub_core::alerts::{AlertItem, AlertLevel, AlertSource};
use duthub_core::ipc::{
    GarbleLevel, SERIAL_CONNECTED_NOTICE, SERIAL_OPEN_FAILED_REASON_PREFIX, UiEvent,
};
use duthub_core::keys::default_secret_store;
use duthub_core::model::{DutConfig, DutsFile, SettingsFile};
use duthub_core::node::DutNodeSummary;
use duthub_proto::ServerEvent;
use duthub_proto::dto::{
    AgentSessionSummaryDto, ExportedClientConfigDto, McpStatusDto, PortInfoDto, SessionSummaryDto,
    ToolStatusDto, TranscriptEntryDto,
};
use duthub_remote::{
    ConnectionState, HostsFile, ReconnectBackoff, RemoteHostEntry, SecretString, SshCredentials,
    delete_host_secrets, load_host_password, load_hosts, save_host_password, save_hosts,
};
use gpui_kit::component::Disableable;
use gpui_kit::component::WindowExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::command::{Command, CommandItem, CommandState};
use gpui_kit::component::notification::Notification;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyWindowHandle, AppContext, Context, DragMoveEvent, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    TestSupportExt, UniformListScrollHandle, Window, WindowControlArea, div, img, px,
};
use serde_json::Value;
use tokio::sync::broadcast;
use zeroize::Zeroizing;

use crate::alert_text::localize_alert;
use crate::core_handle::{CoreHandle, TargetIdentity};
use crate::find::TerminalFind;
use crate::highlight::{CompiledRule, compile_prompt_rules};
use crate::i18n::{self, Lang};
use crate::icons::{icon, kit_icon};
use crate::inputs::{FormInputs, In};
use crate::monitor_window::{FloatWindow, FramePump};
use crate::pages::{
    CENTER_PANE_MIN_WIDTH, ConnectionUiState, PaneDivider, SettingsUiState, render_connection,
    workspace_pane_widths,
};
use crate::prewarm::{PrewarmKey, PrewarmState};
use crate::remote_ui::{
    HostFormDraft, RemoteModal, auth_badge, build_connect_options, can_auto_reconnect,
    masked_secret, next_backoff_ms, resolve_non_interactive_credentials, shell_badge,
};
use crate::settings_overlay::{SettingsPage, render_settings_overlay};
use crate::side_panel::{SidePanelState, ToolPanel, bound_sources};
use crate::switcher::{SwitcherItem, SwitcherState, local_computer_name};
use crate::terminal_view::{CellWidthCache, TerminalBuffer};
use crate::theme::{self, Palette, ThemeMode};
use crate::tray::{
    TrayEvent, TrayHandle, TrayNotification, TrayOptions, install_for_window,
    notify_level_for_alert,
};
use crate::tray_ui::{CloseDisposition, CloseStep, close_disposition, close_plan};

/// Thin GPUI desktop workbench view.
#[expect(
    clippy::struct_excessive_bools,
    reason = "top-level GPUI view tracks independent modal, search, and focus flags"
)]
pub struct Workbench {
    pub(crate) core: Arc<CoreHandle>,
    events: Option<broadcast::Receiver<ServerEvent>>,
    pub(crate) focus: FocusHandle,
    pub(crate) focus_pending: bool,
    frames: Arc<AtomicUsize>,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) applied_theme_mode: Option<ThemeMode>,
    pub(crate) lang: Lang,
    pub(crate) settings: SettingsFile,
    pub(crate) settings_revision: u64,
    pub(crate) duts_file: DutsFile,
    pub(crate) duts: Vec<DutConfig>,
    pub(crate) duts_revision: u64,
    sessions: Vec<SessionSummaryDto>,
    pub(crate) ports: Vec<PortInfoDto>,
    /// Open DUT tabs in the titlebar; `active_tab_dut == None` shows the clean Home canvas.
    pub(crate) open_tabs: Vec<String>,
    pub(crate) active_tab_dut: Option<String>,
    pub(crate) selected_dut_id: Option<String>,
    pub(crate) terminals: HashMap<String, TerminalBuffer>,
    pub(crate) compiled_highlight_rules: Vec<CompiledRule>,
    pub(crate) find: TerminalFind,
    pub(crate) form: FormInputs,
    pub(crate) conn: ConnectionUiState,
    pub(crate) terminal_scroll: UniformListScrollHandle,
    pub(crate) term_grid: Option<(usize, usize)>,
    pub(crate) terminal_ctx: Option<(f32, f32)>,
    pub(crate) copy_flash_gen: u64,
    pub(crate) typing_solid_gen: u64,
    pub(crate) last_terminal_key_at: Option<Instant>,
    pub(crate) system_blink_ms: Option<u32>,
    pub(crate) smooth_scroll_main: crate::terminal_panel::SmoothScrollState,
    pub(crate) smooth_scroll_shell: crate::terminal_panel::SmoothScrollState,
    pub(crate) wheel_autoscroll: Option<crate::terminal_panel::WheelAutoscroll>,
    pub(crate) wheel_autoscroll_gen: u64,
    pub(crate) selection_drag_scroll: Option<crate::terminal_panel::SelectionDragScroll>,
    pub(crate) selection_drag_scroll_gen: u64,
    pub(crate) cell_width_cache: std::cell::RefCell<CellWidthCache>,
    node_summary: Option<DutNodeSummary>,
    pub(crate) mcp_status: Option<McpStatusDto>,
    pub(crate) mcp_export: Option<ExportedClientConfigDto>,
    pub(crate) agent_sessions: Vec<AgentSessionSummaryDto>,
    pub(crate) agent_transcript: Vec<TranscriptEntryDto>,
    pub(crate) active_agent_domain_id: Option<String>,
    pub(crate) home_domain_filter: Option<String>,
    pub(crate) adb_devices: Vec<Value>,
    adb_refresh_pending: bool,
    adb_refresh_inflight: bool,
    pub(crate) target_generation: u64,
    pub(crate) tools_status: Vec<ToolStatusDto>,
    pub(crate) alerts: Vec<AlertItem>,
    pub(crate) active_alert_dialog: Option<(String, AlertSource)>,
    pub(crate) pending_toasts: Vec<String>,
    pub(crate) active_relay_holds: BTreeMap<(String, String), u8>,
    pub(crate) manual_control: bool,
    pub(crate) status_toast: Option<String>,
    last_write_error_toast_at: Option<Instant>,
    last_write_error_refresh: HashMap<String, Instant>,
    // Full-window Settings overlay
    pub(crate) settings_overlay: Option<SettingsPage>,
    pub(crate) settings_ui: SettingsUiState,
    pub(crate) settings_search: String,
    // Herdr-style Local / Remote target switcher & client-local host registry
    pub(crate) local_hostname: String,
    pub(crate) hosts_file: HostsFile,
    active_remote_entry: Option<RemoteHostEntry>,
    pub(crate) switcher: SwitcherState,
    pub(crate) host_form: HostFormDraft,
    pub(crate) host_form_open: bool,
    remote_modal: Option<RemoteModal>,
    reconnect_backoff: ReconnectBackoff,
    next_reconnect_at: Option<Instant>,
    // System tray & taskbar flash lifecycle
    self_test: bool,
    pub(crate) main_window: Option<AnyWindowHandle>,
    pub(crate) frame_pump: FramePump,
    pub(crate) prewarm: PrewarmState,
    pub(crate) float_window: Option<FloatWindow>,
    pub(crate) float_open_task: Option<gpui_kit::Task<()>>,
    pub(crate) monitor_topmost: bool,
    pub(crate) side_panel: SidePanelState,
    tray: Option<TrayHandle>,
    tray_failed: bool,
    tray_tooltip: String,
    close_hook_installed: bool,
    hidden_to_tray: bool,
    pub(crate) quitting: bool,
    menu_open: bool,
    exit_completed: Option<Arc<AtomicBool>>,
    watchdog_armed: Arc<AtomicBool>,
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
        let event_notify = core.event_notify();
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
            theme_mode: ThemeMode::default(),
            applied_theme_mode: Some(ThemeMode::default()),
            lang: Lang::current(),
            settings: duthub_core::store::default_settings(),
            settings_revision: 0,
            duts_file: duthub_core::store::default_duts(),
            duts: Vec::new(),
            duts_revision: 0,
            sessions: Vec::new(),
            ports: Vec::new(),
            open_tabs: Vec::new(),
            active_tab_dut: None,
            selected_dut_id: None,
            terminals: HashMap::new(),
            compiled_highlight_rules: compile_prompt_rules(&[]),
            find: TerminalFind::default(),
            form: FormInputs::default(),
            conn: ConnectionUiState::default(),
            terminal_scroll: UniformListScrollHandle::new(),
            term_grid: None,
            terminal_ctx: None,
            copy_flash_gen: 0,
            typing_solid_gen: 0,
            last_terminal_key_at: None,
            system_blink_ms: duthub_platform::window::system_caret_blink_interval_ms(),
            smooth_scroll_main: crate::terminal_panel::SmoothScrollState::default(),
            smooth_scroll_shell: crate::terminal_panel::SmoothScrollState::default(),
            wheel_autoscroll: None,
            wheel_autoscroll_gen: 0,
            selection_drag_scroll: None,
            selection_drag_scroll_gen: 0,
            cell_width_cache: std::cell::RefCell::new(HashMap::new()),
            node_summary: None,
            mcp_status: None,
            mcp_export: None,
            agent_sessions: Vec::new(),
            agent_transcript: Vec::new(),
            active_agent_domain_id: None,
            home_domain_filter: None,
            adb_devices: Vec::new(),
            adb_refresh_pending: false,
            adb_refresh_inflight: false,
            target_generation: 0,
            tools_status: Vec::new(),
            alerts: initial_alerts,
            active_alert_dialog: None,
            pending_toasts: Vec::new(),
            active_relay_holds: BTreeMap::new(),
            manual_control: false,
            status_toast: None,
            last_write_error_toast_at: None,
            last_write_error_refresh: HashMap::new(),
            settings_overlay: None,
            settings_ui: SettingsUiState::default(),
            settings_search: String::new(),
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
            main_window: None,
            frame_pump: FramePump::default(),
            prewarm: PrewarmState::default(),
            float_window: None,
            float_open_task: None,
            monitor_topmost: true,
            side_panel: SidePanelState::default(),
            tray: None,
            tray_failed: false,
            tray_tooltip: String::new(),
            close_hook_installed: false,
            hidden_to_tray: false,
            quitting: false,
            menu_open: false,
            exit_completed: None,
            watchdog_armed: Arc::new(AtomicBool::new(false)),
        };
        crate::terminal_panel::ensure_terminal_keybindings(cx);
        view.refresh_startup_critical();
        view.sync_brand_theme(cx);
        view.spawn_startup_hydration(cx);

        // Task A: Wake the UI immediately whenever daemon events (including serial echo) arrive.
        cx.spawn(async move |weak, cx| {
            loop {
                event_notify.notified().await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.quitting {
                            return false;
                        }
                        if this.drain_daemon_events(cx) {
                            cx.notify();
                        }
                        !this.quitting
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        // Task B: 33 ms housekeeping loop for tray polling, reconnect timers, and media/side-panel tasks.
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.quitting {
                            return false;
                        }
                        if this.poll_housekeeping(cx) {
                            cx.notify();
                        }
                        !this.quitting
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        view
    }

    #[must_use]
    pub(crate) fn with_exit_completed(mut self, flag: Arc<AtomicBool>) -> Self {
        self.exit_completed = Some(flag);
        self
    }

    pub(crate) fn palette(&self) -> &'static Palette {
        self.theme_mode.palette()
    }

    pub(crate) fn sync_brand_theme(&mut self, cx: &mut Context<Self>) {
        if self.applied_theme_mode != Some(self.theme_mode) {
            theme::apply_brand(cx, self.theme_mode);
            self.applied_theme_mode = Some(self.theme_mode);
            self.sync_float_palette(cx);
        }
    }

    pub(crate) fn sync_cursor_hide_mode(&self, cx: &mut Context<Self>) {
        let wanted = if self.settings.serial.hide_mouse_while_typing {
            gpui_kit::CursorHideMode::OnTyping
        } else {
            gpui_kit::CursorHideMode::Never
        };
        if cx.cursor_hide_mode() != wanted {
            cx.set_cursor_hide_mode(wanted);
        }
    }

    pub(crate) fn is_live(&self) -> bool {
        matches!(self.core.connection_state(), ConnectionState::Live { .. })
    }

    pub(crate) fn effective_font_size(&self) -> f32 {
        self.settings
            .terminal
            .font_size
            .unwrap_or(12.5)
            .clamp(9.0, 24.0)
    }

    pub(crate) fn effective_font_family(&self) -> SharedString {
        SharedString::from(
            self.settings
                .terminal
                .font_family
                .clone()
                .unwrap_or_else(|| theme::MONO_FONT.to_owned()),
        )
    }

    pub(crate) fn open_settings_page(&mut self, page: SettingsPage) {
        self.release_all_holds();
        self.cancel_scroll_sessions();
        // Deferred dropdown popups paint above this overlay, so dismiss them before covering the workbench.
        self.form.close_dropdown();
        self.switcher.close();
        self.settings_overlay = Some(page);
        self.host_form_open = false;
        // Move focus off the terminal so Escape closes the overlay instead of
        // being forwarded to the device.
        self.focus_pending = true;
        match page {
            SettingsPage::Domains => {
                self.settings_ui.domains_loaded = false;
            }
            SettingsPage::Agent => {
                self.refresh_agent();
            }
            SettingsPage::Mcp => {
                self.settings_ui.domains_loaded = false;
                self.refresh_mcp();
            }
            SettingsPage::UsbDebug => {
                self.refresh_tools_status();
                self.request_adb_refresh();
            }
            SettingsPage::ToolDownloads => {
                self.refresh_tools_status();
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
        self.release_all_holds();
        self.form.close_dropdown();
        self.settings_overlay = None;
        self.clear_settings_search();
        self.host_form_open = false;
        self.focus_pending = true;
    }

    fn toggle_host_switcher(&mut self) {
        // Dismiss deferred dropdowns and any open settings overlay so they
        // never stay active alongside the switcher popover.
        self.cancel_scroll_sessions();
        self.form.close_dropdown();
        self.switcher.toggle();
        if self.switcher.open && self.settings_overlay.is_some() {
            self.close_settings();
        }
        self.focus_pending = true;
    }

    /// Clear the Settings sidebar search and its draft so reopening starts clean.
    pub(crate) fn clear_settings_search(&mut self) {
        self.settings_search.clear();
        self.form.drafts.remove(&In::CfgSearch);
    }

    /// Open the first matching Settings entry for the current query.
    pub(crate) fn open_first_setting_search_result(&mut self, cx: &mut Context<Self>) {
        if let Some(entry) = crate::settings_search::search(&self.settings_search).first() {
            self.open_settings_page(entry.page);
            cx.notify();
        }
    }

    /// Refresh all state from the connected `duthubd`.
    pub fn refresh_all(&mut self) {
        self.refresh_startup_critical();
        self.refresh_ports_only();
        self.refresh_mcp();
        self.refresh_agent();
        self.refresh_tools_status();
    }

    /// Synchronously hydrate only first-frame critical workbench state on startup.
    /// Secondary panels (ports, MCP, agent, tool downloads) are loaded off-thread so
    /// the main window opens without waiting on slow I/O or tool discovery.
    fn refresh_startup_critical(&mut self) {
        self.refresh_config();
        self.refresh_sessions_only();
        if let Some(dut_id) = self.active_tab_dut.clone() {
            self.refresh_screen_for(&dut_id);
        }
        self.refresh_node_summary();
        self.refresh_lease_status();
    }

    fn refresh_lease_status(&mut self) {
        if self.is_live() {
            let query_dut = self
                .active_tab_dut
                .as_deref()
                .or_else(|| self.duts.first().map(|d| d.id.as_str()))
                .unwrap_or("global");
            if let Ok(lease) = self.core.lease_status(query_dut) {
                self.manual_control = lease.manual_control;
                if !lease.dut_id.is_empty() && lease.dut_id != "global" {
                    self.conn.lease_cache.insert(lease.dut_id.clone(), lease);
                }
            }
        } else {
            self.manual_control = false;
        }
    }

    /// Surface an async or sync `session.write` rejection without blocking keystrokes.
    pub(crate) fn handle_serial_write_error(
        &mut self,
        dut_id: &str,
        err_msg: &str,
        cx: &mut Context<Self>,
    ) {
        let should_refresh = self
            .last_write_error_refresh
            .get(dut_id)
            .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(2));
        if should_refresh {
            self.last_write_error_refresh
                .insert(dut_id.to_owned(), Instant::now());
            self.refresh_connection_runtime_info(dut_id, cx);
        }
        let cached_phase = self.conn.lease_cache.get(dut_id).map(|l| l.phase.as_str());
        // Suppress write-blocked popups during normal protected operations such as flashing.
        if err_msg.contains("protected")
            || err_msg.contains("Protected")
            || cached_phase == Some("protected")
        {
            return;
        }
        let should_toast = self
            .last_write_error_toast_at
            .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(2));
        if should_toast {
            self.last_write_error_toast_at = Some(Instant::now());
            let msg = if err_msg.contains("held by") || err_msg.contains("Busy") {
                i18n::message("serialWriteBlockedBusy", &[("detail", err_msg)])
            } else {
                err_msg.to_owned()
            };
            self.status_toast = Some(msg);
        }
    }

    fn spawn_startup_hydration(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() || self.quitting {
            return;
        }
        let core = self.core.clone();
        let generation = self.target_generation;
        let active_domain = self.active_agent_domain();
        let dut_ids: Vec<String> = self.duts.iter().map(|d| d.id.clone()).collect();
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let ports = core.ports_list().ok();
                    let mcp_status = core.mcp_status().ok();
                    let mcp_export = core.mcp_export_config(None).ok();
                    let domains = core.domain_list().ok();
                    let agent_sessions = core.agent_session_list().ok();
                    let agent_transcript = core.agent_transcript(&active_domain).ok();
                    let tools_status = core.tools_status().ok();
                    let leases: Vec<_> = dut_ids
                        .into_iter()
                        .filter_map(|id| core.lease_status(&id).ok())
                        .collect();
                    (
                        ports,
                        mcp_status,
                        mcp_export,
                        domains,
                        agent_sessions,
                        agent_transcript,
                        tools_status,
                        leases,
                    )
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.quitting || this.target_generation != generation {
                    return;
                }
                let (
                    ports,
                    mcp_status,
                    mcp_export,
                    domains,
                    agent_sessions,
                    agent_transcript,
                    tools_status,
                    leases,
                ) = loaded;
                if let Some(ports) = ports {
                    this.ports = ports;
                }
                if mcp_status.is_some() {
                    this.mcp_status = mcp_status;
                }
                if mcp_export.is_some() {
                    this.mcp_export = mcp_export;
                }
                if let Some(list) = domains {
                    this.settings_ui.domains_cache = list;
                    this.settings_ui.domains_loaded = true;
                }
                if let Some(list) = agent_sessions {
                    this.agent_sessions = list;
                }
                if let Some(entries) = agent_transcript {
                    this.agent_transcript = entries;
                }
                if let Some(tools) = tools_status {
                    this.tools_status = tools;
                }
                for lease in leases {
                    this.manual_control = lease.manual_control;
                    this.conn.lease_cache.insert(lease.dut_id.clone(), lease);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn refresh_config(&mut self) {
        match self.core.config_get() {
            Ok(snap) => {
                self.theme_mode = ThemeMode::from_setting(&snap.settings.appearance.theme);
                self.lang = Lang::from_setting(&snap.settings.appearance.language);
                self.lang.activate();
                self.settings = snap.settings;
                if self.settings.tools.capture.pre_warm_on_start {
                    self.prewarm.request();
                }
                self.compiled_highlight_rules =
                    compile_prompt_rules(&self.settings.serial.highlight_rules);
                self.settings_revision = snap.settings_revision;
                self.duts.clone_from(&snap.duts.duts);
                self.duts_file = snap.duts;
                self.duts_revision = snap.duts_revision;
                self.conn.agents = snap.agents;
                self.conn.agents_revision = snap.agents_revision;
                self.conn.bindings = snap.bindings;
                self.conn.bindings_revision = snap.bindings_revision;
                self.conn.dut_mcp_export_cache.clear();
                if self.selected_dut_id.is_none()
                    || !self
                        .duts
                        .iter()
                        .any(|d| Some(d.id.as_str()) == self.selected_dut_id.as_deref())
                {
                    self.selected_dut_id = self.duts.first().map(|d| d.id.clone());
                }
                if !self.conn.dirty {
                    self.conn.editing_dut = self
                        .selected_dut_id
                        .as_deref()
                        .and_then(|id| self.duts.iter().find(|d| d.id == id))
                        .cloned();
                }
            }
            Err(err) => {
                self.status_toast = Some(format!("config.get: {err}"));
            }
        }
    }

    pub(crate) fn has_open_session(&self, dut_id: &str) -> bool {
        self.sessions.iter().any(|s| s.dut_id == dut_id)
    }

    fn refresh_sessions_only(&mut self) {
        if let Ok(sessions) = self.core.session_list() {
            for s in &sessions {
                if !self.open_tabs.contains(&s.dut_id) && self.duts.iter().any(|d| d.id == s.dut_id)
                {
                    self.open_tabs.push(s.dut_id.clone());
                }
            }
            self.sessions = sessions;
        }
    }

    fn refresh_ports_only(&mut self) {
        if let Ok(ports) = self.core.ports_list() {
            self.ports = ports;
        }
    }

    pub(crate) fn refresh_sessions_and_ports(&mut self) {
        self.refresh_sessions_only();
        self.refresh_ports_only();
    }

    pub(crate) fn refresh_screen_for(&mut self, dut_id: &str) {
        if let Ok(payload) = self.core.session_screen_full(dut_id) {
            let buf = self.terminals.entry(dut_id.to_owned()).or_default();
            if buf.line_ending.is_empty() {
                buf.line_ending = "lf";
            }
            if buf.min_seq > 0 && payload.seq <= buf.min_seq {
                return;
            }
            buf.screen_text = payload.screen_text;
            if let Some(snap) = payload.snapshot {
                buf.update_snapshot(payload.seq, snap);
            }
            if !payload.recent_chunks.is_empty() {
                buf.merge_chunks(payload.recent_chunks);
            }
            buf.seq = buf.seq.max(payload.seq);
        }
    }

    fn refresh_node_summary(&mut self) {
        let Some(dut_id) = self.selected_dut_id.clone() else {
            self.node_summary = None;
            return;
        };
        self.node_summary = self.core.node_describe(&dut_id).ok();
    }

    pub(crate) fn refresh_mcp(&mut self) {
        self.conn.dut_mcp_export_cache.clear();
        self.settings_ui.domain_mcp_export_cache.clear();
        self.mcp_status = self.core.mcp_status().ok();
        self.mcp_export = self.core.mcp_export_config(None).ok();
    }

    /// Refresh `mcp_status` (including live LAN and overlay VPN interfaces) off-thread.
    pub(crate) fn spawn_refresh_mcp_status(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() || self.quitting {
            return;
        }
        let core = self.core.clone();
        let generation = self.target_generation;
        cx.spawn(async move |weak, cx| {
            let status = cx
                .background_executor()
                .spawn(async move { core.mcp_status().ok() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.quitting || this.target_generation != generation {
                    return;
                }
                if let Some(status) = status {
                    this.mcp_status = Some(status);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Return the `duthub` executable path and optional non-default `--config-dir` for `mcp-stdio`.
    #[must_use]
    pub(crate) fn resolved_stdio_command(&self) -> (String, Option<String>) {
        let cmd = self
            .mcp_status
            .as_ref()
            .and_then(|s| s.stdio_command.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if self.core.target().address.is_none() {
                    std::env::current_exe()
                        .ok()
                        .map_or_else(|| "duthub".to_owned(), |p| p.display().to_string())
                } else {
                    "duthubd".to_owned()
                }
            });
        let cfg_dir = self
            .mcp_status
            .as_ref()
            .and_then(|s| s.stdio_config_dir.clone())
            .filter(|s| !s.trim().is_empty());
        (cmd, cfg_dir)
    }

    pub(crate) fn spawn_refresh_domains(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() || self.quitting {
            return;
        }
        self.settings_ui.domains_refresh_gen = self.settings_ui.domains_refresh_gen.wrapping_add(1);
        let req_gen = self.settings_ui.domains_refresh_gen;
        self.settings_ui.domains_loading = true;
        let core = self.core.clone();
        let generation = self.target_generation;
        cx.spawn(async move |weak, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { core.domain_list() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.quitting
                    || this.target_generation != generation
                    || this.settings_ui.domains_refresh_gen != req_gen
                {
                    return;
                }
                this.settings_ui.domains_loading = false;
                this.settings_ui.domains_loaded = true;
                if let Ok(list) = res {
                    this.settings_ui.domains_cache = list;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn spawn_refresh_domain_images(&mut self, domain_id: &str, cx: &mut Context<Self>) {
        if !self.is_live() || self.quitting {
            return;
        }
        if self.settings_ui.domain_images_loading.as_deref() == Some(domain_id) {
            return;
        }
        self.settings_ui.domain_images_for = Some(domain_id.to_owned());
        self.settings_ui.domain_images_loading = Some(domain_id.to_owned());
        let core = self.core.clone();
        let generation = self.target_generation;
        let dom_id = domain_id.to_owned();
        cx.spawn(async move |weak, cx| {
            let query_id = dom_id.clone();
            let res = cx
                .background_executor()
                .spawn(async move { core.domain_images_list(&query_id, true) })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.quitting || this.target_generation != generation {
                    return;
                }
                if this.settings_ui.domain_images_loading.as_deref() == Some(dom_id.as_str()) {
                    this.settings_ui.domain_images_loading = None;
                }
                if this.settings_ui.domain_images_for.as_deref() == Some(dom_id.as_str()) {
                    match res {
                        Ok(images) => this.settings_ui.domain_images_cache = images,
                        Err(_) => this.settings_ui.domain_images_cache.clear(),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn select_domain(&mut self, domain_id: &str, cx: &mut Context<Self>) {
        self.settings_ui.domain_creating = false;
        self.settings_ui.pending_delete_domain_id = None;
        self.settings_ui.selected_domain_id = Some(domain_id.to_owned());
        self.settings_ui.domain_draft_parent = self
            .settings_ui
            .domains_cache
            .iter()
            .find(|d| d.id == domain_id)
            .and_then(|d| d.parent_id.clone());
        self.settings_ui.domain_draft_actions = self
            .settings_ui
            .domains_cache
            .iter()
            .find(|d| d.id == domain_id)
            .and_then(|d| d.allowed_actions.clone());
        for field in [In::DomainName, In::DomainDescription, In::DomainMcpPort] {
            self.form.drafts.remove(&field);
            self.form.reset_field(field);
        }
        if domain_id == duthub_core::domain::ISOLATED_DOMAIN_ID {
            self.settings_ui.domain_images_cache.clear();
            self.settings_ui.domain_images_for = None;
            self.settings_ui.domain_images_loading = None;
        } else {
            self.spawn_refresh_domain_images(domain_id, cx);
        }
    }

    pub(crate) fn active_agent_domain(&self) -> String {
        if let Some(dom) = self.active_agent_domain_id.as_deref() {
            return dom.to_owned();
        }
        if let Some(dut_id) = self.selected_dut_id.as_deref()
            && let Some(dut) = self.duts.iter().find(|d| d.id == dut_id)
            && let Some(dom) = dut.domain_id.as_deref()
        {
            return dom.to_owned();
        }
        duthub_core::domain::ROOT_DOMAIN_ID.to_owned()
    }

    pub(crate) fn refresh_agent(&mut self) {
        if let Ok(list) = self.core.agent_session_list() {
            self.agent_sessions = list;
        }
        let domain_id = self.active_agent_domain();
        if let Ok(entries) = self.core.agent_transcript(&domain_id) {
            self.agent_transcript = entries;
        }
    }

    pub(crate) fn refresh_tools_status(&mut self) {
        if let Ok(tools) = self.core.tools_status() {
            self.tools_status = tools;
        }
    }

    pub(crate) fn request_adb_refresh(&mut self) {
        self.adb_refresh_pending = true;
    }

    fn spawn_adb_refresh_if_pending(&mut self, cx: &mut Context<Self>) {
        if !self.adb_refresh_pending
            || self.adb_refresh_inflight
            || !self.is_live()
            || self.quitting
        {
            return;
        }
        self.adb_refresh_pending = false;
        self.adb_refresh_inflight = true;
        let core = self.core.clone();
        let generation = self.target_generation;
        cx.spawn(async move |weak, cx| {
            let devs = cx
                .background_executor()
                .spawn(async move { core.adb_list_devices() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.adb_refresh_inflight = false;
                if this.target_generation == generation
                    && let Ok(devs) = devs
                {
                    this.adb_devices = devs;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn poll_housekeeping(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;

        // Drain system-tray events (Show / Quit / IconLost).
        if let Some(tray) = self.tray.as_ref() {
            let events = tray.drain_events();
            if !events.is_empty() {
                changed = true;
            }
            for ev in events {
                match ev {
                    TrayEvent::Show | TrayEvent::IconLost => {
                        let _ = tray.show_main();
                        tray.stop_taskbar_flash();
                        self.hidden_to_tray = false;
                        self.focus_pending = true;
                    }
                    TrayEvent::Quit => {
                        self.quit_application(cx);
                        return false;
                    }
                }
            }
        }

        if let Some(when) = self.next_reconnect_at
            && Instant::now() >= when
        {
            self.next_reconnect_at = None;
            changed = true;
            if let Some(entry) = self.active_remote_entry.clone() {
                let cached = Self::load_cached_secret(&entry);
                if can_auto_reconnect(&entry, &self.core.connection_state(), cached.is_some())
                    && let Some(creds) = resolve_non_interactive_credentials(&entry, cached)
                {
                    let _ = self.finish_remote_connect(&entry, creds, false, cx);
                }
            }
        }

        changed |= self.drain_daemon_events(cx);

        if self.is_live() {
            self.spawn_adb_refresh_if_pending(cx);
            self.tick_prewarm(cx);
            self.sync_float_notice(cx);
            self.tick_side_panel_tasks(cx);
        }

        changed
            || self.self_test
            || self.frame_pump.key().is_some()
            || self.side_panel.visible.is_some()
            || !self.active_relay_holds.is_empty()
    }

    fn drain_daemon_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let mut need_screen_duts: Vec<String> = Vec::new();
        let mut need_sessions = false;
        let mut need_config = false;
        let mut need_agent = false;
        let mut need_tools = false;
        let mut need_reconnect = false;
        let mut new_alerts: Vec<AlertItem> = Vec::new();
        let mut pending_usb_shell: Option<(String, duthub_core::ipc::ScreenSnapshot)> = None;

        if let Some(rx) = self.events.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(ServerEvent::Serial(env)) => {
                        changed = true;
                        if let Some(dut_id) = env.dut_id.clone() {
                            let buf = self.terminals.entry(dut_id.clone()).or_default();
                            if buf.line_ending.is_empty() {
                                buf.line_ending = "lf";
                            }
                            if buf.min_seq > 0 && env.seq <= buf.min_seq {
                                continue;
                            }
                            match env.event {
                                UiEvent::SerialScreen { screen } => {
                                    buf.update_snapshot(env.seq, (*screen).clone());
                                    buf.disconnected_reason = None;
                                }
                                UiEvent::SerialChunk { text, style } => {
                                    if style == duthub_core::ipc::ChunkStyle::Dim
                                        && text.trim() == SERIAL_CONNECTED_NOTICE
                                    {
                                        buf.disconnected_reason = None;
                                    }
                                    buf.push_chunk(env.seq, &text, style);
                                }
                                UiEvent::SerialDisconnected { reason } => {
                                    // The driver already printed the console-style
                                    // failure line; do not duplicate it or raise a
                                    // right-side notification for an open failure.
                                    if !reason.starts_with(SERIAL_OPEN_FAILED_REASON_PREFIX) {
                                        buf.push_chunk(
                                            env.seq,
                                            &format!("[serial] disconnected: {reason}"),
                                            duthub_core::ipc::ChunkStyle::Error,
                                        );
                                        self.status_toast = Some(format!("{dut_id}: {reason}"));
                                    }
                                    buf.disconnected_reason = Some(reason.clone());
                                    need_sessions = true;
                                }
                                _ => {
                                    need_screen_duts.push(dut_id);
                                }
                            }
                        }
                    }
                    Ok(ServerEvent::ConfigChanged { .. }) => {
                        changed = true;
                        need_config = true;
                        self.settings_ui.domains_loaded = false;
                    }
                    Ok(ServerEvent::Alert { item }) => {
                        changed = true;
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
                        changed = true;
                        self.alerts
                            .retain(|a| !(a.dut_id == dut_id && a.source == source));
                        if self.alerts.is_empty()
                            && let Some(tray) = self.tray.as_ref()
                        {
                            tray.stop_taskbar_flash();
                        }
                    }
                    Ok(ServerEvent::Agent { .. }) => {
                        changed = true;
                        need_agent = true;
                    }
                    Ok(ServerEvent::ToolProgress {
                        tool_id,
                        ok,
                        message,
                    }) => {
                        changed = true;
                        if !ok
                            || message.to_ascii_lowercase().contains("cancel")
                            || message.to_ascii_lowercase().contains("fail")
                            || message.to_ascii_lowercase().contains("done")
                        {
                            self.settings_ui.tool_progress.remove(&tool_id);
                        }
                        self.pending_toasts.push(format!("{tool_id}: {message}"));
                        need_tools = true;
                    }
                    Ok(ServerEvent::ToolDownloadBytes {
                        tool_id,
                        bytes_received,
                        bytes_total,
                    }) => {
                        changed = true;
                        self.settings_ui
                            .tool_progress
                            .insert(tool_id, (bytes_received, bytes_total));
                    }
                    Ok(ServerEvent::UsbShellScreen { dut_id, screen }) => {
                        changed = true;
                        pending_usb_shell = Some((dut_id, screen));
                    }
                    Ok(ServerEvent::LeaseChanged { lease }) => {
                        changed = true;
                        self.manual_control = lease.manual_control;
                        if !lease.dut_id.is_empty() {
                            self.conn.lease_cache.insert(lease.dut_id.clone(), lease);
                        }
                    }
                    Ok(ServerEvent::DaemonStopping) => {
                        changed = true;
                        self.core.mark_stale("daemon stopping");
                        need_reconnect = true;
                    }
                    Ok(_) => {
                        changed = true;
                    }
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                        changed = true;
                        need_config = true;
                        need_sessions = true;
                        if let Some(id) = self.active_tab_dut.clone() {
                            need_screen_duts.push(id);
                        }
                    }
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Closed) => {
                        changed = true;
                        self.core.mark_stale("IPC connection closed");
                        need_reconnect = true;
                        break;
                    }
                }
            }
        }

        if let Some((dut_id, screen)) = pending_usb_shell
            && self.side_panel.visible == Some(crate::side_panel::ToolPanel::UsbShell)
            && self.side_panel.dut_id.as_deref() == Some(dut_id.as_str())
        {
            self.apply_usb_shell_screen(screen, false);
        }

        if let Some((dut_id, err_msg)) = self.core.take_serial_write_error() {
            self.handle_serial_write_error(&dut_id, &err_msg, cx);
            changed = true;
        }

        // Trigger taskbar flash, tray icon shake, and balloon notifications for new alerts.
        if !new_alerts.is_empty()
            && !self.settings.alerts.mute_taskbar_alerts
            && let Some(tray) = self.tray.as_ref()
        {
            tray.flash_taskbar();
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

        if !self.is_live() {
            return changed;
        }
        if need_config {
            self.refresh_config();
            self.sync_brand_theme(cx);
            self.refresh_sessions_and_ports();
            self.refresh_mcp();
            self.spawn_refresh_domains(cx);
        } else if need_sessions {
            self.refresh_sessions_and_ports();
        }
        if let Some(active) = self.active_tab_dut.clone() {
            let needs_initial = self.is_dut_open(&active)
                && self
                    .terminals
                    .get(&active)
                    .is_none_or(|b| b.snapshot.is_none() && b.chunks.is_empty());
            if need_screen_duts.iter().any(|d| d == &active) || needs_initial {
                self.refresh_screen_for(&active);
                changed = true;
            }
        }
        if need_agent
            && (self.settings_overlay == Some(SettingsPage::Agent)
                || self.side_panel.visible == Some(ToolPanel::Agent))
        {
            self.refresh_agent();
        }
        if need_tools && self.settings_overlay == Some(SettingsPage::ToolDownloads) {
            self.refresh_tools_status();
        }
        changed
    }

    /// Open the active DUT's first capture source ahead of the monitor when
    /// `tools.capture.preWarmOnStart` is enabled.
    fn tick_prewarm(&mut self, cx: &mut Context<Self>) {
        if self.self_test || !self.settings.tools.capture.pre_warm_on_start {
            self.release_prewarm();
            return;
        }
        if self.prewarm.inflight.is_some() {
            return;
        }
        let Some(dut) = self.active_pane_dut().cloned() else {
            self.prewarm.pending = false;
            return;
        };
        let Some((source, _)) = bound_sources(&dut).into_iter().next() else {
            self.prewarm.pending = false;
            return;
        };
        let key = PrewarmKey {
            target_epoch: self.core.generation(),
            target_id: self.core.target().id.clone(),
            dut_id: dut.id.clone(),
            source,
        };
        if self.frame_pump.key().is_some() {
            // A visible preview already owns a stream; do not open a second one.
            self.prewarm.pending = false;
            return;
        }
        if self.prewarm.warm.as_ref() == Some(&key) {
            self.prewarm.pending = false;
            return;
        }
        if !self.prewarm.pending {
            return;
        }
        if let Some(previous) = self.prewarm.warm.take()
            && previous != key
        {
            self.release_prewarm_key(&previous);
        }
        self.prewarm.pending = false;
        self.prewarm.inflight = Some(key.clone());
        let task = match self.core.spawn_media_start(&key.dut_id, Some(&key.source)) {
            Ok(task) => task,
            Err(err) => {
                self.prewarm.inflight = None;
                tracing::warn!(
                    dut_id = %key.dut_id,
                    source = %key.source,
                    %err,
                    "capture prewarm failed"
                );
                return;
            }
        };
        let core = self.core.clone();
        let request = key.clone();
        cx.spawn(async move |weak, cx| {
            let result = match task.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(err) => Err(format!("media.start task failed: {err}")),
            };
            let stop = weak
                .update(cx, |this, _cx| {
                    if this.quitting
                        || this.core.generation() != request.target_epoch
                        || this.core.target().id != request.target_id
                    {
                        return false;
                    }
                    if this.prewarm.inflight.as_ref() != Some(&request) {
                        // The request was abandoned while in flight (flag off,
                        // explicit release): release whatever the daemon made.
                        return true;
                    }
                    this.prewarm.inflight = None;
                    match result {
                        Ok(()) => {
                            this.prewarm.warm = Some(request.clone());
                            false
                        }
                        Err(err) => {
                            tracing::warn!(
                                dut_id = %request.dut_id,
                                source = %request.source,
                                %err,
                                "capture prewarm failed"
                            );
                            true
                        }
                    }
                })
                .unwrap_or(false);
            if stop {
                let _ = core.spawn_media_stop(&request.dut_id, Some(&request.source), false);
            }
        })
        .detach();
    }

    /// Release any pre-warmed capture that the visible monitor does not own.
    fn release_prewarm(&mut self) {
        if let Some(key) = self.prewarm.warm.take() {
            self.release_prewarm_key(&key);
        }
        self.prewarm.clear();
    }

    fn release_prewarm_key(&mut self, key: &PrewarmKey) {
        if self.frame_pump.key() == Some(&(key.dut_id.clone(), key.source.clone())) {
            return;
        }
        if self.core.generation() != key.target_epoch || self.core.target().id != key.target_id {
            return;
        }
        let _ = self
            .core
            .spawn_media_stop(&key.dut_id, Some(&key.source), false);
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

    pub(crate) fn switch_to_local(&mut self, cx: &mut Context<Self>) {
        self.release_all_holds();
        self.manual_control = false;
        self.switcher.close();
        self.remote_modal = None;
        self.active_remote_entry = None;
        self.next_reconnect_at = None;
        self.reconnect_backoff.reset();
        self.prewarm.clear();
        match self.core.connect_local(self.lang.code()) {
            Ok(alerts) => {
                self.close_float_window(cx);
                self.release_monitor(None, cx);
                self.cancel_scroll_sessions();
                self.side_panel.reset_for_target_switch(cx);
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.selected_dut_id = None;
                self.active_agent_domain_id = None;
                self.home_domain_filter = None;
                self.terminals.clear();
                self.find.close();
                self.form.clear_for_target_switch();
                self.conn.reset_for_target_switch();
                self.settings_ui.reset_for_target_switch();
                self.active_alert_dialog = None;
                self.target_generation = self.target_generation.wrapping_add(1);
                self.adb_devices.clear();
                self.refresh_all();
                self.frame_pump.set_notice(None);
                self.status_toast = Some(i18n::label("remoteLocalTarget").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Local connect failed: {err}"));
            }
        }
    }

    /// Restart the local `duthubd` server in place (no Stop Server action exposed).
    pub(crate) fn restart_local_server(&mut self, cx: &mut Context<Self>) {
        self.release_all_holds();
        self.manual_control = false;
        self.switcher.close();
        self.remote_modal = None;
        self.active_remote_entry = None;
        self.next_reconnect_at = None;
        self.reconnect_backoff.reset();
        self.prewarm.clear();
        if !self.core.target().is_remote {
            let _ = self.core.daemon_shutdown();
            std::thread::sleep(Duration::from_millis(250));
        }
        match self.core.connect_local(self.lang.code()) {
            Ok(alerts) => {
                self.close_float_window(cx);
                self.release_monitor(None, cx);
                self.cancel_scroll_sessions();
                self.side_panel.reset_for_target_switch(cx);
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.active_agent_domain_id = None;
                self.home_domain_filter = None;
                self.settings_ui.reset_for_target_switch();
                self.terminals.clear();
                self.target_generation = self.target_generation.wrapping_add(1);
                self.adb_devices.clear();
                self.refresh_all();
                self.frame_pump.set_notice(None);
                self.status_toast = Some(i18n::label("localServerRestarted").to_owned());
            }
            Err(err) => {
                self.status_toast = Some(format!("Restart local server failed: {err}"));
            }
        }
    }

    pub(crate) fn initiate_remote_connect(
        &mut self,
        entry: RemoteHostEntry,
        cx: &mut Context<Self>,
    ) {
        self.release_all_holds();
        self.manual_control = false;
        self.switcher.close();
        let cached = Self::load_cached_secret(&entry);
        if let Some(creds) = resolve_non_interactive_credentials(&entry, cached) {
            let _ = self.finish_remote_connect(&entry, creds, true, cx);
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
        cx: &mut Context<Self>,
    ) -> bool {
        let opts = build_connect_options(entry, credentials.clone(), self.core.local_config_dir());
        let target = TargetIdentity::remote(&entry.id, &entry.label, &entry.address);
        self.prewarm.clear();
        match self.core.connect_remote_target(target, opts) {
            Ok(alerts) => {
                self.close_float_window(cx);
                self.release_monitor(None, cx);
                self.cancel_scroll_sessions();
                self.side_panel.reset_for_target_switch(cx);
                self.active_remote_entry = Some(entry.clone());
                self.remote_modal = None;
                self.reconnect_backoff.reset();
                self.next_reconnect_at = None;
                self.alerts = alerts;
                self.events = self.core.subscribe_events();
                self.open_tabs.clear();
                self.active_tab_dut = None;
                self.selected_dut_id = None;
                self.active_agent_domain_id = None;
                self.home_domain_filter = None;
                self.terminals.clear();
                self.find.close();
                self.form.clear_for_target_switch();
                self.conn.reset_for_target_switch();
                self.settings_ui.reset_for_target_switch();
                self.active_alert_dialog = None;
                self.target_generation = self.target_generation.wrapping_add(1);
                self.adb_devices.clear();
                self.refresh_all();
                self.frame_pump.set_notice(None);
                self.status_toast = Some(format!("Connected to {}", entry.label));
                true
            }
            Err(err) => {
                if let Some(duthub_remote::RemoteError::HostKeyMismatch {
                    host_id,
                    expected,
                    presented,
                }) = err.downcast_ref::<duthub_remote::RemoteError>()
                {
                    self.remote_modal = Some(RemoteModal::HostKeyMismatch {
                        host: host_id.clone(),
                        expected: expected.clone(),
                        presented: presented.clone(),
                    });
                } else if let Some(duthub_remote::RemoteError::HostKeyUntrusted {
                    host_id,
                    algorithm,
                    fingerprint,
                }) = err.downcast_ref::<duthub_remote::RemoteError>()
                {
                    if interactive {
                        self.remote_modal = Some(RemoteModal::TofuPrompt {
                            entry: entry.clone(),
                            credentials,
                            host_id: host_id.clone(),
                            algorithm: algorithm.clone(),
                            fingerprint: fingerprint.clone(),
                        });
                    }
                } else if interactive {
                    self.status_toast = Some(format!("SSH connect failed: {err}"));
                } else {
                    self.schedule_reconnect_if_allowed();
                }
                false
            }
        }
    }

    fn trust_tofu_modal(&mut self, cx: &mut Context<Self>) {
        let Some(RemoteModal::TofuPrompt {
            entry,
            credentials,
            host_id,
            algorithm,
            fingerprint,
        }) = self.remote_modal.take()
        else {
            return;
        };
        let mut store = match duthub_remote::KnownHostsStore::load(self.core.local_config_dir()) {
            Ok(store) => store,
            Err(err) => {
                self.status_toast = Some(format!("Failed to open known_hosts: {err}"));
                return;
            }
        };
        if let Err(err) = store.trust(&host_id, &algorithm, &fingerprint) {
            self.status_toast = Some(format!("Failed to record host key: {err}"));
            return;
        }
        let _ = self.finish_remote_connect(&entry, credentials, true, cx);
    }

    fn submit_password_modal(&mut self, cx: &mut Context<Self>) {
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
            if let Err(err) = save_host_password(store.as_ref(), &entry.id, &secret) {
                self.status_toast = Some(format!("Failed saving host credential: {err}"));
            } else if let Some(saved) = self.hosts_file.hosts.iter_mut().find(|h| h.id == entry.id)
            {
                saved.remember_secret = true;
                if let Err(err) = save_hosts(self.core.local_config_dir(), &self.hosts_file) {
                    self.status_toast = Some(format!("Failed saving hosts.json: {err}"));
                }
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

        if !self.finish_remote_connect(&entry, creds, true, cx) && self.remote_modal.is_none() {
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

    pub(crate) fn is_dut_open(&self, dut_id: &str) -> bool {
        self.sessions.iter().any(|s| s.dut_id == dut_id)
    }

    pub(crate) fn navigate_home(&mut self) {
        self.release_all_holds();
        self.menu_open = false;
        self.switcher.close();
        self.settings_overlay = None;
        self.clear_settings_search();
        self.form.close_dropdown();
        self.find.close();
        self.cancel_scroll_sessions();
        self.conn.open = false;
        self.conn.editing_new_connection = false;
        self.conn.new_connection = None;
        self.conn.scoped_dut_id = None;
        self.conn.dirty = false;
        self.active_tab_dut = None;
        self.term_grid = None;
        self.terminal_ctx = None;
    }

    pub(crate) fn open_dut_tab(&mut self, dut_id: &str, auto_connect: bool) {
        self.release_all_holds();
        self.switcher.close();
        self.settings_overlay = None;
        self.clear_settings_search();
        let switched = self.active_tab_dut.as_deref() != Some(dut_id);
        if !self.open_tabs.iter().any(|id| id == dut_id) {
            self.open_tabs.push(dut_id.to_owned());
        }
        self.active_tab_dut = Some(dut_id.to_owned());
        self.selected_dut_id = Some(dut_id.to_owned());
        self.prewarm.request();
        self.term_grid = None;
        self.terminal_ctx = None;
        self.find.reset_results();
        if switched {
            self.cancel_scroll_sessions();
            self.reset_terminal_scroll();
        }
        if let Some(buf) = self.terminals.get_mut(dut_id)
            && buf.scrollback.is_none()
        {
            buf.scroll_to_bottom_pending = true;
        }
        self.focus_pending = true;

        if auto_connect && self.is_live() && !self.is_dut_open(dut_id) {
            self.open_session_for(dut_id);
        } else {
            self.refresh_screen_for(dut_id);
        }
        self.refresh_node_summary();
        if self.is_live()
            && let Ok(lease) = self.core.lease_status(dut_id)
        {
            self.manual_control = lease.manual_control;
            self.conn.lease_cache.insert(lease.dut_id.clone(), lease);
        }
    }

    fn close_dut_tab(&mut self, dut_id: &str) {
        self.release_all_holds();
        if self.is_dut_open(dut_id) {
            let _ = self.core.session_close(dut_id);
        }
        if let Some(buf) = self.terminals.get_mut(dut_id) {
            let floor = buf.seq;
            buf.reset_for_new_session(floor);
        }
        let was_active = self.active_tab_dut.as_deref() == Some(dut_id);
        self.open_tabs.retain(|id| id != dut_id);
        if was_active {
            self.active_tab_dut = self.open_tabs.last().cloned();
            self.term_grid = None;
            self.terminal_ctx = None;
            self.find.reset_results();
            self.cancel_scroll_sessions();
            self.reset_terminal_scroll();
            if let Some(next_dut) = self.active_tab_dut.clone()
                && let Some(buf) = self.terminals.get_mut(&next_dut)
                && buf.scrollback.is_none()
            {
                buf.scroll_to_bottom_pending = true;
            }
        }
        self.refresh_sessions_and_ports();
    }

    pub(crate) fn apply_opened_session(&mut self, dut_id: &str, start_seq: u64) {
        let buf = self.terminals.entry(dut_id.to_owned()).or_default();
        buf.reset_for_new_session(start_seq);
        if self.active_tab_dut.as_deref() == Some(dut_id) {
            self.term_grid = None;
            self.reset_terminal_scroll();
        }
        self.refresh_sessions_and_ports();
        self.refresh_screen_for(dut_id);
    }

    pub(crate) fn open_session_for(&mut self, dut_id: &str) {
        let dut = self.duts.iter().find(|d| d.id == dut_id).cloned();
        let demo = dut
            .as_ref()
            .is_none_or(|d| d.serial.port.is_empty() || d.serial.port.eq_ignore_ascii_case("demo"));
        let res = self.core.session_open_with_seq(
            dut_id,
            dut.as_ref().map(|d| d.name.as_str()),
            dut.as_ref().map(|d| d.serial.port.as_str()),
            dut.as_ref().map(|d| d.serial.baud),
            demo,
        );
        match res {
            Ok((_, start_seq)) => {
                self.apply_opened_session(dut_id, start_seq);
            }
            Err(err) => {
                tracing::warn!(
                    dut_id = %dut_id,
                    %err,
                    "serial session open request failed"
                );
                self.status_toast = Some(format!("{dut_id}: {err}"));
                self.refresh_sessions_and_ports();
                if self.is_dut_open(dut_id) {
                    self.refresh_screen_for(dut_id);
                }
            }
        }
        self.focus_pending = true;
    }

    fn delete_dut(&mut self, dut_id: &str) {
        if !self.is_live() {
            return;
        }
        self.close_dut_tab(dut_id);
        self.terminals.remove(dut_id);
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

    #[must_use]
    pub(crate) fn is_relay_binding_held(&self, dut_id: &str, binding: &str) -> bool {
        self.active_relay_holds
            .contains_key(&(dut_id.to_owned(), binding.to_owned()))
    }

    pub(crate) fn start_hold_channel(&mut self, dut_id: &str, binding: &str, channel: u8) {
        if !self.is_live() || self.is_relay_binding_held(dut_id, binding) {
            return;
        }
        // The daemon resolves the hold target from saved configuration, so an
        // unsaved relay draft would test a stale board/channel.
        if self.relay_binding_unsaved(dut_id) {
            self.status_toast = Some(i18n::label("relaySaveBeforeTest").to_owned());
            return;
        }
        if self
            .active_relay_holds
            .iter()
            .any(|((d, _), ch)| d == dut_id && *ch == channel)
        {
            self.status_toast = Some(i18n::label("relayChannelAlreadyHeld").to_owned());
            return;
        }
        match self.core.relay_hold_start_channel(dut_id, channel) {
            Ok(()) => {
                self.active_relay_holds
                    .insert((dut_id.to_owned(), binding.to_owned()), channel);
            }
            Err(err) => {
                self.status_toast = Some(format!("{}: {err}", i18n::label("relayWorkerFailed")));
            }
        }
    }

    /// Whether the selected DUT's relay binding differs from the saved config.
    pub(crate) fn relay_binding_unsaved(&self, dut_id: &str) -> bool {
        let Some(selected) = self.selected_dut_view() else {
            return false;
        };
        if selected.id != dut_id {
            return false;
        }
        self.duts
            .iter()
            .find(|saved| saved.id == dut_id)
            .is_some_and(|saved| saved.relay != selected.relay)
    }

    pub(crate) fn stop_hold_channel(&mut self, dut_id: &str, binding: &str) {
        let Some(channel) = self
            .active_relay_holds
            .remove(&(dut_id.to_owned(), binding.to_owned()))
        else {
            return;
        };
        if let Err(err) = self.core.relay_hold_stop_channel(dut_id, channel) {
            self.status_toast = Some(format!("{}: {err}", i18n::label("relayWorkerFailed")));
        }
    }

    pub(crate) fn release_all_holds(&mut self) {
        if self.active_relay_holds.is_empty() {
            return;
        }
        self.active_relay_holds.clear();
        if let Err(err) = self.core.relay_hold_stop_all() {
            self.status_toast = Some(format!("{}: {err}", i18n::label("relayWorkerFailed")));
        }
    }

    pub(crate) fn active_pane_widths(&self, viewport: Pixels) -> (Pixels, Pixels) {
        let left =
            (self.conn.open && !self.conn.editing_new_connection).then_some(self.conn.pane_width);
        let right = self
            .side_panel
            .visible
            .is_some()
            .then_some(self.side_panel.pane_width);
        workspace_pane_widths(viewport, left, right)
    }

    pub(crate) fn drag_pane(&mut self, event: &DragMoveEvent<PaneDivider>, cx: &mut Context<Self>) {
        let viewport = event.bounds.size.width;
        let (left, right) = self.active_pane_widths(viewport);
        let x = event.event.position.x - event.bounds.origin.x;
        let divider = *event.drag(cx);
        match divider {
            PaneDivider::Connection => {
                let next = x.min(viewport - CENTER_PANE_MIN_WIDTH - right);
                self.conn.pane_width = next;
                self.conn.pane_width = self.active_pane_widths(viewport).0;
            }
            PaneDivider::Tools => {
                let next = (viewport - x).min(viewport - CENTER_PANE_MIN_WIDTH - left);
                self.side_panel.pane_width = next;
                self.side_panel.pane_width = self.active_pane_widths(viewport).1;
            }
        }
        cx.notify();
    }

    pub(crate) fn show_dut_connections(&mut self, dut_id: &str, cx: &mut Context<Self>) {
        self.release_all_holds();
        self.switcher.close();
        self.settings_overlay = None;
        self.clear_settings_search();
        self.selected_dut_id = Some(dut_id.to_owned());
        self.conn.editing_dut = self.duts.iter().find(|d| d.id == dut_id).cloned();
        self.conn.editing_new_connection = false;
        self.conn.dirty = false;
        self.conn.scoped_dut_id = None;
        self.conn.open = true;
        self.refresh_connection_caches(cx);
    }

    pub(crate) fn try_persist_settings(&mut self, next: SettingsFile) -> Result<(), String> {
        if !self.is_live() {
            let msg = "Not connected to duthubd".to_owned();
            self.status_toast = Some(format!("Save settings failed: {msg}"));
            return Err(msg);
        }
        if let Err(err) = self
            .core
            .config_save_settings(&next, Some(self.settings_revision))
        {
            let msg = err.to_string();
            self.status_toast = Some(format!("Save settings failed: {msg}"));
            return Err(msg);
        }
        self.settings = next;
        self.refresh_config();
        self.refresh_mcp();
        Ok(())
    }

    pub(crate) fn persist_settings(&mut self, next: SettingsFile) {
        if !self.is_live() {
            return;
        }
        self.settings = next;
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

    pub(crate) fn toggle_lan_access(&mut self) {
        let mut next = self.settings.clone();
        next.agent_access.lan_access = !next.agent_access.lan_access;
        if next.agent_access.lan_access {
            next.agent_access.enabled = true;
        }
        self.persist_settings(next);
    }

    /// Return the `.mcp.json` export for `dut_id`, fetching once on miss.
    ///
    /// The daemon provisions the dedicated listener and credential on demand,
    /// and `mcp.export_config` is the only IPC that carries the plaintext
    /// Bearer token (`config.get` redacts tokens).
    pub(crate) fn ensure_dut_mcp_export_cached(
        &mut self,
        dut_id: &str,
    ) -> Option<ExportedClientConfigDto> {
        if let Some(cached) = self.conn.dut_mcp_export_cache.get(dut_id) {
            return Some(cached.clone());
        }
        let dto = self.core.mcp_export_config(Some(dut_id)).ok()?;
        self.conn
            .dut_mcp_export_cache
            .insert(dut_id.to_owned(), dto.clone());
        Some(dto)
    }

    #[must_use]
    pub(crate) fn mcp_port_is_free(&self, port: u16, loopback_only: bool) -> bool {
        if self.core.target().address.is_some() {
            return true;
        }
        let ip = if loopback_only {
            std::net::Ipv4Addr::LOCALHOST
        } else {
            std::net::Ipv4Addr::UNSPECIFIED
        };
        std::net::TcpListener::bind((ip, port)).is_ok()
    }

    /// Resolve the per-DUT MCP bind mode, honoring an unsaved draft.
    #[must_use]
    pub(crate) fn dut_mcp_loopback_only(&self, dut_id: &str) -> bool {
        self.conn
            .mcp_loopback_draft
            .as_ref()
            .filter(|(id, _)| id == dut_id)
            .map_or_else(
                || self.duts_file.mcp_loopback_only_duts.contains(dut_id),
                |(_, on)| *on,
            )
    }

    /// Return the `.mcp.json` export for a domain (`"root"` or custom `dom-*`), fetching once on miss.
    pub(crate) fn ensure_domain_mcp_export_cached(
        &mut self,
        domain_id: &str,
    ) -> Option<ExportedClientConfigDto> {
        if let Some(cached) = self.settings_ui.domain_mcp_export_cache.get(domain_id) {
            return Some(cached.clone());
        }
        let dto = self.core.mcp_export_config_for_domain(domain_id).ok()?;
        self.settings_ui
            .domain_mcp_export_cache
            .insert(domain_id.to_owned(), dto.clone());
        Some(dto)
    }

    fn pick_random_free_mcp_port(
        &self,
        current_draft: Option<u16>,
        current_port: Option<u16>,
        ignore_listener: Option<&str>,
        loopback_only: bool,
    ) -> Option<u16> {
        for _ in 0..128 {
            let bytes = uuid::Uuid::new_v4().into_bytes();
            let raw = u16::from_le_bytes([bytes[0], bytes[1]]);
            let candidate = 10_000 + (raw % 50_000);
            if Some(candidate) == current_draft || Some(candidate) == current_port {
                continue;
            }
            if !mcp_port_configured(&self.settings, &self.duts, candidate, ignore_listener)
                && self.mcp_port_is_free(candidate, loopback_only)
            {
                return Some(candidate);
            }
        }
        None
    }

    pub(crate) fn randomize_global_mcp_port(&mut self) {
        let current_draft = self
            .settings_input_value(In::AgentAccessPort)
            .trim()
            .parse::<u16>()
            .ok();
        let current_port = Some(self.settings.agent_access.http_port);
        let loopback_only = !self.settings.agent_access.lan_access;
        if let Some(port) =
            self.pick_random_free_mcp_port(current_draft, current_port, None, loopback_only)
        {
            self.form
                .drafts
                .insert(In::AgentAccessPort, port.to_string());
            self.form.reset_field(In::AgentAccessPort);
        } else {
            self.status_toast = Some(i18n::label("mcpRandomPortFailed").to_owned());
        }
    }

    pub(crate) fn next_settings_with_regenerated_dut_mcp_port(
        &self,
        dut_id: &str,
    ) -> Result<(SettingsFile, u16), &'static str> {
        let Some(listener) = self.settings.agent_access.listener_for_dut(dut_id) else {
            return Err("noAvailableMcpPort");
        };
        let loopback_only =
            self.dut_mcp_loopback_only(dut_id) || !self.settings.agent_access.lan_access;
        let Some(port) = self.pick_random_free_mcp_port(
            None,
            Some(listener.port),
            Some(&listener.id),
            loopback_only,
        ) else {
            return Err("mcpRandomPortFailed");
        };
        let mut next = self.settings.clone();
        if let Some(target) = next
            .agent_access
            .listeners
            .iter_mut()
            .find(|target| target.id == listener.id)
        {
            target.port = port;
        }
        Ok((next, port))
    }

    pub(crate) fn regenerate_dut_mcp_port(&mut self, dut_id: &str) {
        if self
            .settings
            .agent_access
            .listener_for_dut(dut_id)
            .is_none()
        {
            let _ = self.core.mcp_export_config(Some(dut_id));
            self.refresh_config();
        }
        match self.next_settings_with_regenerated_dut_mcp_port(dut_id) {
            Err(key) => {
                self.status_toast = Some(i18n::label(key).to_owned());
            }
            Ok((next, port)) => {
                self.persist_settings(next);
                if self
                    .settings
                    .agent_access
                    .listener_for_dut(dut_id)
                    .is_some_and(|l| l.port == port)
                {
                    self.status_toast = Some(i18n::label("mcpPortSavedRestart").to_owned());
                }
            }
        }
    }

    pub(crate) fn regenerate_dut_mcp_token(&mut self, dut_id: &str) {
        // The export endpoint provisions a missing listener/credential and is
        // the only IPC that returns the plaintext token.
        self.conn.dut_mcp_export_cache.remove(dut_id);
        let _ = self.ensure_dut_mcp_export_cached(dut_id);
        self.refresh_config();
        let credential_id = self
            .settings
            .agent_access
            .listener_for_dut(dut_id)
            .and_then(|listener| {
                self.settings
                    .agent_access
                    .credential_for_listener(&listener.id)
            })
            .map(|cred| cred.id.clone());
        let Some(cred_id) = credential_id else {
            self.status_toast = Some(i18n::label("mcpSyncEndpointsFailed").to_owned());
            return;
        };
        match self.core.mcp_credential_rotate(&cred_id) {
            Ok(_) => {
                self.refresh_config();
                self.refresh_mcp();
                self.status_toast = Some(i18n::label("mcpTokenRegenerated").to_owned());
            }
            Err(err) => {
                self.conn.dut_mcp_export_cache.remove(dut_id);
                self.status_toast = Some(format!("MCP token rotate failed: {err}"));
            }
        }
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

    pub(crate) fn reset_highlight_rules(&mut self) {
        let mut next = self.settings.clone();
        next.serial.agent_rule_dismissed = false;
        next.serial.highlight_rules = next.serial.default_highlight_rules();
        self.compiled_highlight_rules = compile_prompt_rules(&next.serial.highlight_rules);
        self.persist_settings(next);
    }

    pub(crate) fn install_tool(&mut self, tool_id: &str, force: bool) {
        if !self.is_live() {
            return;
        }
        match self.core.tools_install(tool_id, force) {
            Ok(()) => {
                self.status_toast = Some(format!("Started downloading {tool_id}"));
                self.refresh_tools_status();
            }
            Err(err) => {
                self.status_toast = Some(format!("Tool install failed: {err}"));
            }
        }
    }

    fn ack_alert(&mut self, dut_id: &str, source: AlertSource) {
        if !self.is_live() {
            return;
        }
        if self.core.alert_ack(dut_id, source).is_ok() {
            self.alerts
                .retain(|a| !(a.dut_id == dut_id && a.source == source));
            if self.alerts.is_empty()
                && let Some(tray) = self.tray.as_ref()
            {
                tray.stop_taskbar_flash();
            }
        }
    }

    fn run_close_steps(
        &mut self,
        steps: &[CloseStep],
        destroy_main_now: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut allow_destroy = false;
        for step in steps {
            match step {
                CloseStep::ReleaseRelay => {
                    if self.quitting && !self.core.target().is_remote {
                        self.active_relay_holds.clear();
                    } else {
                        self.release_all_holds();
                    }
                }
                CloseStep::CloseFloat => {
                    self.close_float_window(cx);
                }
                CloseStep::StopPreview => {
                    self.release_prewarm();
                    self.release_monitor(None, cx);
                    self.close_tool_panel(None, cx);
                    if self.core.target().is_remote || !self.quitting {
                        for dut_id in self.open_tabs.clone() {
                            let _ = self.core.session_close(&dut_id);
                        }
                    }
                    self.side_panel.recording_sources.clear();
                }
                CloseStep::HideWindow => {
                    if let Some(tray) = self.tray.as_ref()
                        && tray.hide_main()
                    {
                        self.hidden_to_tray = true;
                        allow_destroy = false;
                    } else {
                        self.quitting = true;
                        let _ = self.run_close_steps(close_plan(CloseDisposition::Quit), false, cx);
                        cx.quit();
                        if !self.self_test {
                            self.arm_exit_watchdog();
                        }
                        allow_destroy = true;
                    }
                }
                CloseStep::ShutdownDaemonAndDestroyMain => {
                    self.quitting = true;
                    if !self.self_test {
                        self.core.shutdown_local_daemon();
                    }
                    if let Some(tray) = self.tray.take() {
                        tray.remove();
                    }
                    if destroy_main_now && let Some(main) = self.main_window.take() {
                        let _ = main.update(cx, |_, window, _| window.remove_window());
                    }
                    allow_destroy = true;
                }
            }
        }
        allow_destroy
    }

    fn arm_exit_watchdog(&self) {
        let Some(exit_completed) = self.exit_completed.as_ref().map(Arc::clone) else {
            return;
        };
        if self.watchdog_armed.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("duthub-exit-watchdog".to_owned())
            .spawn(move || {
                const EXIT_TIMEOUT: Duration = Duration::from_secs(3);
                const POLL_STEP: Duration = Duration::from_millis(50);
                let deadline = Instant::now() + EXIT_TIMEOUT;
                while Instant::now() < deadline {
                    if exit_completed.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(POLL_STEP);
                }
                if !exit_completed.load(Ordering::Acquire) {
                    tracing::warn!(
                        "desktop UI did not exit within 3s after quit; forcing process exit"
                    );
                    std::process::exit(0);
                }
            });
    }

    fn quit_application(&mut self, cx: &mut Context<Self>) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        let _ = self.run_close_steps(close_plan(CloseDisposition::Quit), true, cx);
        cx.quit();
        if !self.self_test {
            self.arm_exit_watchdog();
        }
    }

    fn handle_window_should_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.quitting {
            return true;
        }
        if self.self_test {
            self.quitting = true;
            let _ = self.run_close_steps(close_plan(CloseDisposition::Quit), false, cx);
            return true;
        }
        let disposition = close_disposition(self.tray.is_some(), self.quitting);
        let allow = self.run_close_steps(close_plan(disposition), false, cx);
        if disposition == CloseDisposition::Quit {
            cx.quit();
            self.arm_exit_watchdog();
        }
        allow
    }

    fn activate_switcher_item(&mut self, item: SwitcherItem, cx: &mut Context<Self>) {
        match item {
            SwitcherItem::Local { .. } => self.switch_to_local(cx),
            SwitcherItem::Remote(entry) => self.initiate_remote_connect(entry, cx),
        }
    }

    pub(crate) fn overlay_blocks_terminal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.settings_overlay.is_some()
            || self.remote_modal.is_some()
            || self.switcher.open
            || window.has_active_dialog(cx)
    }

    fn handle_key_event(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let key_char = event.keystroke.key_char.as_deref();
        let ctrl = event.keystroke.modifiers.control;
        let shift = event.keystroke.modifiers.shift;

        if key == "escape" && self.cancel_sticky_autoscroll() {
            return;
        }

        // Global shortcut: Ctrl+Shift+K toggles the Herdr-style Local/Remote switcher.
        if ctrl && shift && key.eq_ignore_ascii_case("k") {
            self.toggle_host_switcher();
            return;
        }

        // Priority 1: Remote password / TOFU modal
        if let Some(modal) = self.remote_modal.as_mut() {
            match modal {
                RemoteModal::PasswordPrompt { secret, .. } => {
                    if key == "escape" {
                        self.remote_modal = None;
                    } else if key == "enter" {
                        self.submit_password_modal(cx);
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
                        self.activate_switcher_item(chosen, cx);
                    }
                }
                _ => self.switcher.apply_text_key(key, key_char),
            }
            return;
        }

        // Priority 3: Connection split pane / Create view Escape handling
        if self.conn.open && key == "escape" {
            self.form.close_dropdown();
            if !self.conn.dirty && !window.has_active_dialog(cx) {
                self.release_all_holds();
                self.conn.open = false;
                self.conn.editing_new_connection = false;
                self.conn.new_connection = None;
                self.conn.scoped_dut_id = None;
                return;
            }
        }

        // Priority 4: Settings overlay Escape handling (gpui-kit Input handles text entry)
        if self.settings_overlay.is_some() {
            if key == "escape" && !window.has_active_dialog(cx) {
                if self.settings_search.trim().is_empty() {
                    self.close_settings();
                } else {
                    self.clear_settings_search();
                }
                cx.notify();
            }
            return;
        }

        // Priority 5: Focused USB debug shell consumes its own keyboard events.
        if self.side_panel.visible == Some(crate::side_panel::ToolPanel::UsbShell)
            && !self.side_panel.adb_preview_active
            && self
                .side_panel
                .shell_focus
                .as_ref()
                .is_some_and(|f| f.is_focused(window))
        {
            return;
        }

        // Priority 6: Active serial terminal tab shortcuts & keyboard forwarding
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        self.handle_terminal_key_event(&dut_id, event, window, cx);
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
            let buf = self.terminals.get(dut_id);
            let link_red = !open || buf.is_some_and(|b| b.disconnected_reason.is_some());
            let garbled = buf
                .and_then(|b| b.snapshot.as_ref())
                .is_some_and(|snap| snap.garbled.level == GarbleLevel::Garbled);
            let dot_color = if link_red {
                p.red
            } else if garbled {
                p.warn
            } else if active {
                p.accent
            } else {
                p.faint
            };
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
                    .test_support()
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
                    .child(div().w(px(6.0)).h(px(6.0)).rounded(px(3.0)).bg(dot_color))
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
                            .test_support()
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
                // Hamburger menu -> Settings / Tools / Agent dropdown
                div()
                    .id("tb-menu")
                    .test_support()
                    .w(px(28.0))
                    .h(px(26.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .occlude()
                    .bg(if self.menu_open { p.raised } else { p.rail })
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("menu").size(px(15.0)).text_color(p.muted))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.menu_open = !this.menu_open;
                            this.form.close_dropdown();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                // Herdr-style compact 2-line target switcher trigger (Screenshot 3 red arrow!)
                div()
                    .id("tb-host-switcher")
                    .test_support()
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
                            this.toggle_host_switcher();
                            cx.notify();
                        }),
                    ),
            )
            .child(
                // Tab picker (fuzzy Command dialog across open tabs + Home)
                div().flex_none().occlude().child(
                    crate::components::icon_btn("tab-picker", "tab-search", p)
                        .tooltip(i18n::label("allTabs"))
                        .disabled(self.open_tabs.is_empty() && self.duts.is_empty())
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            if this.open_tabs.is_empty() {
                                this.active_tab_dut = None;
                                this.settings_overlay = None;
                                this.clear_settings_search();
                            } else {
                                this.open_tab_picker(window, cx);
                            }
                            cx.notify();
                        })),
                ),
            )
            .child(tabs_row)
            .child(
                // '+' navigates back to Home while keeping open DUT tabs alive.
                div().flex_none().occlude().child(
                    Button::new("tb-plus")
                        .ghost()
                        .icon(
                            kit_icon("plus")
                                .size(px(14.0))
                                .text_color(gpui_kit::Hsla::from(p.muted)),
                        )
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .tooltip(i18n::label("homeTabTooltip"))
                        .when(
                            self.active_tab_dut.is_none()
                                && !(self.conn.open && self.conn.editing_new_connection),
                            |b| b.bg(p.raised),
                        )
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.navigate_home();
                            cx.notify();
                        })),
                ),
            )
            .child(div().flex_1())
            .when(self.side_panel.is_any_recording(), |el| {
                el.child(
                    div()
                        .px(px(6.0))
                        .text_size(px(10.0))
                        .font_family(theme::MONO_FONT)
                        .text_color(p.red)
                        .child("● REC"),
                )
            })
            .child(
                // Windows-style window controls (46px width matching Win32)
                div()
                    .flex()
                    .items_center()
                    .h_full()
                    .flex_shrink_0()
                    .ml(px(6.0))
                    .occlude()
                    .child(Self::win_btn(
                        "win-min",
                        "window-minimize",
                        WindowControlArea::Min,
                        p,
                        false,
                    ))
                    .child(Self::win_btn(
                        "win-max",
                        "window-maximize",
                        WindowControlArea::Max,
                        p,
                        false,
                    ))
                    .child(Self::win_btn(
                        "win-close",
                        "window-close",
                        WindowControlArea::Close,
                        p,
                        true,
                    )),
            )
    }

    fn win_btn(
        id: &'static str,
        icon_name: &'static str,
        area: WindowControlArea,
        p: &Palette,
        close: bool,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let hover_fg = if close { p.bg } else { p.text };
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(46.0))
            .h_full()
            .text_color(p.muted)
            .window_control_area(area)
            .hover(move |s| {
                s.bg(if close { p.red } else { p.hover })
                    .text_color(hover_fg)
            })
            .child(kit_icon(icon_name).size(px(16.0)))
    }

    fn render_workspace_menu(p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let item = |id: &'static str, icon_name: &'static str, text: &'static str| {
            div()
                .id(id)
                .test_support()
                .flex()
                .items_center()
                .gap(px(10.0))
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(p.text)
                .hover(|s| s.bg(p.hover))
                .child(icon(icon_name).size(px(14.0)).text_color(p.muted))
                .child(text)
        };
        div()
            .id("ws-menu-popup")
            .test_support()
            .absolute()
            .top(px(42.0))
            .left(px(8.0))
            .w(px(200.0))
            .p(px(6.0))
            .rounded(px(8.0))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .shadow_lg()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _: &MouseDownEvent, _w, cx| {
                    cx.stop_propagation();
                }),
            )
            .child(
                item("menu-domains", "layers", i18n::label("domainsTitle")).on_click(cx.listener(
                    |this, _ev, _win, cx| {
                        this.menu_open = false;
                        this.open_settings_page(SettingsPage::Domains);
                        this.spawn_refresh_domains(cx);
                        cx.notify();
                    },
                )),
            )
            .child(
                item("menu-agent-model", "spark", i18n::label("agent")).on_click(cx.listener(
                    |this, _ev, _win, cx| {
                        this.menu_open = false;
                        this.open_settings_page(SettingsPage::Agent);
                        cx.notify();
                    },
                )),
            )
            .child(
                item("menu-devtools", "cpu", i18n::label("deviceTools")).on_click(cx.listener(
                    |this, _ev, _win, cx| {
                        this.menu_open = false;
                        this.open_settings_page(SettingsPage::Flash);
                        cx.notify();
                    },
                )),
            )
            .child(
                item("menu-settings", "settings", i18n::label("settings")).on_click(cx.listener(
                    |this, _ev, _win, cx| {
                        this.menu_open = false;
                        this.open_settings_page(SettingsPage::General);
                        cx.notify();
                    },
                )),
            )
    }

    pub(crate) fn open_tab_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) || self.open_tabs.is_empty() {
            return;
        }
        self.menu_open = false;
        self.form.close_dropdown();
        let state = cx.new(|cx| CommandState::new(window, cx));
        let focus = state.clone();
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, window, cx| {
            let p = view
                .upgrade()
                .map_or_else(|| ThemeMode::default().palette(), |v| v.read(cx).palette());
            let query = state.read(cx).query(cx);
            let mut choices: Vec<(String, String, bool)> = view.upgrade().map_or_default(|view| {
                let this = view.read(cx);
                let mut out = Vec::with_capacity(this.open_tabs.len());
                for dut_id in &this.open_tabs {
                    let name = this
                        .duts
                        .iter()
                        .find(|d| &d.id == dut_id)
                        .map_or_else(|| dut_id.clone(), |d| d.name.clone());
                    let active = this.active_tab_dut.as_deref() == Some(dut_id.as_str());
                    out.push((dut_id.clone(), name, active));
                }
                out
            });

            let needle = query.trim().to_ascii_lowercase();
            if !needle.is_empty() {
                choices.retain(|(_, title, _)| fuzzy_subsequence_match(&needle, title));
            }
            let targets: Vec<String> = choices.iter().map(|(id, _, _)| id.clone()).collect();
            let view = view.clone();
            let palette = Command::new(&state)
                .bordered(false)
                .placeholder("")
                .filterable(false)
                .items(
                    choices
                        .into_iter()
                        .map(|(_, title, active)| CommandItem::new().label(title).checked(active)),
                )
                .on_query(|_, window, _| window.refresh())
                .on_confirm(move |choice, window, cx| {
                    let Some(dut_id) = targets.get(choice.row).cloned() else {
                        return;
                    };
                    window.close_dialog(cx);
                    let _ = view.update(cx, |this, cx| {
                        this.open_dut_tab(&dut_id, false);
                        cx.notify();
                    });
                });
            dialog
                .margin_top((window.viewport_size().height / 6.).clamp(px(64.), px(96.)))
                .width(px(540.))
                .close_button(false)
                .p(px(8.))
                .bg(p.surface)
                .text_color(p.text)
                .border_color(p.border)
                .child(palette)
        });
        window.defer(cx, move |window, cx| {
            focus.update(cx, |state, cx| state.focus(window, cx));
        });
        cx.notify();
    }

    pub(crate) fn open_remove_dut_dialog(
        dut_id: &str,
        dut_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let target_id = dut_id.to_owned();
        let target_name = dut_name.to_owned();
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let p = view
                .upgrade()
                .map_or_else(|| ThemeMode::default().palette(), |v| v.read(cx).palette());
            let view_confirm = view.clone();
            let delete_id = target_id.clone();
            let body = div()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(i18n::label("deleteConnection")),
                )
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(p.muted)
                        .child(format!("{target_name}?")),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .pt(px(8.0))
                        .child(
                            Button::new("confirm-remove-dut-cancel")
                                .label(i18n::label("cancel"))
                                .on_click(|_ev, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("confirm-remove-dut-ok")
                                .danger()
                                .label(i18n::label("delete"))
                                .on_click(move |_ev, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_confirm.update(cx, |this, cx| {
                                        this.delete_dut(&delete_id);
                                        cx.notify();
                                    });
                                }),
                        ),
                );
            dialog.width(px(400.0)).close_button(true).child(body)
        });
        cx.notify();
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
                        .test_support()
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
                                this.activate_switcher_item(chosen.clone(), cx);
                                cx.notify();
                            }),
                        ),
                );
        }

        div()
            .id("switcher-backdrop")
            .test_support()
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
                    .test_support()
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
                            .test_support()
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

        let allowed_dut_ids: Option<std::collections::HashSet<&str>> =
            self.home_domain_filter.as_deref().and_then(|filter_id| {
                self.settings_ui
                    .domains_cache
                    .iter()
                    .find(|d| d.id == filter_id)
                    .map(|d| d.effective_dut_ids.iter().map(String::as_str).collect())
            });

        let mut filter_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .mt(px(22.0))
            .max_w(px(960.0));
        if !self.settings_ui.domains_cache.is_empty() {
            let all_active = self.home_domain_filter.is_none();
            filter_bar = filter_bar.child(
                div()
                    .id("home-domain-filter-all")
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded(px(99.0))
                    .border_1()
                    .border_color(if all_active { p.accent } else { p.line })
                    .bg(if all_active { p.raised } else { p.surface })
                    .text_size(px(11.5))
                    .text_color(if all_active { p.text } else { p.muted })
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.home_domain_filter = None;
                            cx.notify();
                        }),
                    )
                    .child(i18n::label("domainFilterAll")),
            );
            for dom in &self.settings_ui.domains_cache {
                let dom_id = dom.id.clone();
                let active = self.home_domain_filter.as_deref() == Some(dom.id.as_str());
                let label = if dom.is_root {
                    i18n::label("rootDomainName").to_owned()
                } else if dom.is_isolated {
                    i18n::label("isolatedDomainName").to_owned()
                } else {
                    dom.name.clone()
                };
                filter_bar = filter_bar.child(
                    div()
                        .id(SharedString::from(format!("home-domain-filter-{}", dom.id)))
                        .px(px(9.0))
                        .py(px(3.0))
                        .rounded(px(99.0))
                        .border_1()
                        .border_color(if active { p.accent } else { p.line })
                        .bg(if active { p.raised } else { p.surface })
                        .text_size(px(11.5))
                        .text_color(if active { p.text } else { p.muted })
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                this.home_domain_filter = Some(dom_id.clone());
                                cx.notify();
                            }),
                        )
                        .child(label),
                );
            }
            filter_bar = filter_bar.child(
                div()
                    .id("home-domain-manage")
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded(px(99.0))
                    .border_1()
                    .border_color(p.line)
                    .bg(p.surface)
                    .text_size(px(11.5))
                    .text_color(p.accent)
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(SettingsPage::Domains);
                            this.spawn_refresh_domains(cx);
                            cx.notify();
                        }),
                    )
                    .child(i18n::label("domainManage")),
            );
        }

        for dut in &self.duts {
            if let Some(allowed) = allowed_dut_ids.as_ref()
                && !allowed.contains(dut.id.as_str())
            {
                continue;
            }
            let domain_badge = dut
                .domain_id
                .as_deref()
                .and_then(|id| {
                    self.settings_ui
                        .domains_cache
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.path.clone())
                })
                .filter(|path| !path.is_empty());
            let open = self.is_dut_open(&dut.id);
            let dut_open_id = dut.id.clone();
            let dut_edit = dut.clone();
            let dut_del_id = dut.id.clone();
            let dut_del_name = dut.name.clone();
            let adb_enabled = dut.adb.mode != "disabled" && !dut.adb.mode.is_empty();
            let usb_badge = if dut.adb.tool.eq_ignore_ascii_case("hdc") {
                "HDC"
            } else {
                "ADB"
            };

            cards = cards.child(
                div()
                    .id(SharedString::from(format!("home-card-{}", dut.id)))
                    .test_support()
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
                                                        this.show_dut_connections(&dut_edit.id, cx);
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
                                                    move |_this, _: &MouseDownEvent, window, cx| {
                                                        cx.stop_propagation();
                                                        Self::open_remove_dut_dialog(
                                                            &dut_del_id,
                                                            &dut_del_name,
                                                            window,
                                                            cx,
                                                        );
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
                                        .child(usb_badge),
                                )
                            })
                            .when_some(domain_badge, |el, badge| {
                                el.child(
                                    div()
                                        .px(px(6.0))
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(p.raised)
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(badge),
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
            .test_support()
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
                img("images/app-icon.png")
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
                            .test_support()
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
                                    this.begin_new_connection(true, cx);
                                    cx.notify();
                                }),
                            ),
                    ),
            )
            .child(filter_bar)
            .child(cards)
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
                                    this.switch_to_local(cx);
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
                                        this.initiate_remote_connect(entry, cx);
                                    } else {
                                        this.switch_to_local(cx);
                                    }
                                    cx.notify();
                                }),
                            ),
                    ),
            );
        }

        stack
    }

    fn flush_notifications(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(msg) = self.status_toast.take() {
            window.push_notification(Notification::info(msg), cx);
        }
        for msg in self.pending_toasts.drain(..) {
            window.push_notification(Notification::info(msg), cx);
        }
    }

    fn maybe_open_next_alert_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let minimized = self
            .tray
            .as_ref()
            .is_some_and(crate::tray::TrayHandle::main_minimized);
        if self.active_alert_dialog.is_some() && !window.has_active_dialog(cx) {
            self.active_alert_dialog = None;
        }
        let blocked = self.hidden_to_tray
            || minimized
            || self.remote_modal.is_some()
            || self.switcher.open
            || self.active_alert_dialog.is_some()
            || window.has_active_dialog(cx);
        if blocked {
            return;
        }
        let Some(item) = self.alerts.first().cloned() else {
            return;
        };
        self.active_alert_dialog = Some((item.dut_id.clone(), item.source));
        Self::open_alert_dialog(item, window, cx);
        if !self.settings.alerts.mute_taskbar_alerts
            && let Some(tray) = self.tray.as_ref()
        {
            tray.flash_taskbar();
        }
    }

    fn open_alert_dialog(item: AlertItem, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let body = view.update(cx, |this, cx| {
                let p = this.palette();
                let manual_control_active = this.manual_control;
                let dut_gui_held = this.conn.lease_cache.get(&item.dut_id).is_some_and(|l| {
                    l.phase == "held"
                        && !l.temporary
                        && l.holder.as_deref().is_some_and(|h| h.starts_with("GUI"))
                });
                Self::render_alert_dialog_body(
                    &item,
                    manual_control_active,
                    dut_gui_held,
                    this.lang,
                    p,
                    cx,
                )
            });
            dialog
                .w(px(440.))
                .overlay_closable(false)
                .keyboard(false)
                .close_button(false)
                .child(body)
        });
    }

    fn render_alert_dialog_body(
        item: &AlertItem,
        manual_control_active: bool,
        dut_gui_held: bool,
        lang: Lang,
        p: &'static Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let (title, detail_text) = localize_alert(item, lang);
        let source = item.source;
        let dut_id = item.dut_id.clone();
        let alert_id = item.id;
        let (glyph, tone) = match source {
            AlertSource::Relay | AlertSource::Control => ("bolt", p.warn),
            _ => {
                let glyph = match source {
                    AlertSource::Agent | AlertSource::AgentNotice => "spark",
                    AlertSource::Media => "eye",
                    AlertSource::UsbDebug => "usb",
                    AlertSource::DutDirectory => "folder",
                    AlertSource::Flash => "shield",
                    _ => "alert",
                };
                let tone = match item.level {
                    AlertLevel::Error => p.red,
                    AlertLevel::Warning => p.warn,
                    AlertLevel::Info => p.accent,
                };
                (glyph, tone)
            }
        };
        let detail_trimmed = detail_text.trim();
        let show_detail = !detail_trimmed.is_empty() && detail_trimmed != title;

        let close = crate::components::icon_btn("alert-close", "x", p)
            .accessibility_label(i18n::label("close"))
            .tooltip(i18n::label("close"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.active_alert_dialog = None;
                window.close_dialog(cx);
                cx.notify();
            }));

        let header = div()
            .relative()
            .flex()
            .items_center()
            .gap(px(14.))
            .min_h(px(56.))
            .pr(px(34.))
            .child(
                div()
                    .w(px(42.))
                    .h(px(42.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(12.))
                    .bg(gpui_kit::Rgba { a: 0.20, ..tone })
                    .border_1()
                    .border_color(gpui_kit::Rgba { a: 0.40, ..tone })
                    .child(icon(glyph).size(px(22.)).text_color(tone)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(18.))
                    .font_weight(FontWeight(650.0))
                    .line_height(px(24.))
                    .text_color(p.text)
                    .whitespace_normal()
                    .child(title),
            )
            .child(div().absolute().top(px(0.)).right(px(0.)).child(close));

        // Footer buttons share one shape; `primary` marks the recommended action.
        let button = |id: &'static str, primary: bool| {
            let padding = if primary { px(18.) } else { px(14.) };
            let background = if primary { p.accent } else { p.raised };
            let color = if primary { p.accent_contrast } else { p.muted };
            div()
                .id(id)
                .test_support()
                .flex()
                .items_center()
                .justify_center()
                .h(px(34.))
                .px(padding)
                .rounded(px(8.))
                .bg(background)
                .when(!primary, |btn| btn.border_1().border_color(p.border))
                .when(primary, |btn| btn.font_weight(FontWeight(650.0)))
                .text_size(px(13.))
                .text_color(color)
                .cursor_pointer()
                .hover(move |style| {
                    if primary {
                        style.opacity(0.92)
                    } else {
                        style.bg(p.hover).text_color(p.text)
                    }
                })
                .gap(px(6.))
        };

        let mute_dut = dut_id.clone();
        let mute_btn = button("alert-suppress", false)
            .child(i18n::label("muteAlertType"))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.duts.iter().any(|d| d.id == mute_dut) {
                    this.edit_dut_alerts(&mute_dut, |cfg| {
                        if !cfg.suppressed_sources.iter().any(|key| key == source.key()) {
                            cfg.suppressed_sources.push(source.key().into());
                        }
                    });
                } else {
                    this.suppress_alert_source_globally(source);
                }
                let _ = this.core.alert_ack_id(alert_id);
                this.alerts
                    .retain(|a| !(a.dut_id == mute_dut && a.source == source));
                this.active_alert_dialog = None;
                window.close_dialog(cx);
                cx.notify();
            }));

        // A folder-ownership alert waits for an explicit decision.
        let needs_decision = source == AlertSource::DutDirectory;
        let show_release_manual = source == AlertSource::AgentNotice && manual_control_active;
        let show_release_gui =
            source == AlertSource::AgentNotice && !manual_control_active && dut_gui_held;
        let dismiss_primary = !needs_decision && !show_release_manual && !show_release_gui;
        let takeover_dut = dut_id.clone();
        let release_manual_dut = dut_id.clone();
        let release_gui_dut = dut_id.clone();
        let dismiss_btn = button("alert-ack", dismiss_primary)
            .when(dismiss_primary, |btn| {
                btn.child(icon("check").size(px(15.)).text_color(p.accent_contrast))
            })
            .child(i18n::label(if source == AlertSource::DutDirectory {
                "dutDirDecideLater"
            } else {
                "acknowledgeAlert"
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                let _ = this.core.alert_ack_id(alert_id);
                this.ack_alert(&dut_id, source);
                this.active_alert_dialog = None;
                window.close_dialog(cx);
                cx.notify();
            }));

        let release_manual_btn = button("alert-release-manual", true)
            .child(i18n::label("leaseActionReleaseManual"))
            .on_click(cx.listener(move |this, _, window, cx| {
                match this.core.lease_set_manual_control(false) {
                    Ok(()) => {
                        this.manual_control = false;
                        this.status_toast = Some(i18n::label("manualControlReleased").to_owned());
                        let _ = this.core.alert_ack_id(alert_id);
                        this.ack_alert(&release_manual_dut, source);
                        this.active_alert_dialog = None;
                        window.close_dialog(cx);
                        this.refresh_connection_runtime_info(&release_manual_dut, cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(err.to_string());
                    }
                }
                cx.notify();
            }));

        let release_gui_btn = button("alert-release-gui", true)
            .child(i18n::label("leaseActionRelease"))
            .on_click(cx.listener(move |this, _, window, cx| {
                match this.core.lease_release_gui(&release_gui_dut) {
                    Ok(()) => {
                        this.refresh_connection_runtime_info(&release_gui_dut, cx);
                        let _ = this.core.alert_ack_id(alert_id);
                        this.ack_alert(&release_gui_dut, source);
                        this.active_alert_dialog = None;
                        window.close_dialog(cx);
                    }
                    Err(err) => {
                        this.status_toast = Some(err.to_string());
                    }
                }
                cx.notify();
            }));

        let takeover_btn = button("alert-takeover-dir", true)
            .child(icon("folder").size(px(15.)).text_color(p.accent_contrast))
            .child(i18n::label("dutDirTakeover"))
            .on_click(cx.listener(move |this, _, window, cx| {
                match this.core.dut_dir_takeover(&takeover_dut) {
                    Ok(directory) => {
                        this.alerts.retain(|alert| {
                            !(alert.dut_id == takeover_dut
                                && alert.source == AlertSource::DutDirectory)
                        });
                        this.active_alert_dialog = None;
                        window.close_dialog(cx);
                        let folder = directory.or_else(|| {
                            this.duts
                                .iter()
                                .find(|dut| dut.id == takeover_dut)
                                .map(|dut| dut.name.clone())
                        });
                        this.status_toast = Some(match folder {
                            Some(folder) => {
                                i18n::message("dutDirTakeoverDone", &[("directory", &folder)])
                            }
                            None => i18n::label("dutDirTakeoverDone").to_owned(),
                        });
                        cx.notify();
                    }
                    Err(err) => {
                        // The dialog stays open: the decision is still pending.
                        this.status_toast =
                            Some(format!("{}: {err:#}", i18n::label("dutDirTakeoverFailed")));
                        cx.notify();
                    }
                }
            }));

        let footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .pt(px(12.))
            .border_t_1()
            .border_color(p.line)
            .child(mute_btn)
            .child(dismiss_btn)
            .when(source == AlertSource::DutDirectory, |footer| {
                footer.child(takeover_btn)
            })
            .when(show_release_manual, |footer| {
                footer.child(release_manual_btn)
            })
            .when(show_release_gui, |footer| footer.child(release_gui_btn));

        let detail_block = show_detail.then(|| {
            div()
                .pl(px(56.))
                .text_size(px(13.))
                .line_height(px(19.))
                .text_color(p.muted)
                .whitespace_normal()
                .child(detail_trimmed.to_owned())
        });

        div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .w_full()
            .child(header)
            .when_some(detail_block, gpui_kit::ParentElement::child)
            .child(footer)
            .into_any_element()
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
                                            this.submit_password_modal(cx);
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
            RemoteModal::TofuPrompt {
                entry, fingerprint, ..
            } => {
                let detail = i18n::message(
                    "remoteTofuDetail",
                    &[("host", &entry.address), ("fingerprint", fingerprint)],
                );
                div()
                    .w(px(460.0))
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
                            .flex()
                            .justify_end()
                            .gap(px(8.0))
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
                            .child(
                                div()
                                    .id("btn-tofu-trust")
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded(px(6.0))
                                    .bg(p.accent)
                                    .text_xs()
                                    .text_color(p.accent_contrast)
                                    .cursor_pointer()
                                    .child(i18n::label("remoteTofuTrust"))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                            this.trust_tofu_modal(cx);
                                            cx.notify();
                                        }),
                                    ),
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

    fn render_bottom_bar(&self, p: &'static Palette, cx: &mut Context<Self>) -> impl IntoElement {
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
                            this.toggle_connection_dock(cx);
                            cx.notify();
                        }),
                    ),
            )
            .child(self.render_command_dock(p, cx))
            .when_some(self.status_toast.clone(), |el, toast| {
                el.child(
                    div()
                        .max_w(px(280.0))
                        .truncate()
                        .text_xs()
                        .text_color(p.faint)
                        .child(toast),
                )
            })
            .child(self.render_side_strip(p, cx))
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
        self.main_window = Some(window.window_handle());
        self.sync_brand_theme(cx);
        self.sync_cursor_hide_mode(cx);
        if !self.close_hook_installed {
            self.close_hook_installed = true;
            let weak = cx.weak_entity();
            window.on_window_should_close(cx, move |_window, cx| {
                weak.update(cx, Workbench::handle_window_should_close)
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
        if !self.active_relay_holds.is_empty()
            && !self.conn.open
            && self.settings_overlay != Some(SettingsPage::Relay)
        {
            self.release_all_holds();
        }
        if let Some(scoped_id) = self.conn.scoped_dut_id.as_deref()
            && !self.conn.editing_new_connection
            && self.active_tab_dut.as_deref() != Some(scoped_id)
        {
            self.conn.scoped_dut_id = None;
            self.conn.open = false;
            self.form.close_dropdown();
        }

        let p = self.palette();
        self.flush_notifications(window, cx);
        self.maybe_open_next_alert_dialog(window, cx);
        let creating = self.conn.open && self.conn.editing_new_connection;
        let scoped = self.conn.scoped_dut_id.is_some() || creating;
        let (conn_w, tools_w) = self.active_pane_widths(window.viewport_size().width);

        let center_area = if creating {
            None
        } else if let Some(dut_id) = self.active_tab_dut.clone() {
            Some(self.render_terminal_tab_full(&dut_id, p, window, cx))
        } else {
            Some(self.render_home_canvas(p, cx).into_any_element())
        };

        let mut split = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .on_drag_move(cx.listener(|this, event, _, cx| this.drag_pane(event, cx)));

        if creating {
            let width = (window.viewport_size().width - px(36.)).clamp(px(240.), px(690.));
            let header_title = if let Some(dut) = self.selected_dut_view().cloned() {
                div()
                    .flex_1()
                    .min_w_0()
                    .mr(px(8.))
                    .child(self.conn_text_field(
                        crate::inputs::In::DutName,
                        &dut.name,
                        i18n::label("dutName"),
                        false,
                        p,
                        window,
                        cx,
                    ))
                    .into_any_element()
            } else {
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child(i18n::label("createConnection"))
                    .into_any_element()
            };
            let create_panel = render_connection(self, p, window, cx, true);
            split = split.child(
                div().flex_1().flex().justify_center().py(px(14.)).child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .w(width)
                        .min_h_0()
                        .bg(p.surface)
                        .rounded(px(12.))
                        .border_1()
                        .border_color(p.border)
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .px(px(16.))
                                .py(px(12.))
                                .border_b_1()
                                .border_color(p.line)
                                .child(header_title)
                                .child(
                                    crate::components::icon_btn("conn-close-create", "x", p)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.conn.open = false;
                                            this.conn.editing_new_connection = false;
                                            this.conn.new_connection = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(create_panel),
                ),
            );
        } else if self.conn.open {
            let header_title = if let Some(dut) = self.selected_dut_view().cloned() {
                div()
                    .flex_1()
                    .min_w_0()
                    .mr(px(8.))
                    .child(self.conn_text_field(
                        crate::inputs::In::DutName,
                        &dut.name,
                        i18n::label("dutName"),
                        false,
                        p,
                        window,
                        cx,
                    ))
                    .into_any_element()
            } else {
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child(i18n::label("connectionTitle"))
                    .into_any_element()
            };
            let conn_panel = render_connection(self, p, window, cx, scoped);
            split = split.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(conn_w)
                    .min_h_0()
                    .relative()
                    .bg(p.surface)
                    .border_r_1()
                    .border_color(p.line)
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px(px(14.))
                            .py(px(10.))
                            .border_b_1()
                            .border_color(p.line)
                            .child(header_title)
                            .child(
                                crate::components::icon_btn("conn-dock-close", "x", p).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.toggle_connection_dock(cx);
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(conn_panel)
                    .child(PaneDivider::Connection.handle()),
            );
        }

        if let Some(center) = center_area {
            split = split.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(center),
            );
        }
        if !creating && tools_w > px(0.) {
            let side = self.render_side_content(p, window, cx);
            split = split.child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(tools_w)
                    .h_full()
                    .min_h_0()
                    .border_l_1()
                    .border_color(p.line)
                    .bg(p.surface)
                    .overflow_hidden()
                    .child(PaneDivider::Tools.handle())
                    .child(side),
            );
        }
        let main_area = split.into_any_element();

        let weak_mouse_move = cx.entity().downgrade();
        div()
            .id("workbench-root")
            .test_support()
            .track_focus(&self.focus)
            .key_context(crate::terminal_panel::TERMINAL_KEY_CONTEXT)
            .on_action(
                cx.listener(|this, _: &crate::terminal_panel::TerminalTab, window, cx| {
                    this.handle_terminal_tab_action(false, window, cx);
                }),
            )
            .on_action(cx.listener(
                |this, _: &crate::terminal_panel::TerminalBackTab, window, cx| {
                    this.handle_terminal_tab_action(true, window, cx);
                },
            ))
            .relative()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .font_family(theme::UI_FONT)
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_event(event, window, cx);
                cx.notify();
            }))
            .child(
                // Window-level MouseMoveEvent listener bypasses hitbox `is_hovered` filtering
                // so drags continue updating and accelerating past window bounds via SetCapture.
                gpui_kit::canvas(
                    |bounds, _, _| bounds,
                    move |_, _, window, _| {
                        let weak_inner = weak_mouse_move.clone();
                        window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                            if phase != gpui_kit::DispatchPhase::Bubble {
                                return;
                            }
                            let left_pressed = ev.pressed_button == Some(MouseButton::Left);
                            let middle_pressed = ev.pressed_button == Some(MouseButton::Middle);
                            let _ = weak_inner.update(cx, |this, cx| {
                                this.update_terminal_selection(
                                    ev.position,
                                    left_pressed,
                                    window,
                                    cx,
                                );
                                this.update_shell_selection(ev.position, left_pressed, window, cx);
                                this.update_wheel_autoscroll(
                                    ev.position,
                                    middle_pressed,
                                    window,
                                    cx,
                                );
                            });
                        });
                    },
                )
                .absolute()
                .inset_0(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                    if this.cancel_sticky_autoscroll() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                    if this.cancel_sticky_autoscroll() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.finish_terminal_selection(cx);
                    this.finish_shell_selection(cx);
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.finish_terminal_selection(cx);
                    this.finish_shell_selection(cx);
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.finish_wheel_autoscroll_middle_up(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                    this.finish_wheel_autoscroll_middle_up(cx);
                }),
            )
            .when_some(
                self.wheel_autoscroll
                    .as_ref()
                    .filter(|w| w.scrolling)
                    .map(|w| w.origin),
                |el, origin| {
                    el.child(
                        gpui_kit::deferred(
                            gpui_kit::anchored()
                                .position(gpui_kit::Point::new(
                                    origin.x - px(13.),
                                    origin.y - px(13.),
                                ))
                                .snap_to_window()
                                .child(
                                    div()
                                        .id("wheel-autoscroll-indicator")
                                        .size(px(26.))
                                        .rounded_full()
                                        .bg(p.surface)
                                        .border_1()
                                        .border_color(p.border)
                                        .shadow_md()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(9.))
                                        .line_height(px(9.))
                                        .text_color(p.muted)
                                        .child("▲")
                                        .child("▼"),
                                ),
                        )
                        .with_priority(15),
                    )
                },
            )
            .child(self.render_titlebar(p, cx))
            .child(self.render_remote_banners(p, cx))
            .child(main_area)
            .child(self.render_bottom_bar(p, cx))
            .when_some(self.terminal_ctx, |el, (x, y)| {
                el.child(self.render_terminal_ctx_menu(x, y, p, cx))
            })
            .when(self.menu_open, |el| {
                el.child(
                    div()
                        .id("menu-backdrop")
                        .test_support()
                        .absolute()
                        .inset_0()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                this.menu_open = false;
                                cx.notify();
                            }),
                        ),
                )
                .child(Self::render_workspace_menu(p, cx))
            })
            .when_some(self.settings_overlay, |el, page| {
                el.child(render_settings_overlay(self, page, p, window, cx))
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

fn fuzzy_subsequence_match(needle: &str, haystack: &str) -> bool {
    let hay = haystack.to_ascii_lowercase();
    if hay.contains(needle) {
        return true;
    }
    let mut hay_chars = hay.chars();
    for ch in needle.chars() {
        if !hay_chars.any(|c| c == ch) {
            return false;
        }
    }
    true
}

#[must_use]
pub(crate) fn mcp_port_configured(
    settings: &SettingsFile,
    duts: &[DutConfig],
    port: u16,
    ignore_listener: Option<&str>,
) -> bool {
    if settings.agent_access.http_port == port {
        return true;
    }
    if settings
        .agent_access
        .listeners
        .iter()
        .any(|listener| listener.port == port && Some(listener.id.as_str()) != ignore_listener)
    {
        return true;
    }
    duts.iter()
        .any(|dut| dut.a2a.enabled && dut.a2a.port == port)
}

#[cfg(test)]
mod tests {
    use super::mcp_port_configured;
    use duthub_core::agent_access::AgentListener;
    use duthub_core::model::{
        AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, FlashConfig, HidConfig, McpConfig,
        OpenOcdConfig, RelayConfig, SerialConfig,
    };

    fn test_dut(id: &str, a2a_enabled: bool, a2a_port: u16) -> DutConfig {
        DutConfig {
            id: id.into(),
            name: id.into(),
            domain_id: None,
            serial: SerialConfig {
                host: "local".into(),
                port: "COM1".into(),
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
            relay: RelayConfig::Disabled,
            mcp: McpConfig::StreamableHttp { url: String::new() },
            a2a: DutA2aConfig {
                enabled: a2a_enabled,
                port: a2a_port,
                ..DutA2aConfig::default()
            },
            flash: FlashConfig::default(),
            media: DutMediaConfig::default(),
            heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig::default(),
        }
    }

    #[test]
    fn mcp_port_configured_checks_main_listeners_and_enabled_a2a() {
        let mut settings = duthub_core::store::default_settings();
        settings.agent_access.http_port = 8797;
        settings.agent_access.listeners.push(AgentListener {
            id: "l-a".into(),
            port: 12000,
            scope: duthub_core::agent_access::EndpointScope::dut("dut-a"),
        });
        settings.agent_access.listeners.push(AgentListener {
            id: "l-b".into(),
            port: 12001,
            scope: duthub_core::agent_access::EndpointScope::dut("dut-b"),
        });
        let duts = vec![
            test_dut("dut-a", true, 8790),
            test_dut("dut-b", false, 8791),
        ];

        assert!(mcp_port_configured(&settings, &duts, 8797, None));
        assert!(mcp_port_configured(&settings, &duts, 12000, Some("l-b")));
        assert!(!mcp_port_configured(&settings, &duts, 12000, Some("l-a")));
        assert!(mcp_port_configured(&settings, &duts, 8790, None));
        assert!(!mcp_port_configured(&settings, &duts, 8791, None));
        assert!(!mcp_port_configured(&settings, &duts, 23456, None));
    }
}
