//! Modular UI pages matching the `legacy` layout and styling while routing every hardware,
//! daemon configuration, capture, relay, agent, and MCP operation through `CoreHandle`.

pub mod agent_panel;
pub mod connection;
pub mod domains;
pub mod mcp_endpoint;
pub mod relay;
pub mod serial_settings;
pub mod settings;
pub mod tools;

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use duthub_core::agent_config::{AgentBindingsFile, AgentDefinition, AgentsFile};
use duthub_core::alerts::AlertSource;
use duthub_core::model::{
    AlertSettings, DownloadProxyMode, DutConfig, FlashToolPreset, PromptRule,
};
use duthub_proto::dto::{
    DomainDetailDto, DomainImageDto, ExportedClientConfigDto, HeartbeatStatusDto, LeaseStatusDto,
    MediaDeviceChoicesDto, SandboxStatusDto, UsbDeviceDto, VideoModesDto,
};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::color_picker::ColorPickerState;
use gpui_kit::component::resizable::{HandleEdge, ResizeHandle, resize_handle};
use gpui_kit::component::slider::SliderState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, AppContext, Context, Div, Empty, Entity, IntoElement, ParentElement, Pixels,
    SharedString, Styled, Subscription, Window, div, px,
};

use crate::components::{
    BtnVariant, btn, copy_text, icon_btn, panel_head, panel_header_row, subtle, toggle,
};
use crate::i18n::{self, Lang};
use crate::inputs::{
    FormBinding, In, MediaField, MediaSourceKey, SelectChangeFn, masked_field, select_field,
    text_field,
};
use crate::theme::Palette;
use crate::workbench::Workbench;

pub use agent_panel::{connection_agent_panel, render_agent_settings};
pub use connection::render_connection;
pub use domains::render_domains_page;
pub use relay::{relay_panel, render_relay_boards};
pub use serial_settings::render_serial_settings;
pub use settings::{render_mcp_settings, render_settings};
pub use tools::{
    render_flash_tools, render_tool_downloads, render_usb_debug, tool_install_controls,
};

pub const BAUD_OPTIONS: [&str; 20] = [
    "110", "300", "600", "1200", "2400", "4800", "9600", "14400", "19200", "38640", "38400",
    "56000", "57600", "115200", "128000", "230400", "256000", "460800", "921600", "1500000",
];

pub const CENTER_PANE_MIN_WIDTH: Pixels = px(260.);

/// Resizable split-pane divider identifier matching `legacy`.
#[derive(Debug, Clone, Copy)]
pub enum PaneDivider {
    Connection,
    Tools,
}

impl PaneDivider {
    /// Construct the horizontal `gpui-kit` resize handle for this pane edge.
    #[must_use]
    pub fn handle(self) -> ResizeHandle<Self, Empty> {
        let (id, edge) = match self {
            Self::Connection => ("connection-divider", HandleEdge::Trailing),
            Self::Tools => ("tools-divider", HandleEdge::Leading),
        };
        resize_handle(id, gpui_kit::Axis::Horizontal)
            .inside(edge)
            .on_drag(self, |_, _, _, cx| cx.new(|_| Empty))
    }
}

/// Compute left/right split-pane pixel widths while keeping the center terminal >= 260 px.
#[must_use]
pub fn workspace_pane_widths(
    viewport: Pixels,
    connection: Option<Pixels>,
    tools: Option<Pixels>,
) -> (Pixels, Pixels) {
    let budget = (viewport - CENTER_PANE_MIN_WIDTH).max(px(0.));
    let left_min = px(300.).min(if tools.is_some() {
        budget * 0.55
    } else {
        budget
    });
    let right_min = px(220.).min(if connection.is_some() {
        budget - left_min
    } else {
        budget
    });
    let left = connection.map_or(px(0.), |wanted| {
        wanted.clamp(
            left_min,
            budget - if tools.is_some() { right_min } else { px(0.) },
        )
    });
    let right = tools.map_or(px(0.), |wanted| wanted.clamp(right_min, budget - left));
    (left, right)
}

/// New unsaved DUT creation draft tracked in [`ConnectionUiState`].
#[derive(Debug, Clone)]
pub struct NewDutDraft {
    pub dut: DutConfig,
    pub connect_after_save: bool,
}

/// Client-side state powering non-modal Connection Management, Create Connection,
/// Relay board editing, and active-server enumeration caches.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent UI toggles for connection dock visibility, new-draft mode, dirty tracking, and quick-create domain row."
)]
pub struct ConnectionUiState {
    pub open: bool,
    pub scoped_dut_id: Option<String>,
    pub pane_width: Pixels,
    pub new_connection: Option<NewDutDraft>,
    pub editing_new_connection: bool,
    pub editing_dut: Option<DutConfig>,
    pub dirty: bool,
    pub collapsed_panels: HashMap<String, HashSet<&'static str>>,
    pub collapsed_capture_sources: HashSet<(String, MediaSourceKey)>,
    pub mcp_switch_draft: Option<(String, bool)>,
    /// Per-DUT "loopback only" switch draft (`(dut_id, loopback_only)`).
    pub mcp_loopback_draft: Option<(String, bool)>,
    /// DUT whose `.mcp.json` block is expanded; `None` keeps every block collapsed.
    pub expanded_mcp_config: Option<String>,
    /// Whether the inline quick-create domain row in the DUT MCP panel is open.
    pub quick_domain_creating: bool,
    pub agents: AgentsFile,
    pub agents_revision: u64,
    pub bindings: AgentBindingsFile,
    pub bindings_revision: u64,
    pub usb_devices: Option<Vec<UsbDeviceDto>>,
    pub media_devices: Option<MediaDeviceChoicesDto>,
    pub video_modes: HashMap<String, VideoModesDto>,
    pub sandbox_cache: Option<(Instant, SandboxStatusDto)>,
    pub heartbeat_cache: HashMap<String, HeartbeatStatusDto>,
    pub lease_cache: HashMap<String, LeaseStatusDto>,
    /// Per-DUT `.mcp.json` exports; the daemon is the only source of the
    /// plaintext Bearer token (general config snapshots redact it).
    pub dut_mcp_export_cache: HashMap<String, ExportedClientConfigDto>,
    /// Selected popup MCP endpoint/transport per DUT (display-only; never marks dirty).
    pub dut_mcp_targets: HashMap<String, mcp_endpoint::McpDisplayTarget>,
    pub a2a_cache: HashMap<String, (String, Option<String>, Option<String>)>,
    pub cache_refresh_gen: u64,
    pub sandbox_refresh_started: Option<Instant>,
    pub relay_board_selected: usize,
    pub relay_board_draft: Option<duthub_core::model::RelayBoard>,
    pub flash_output: String,
    pub media_output: String,
}

/// Probe summary output stored per flash preset (`(exit_code, elapsed_ms, stdout, stderr)`).
pub type FlashProbeOutput = Result<(Option<i32>, u128, String, String), String>;

/// Cross-frame `gpui-kit` color picker entity paired with its last synchronized hex value.
pub struct BoundColorPicker {
    pub state: Entity<ColorPickerState>,
    pub synced_hex: Option<String>,
    _subscription: Subscription,
}

impl BoundColorPicker {
    /// Wrap a color picker entity together with its change subscription.
    #[must_use]
    pub fn new(
        state: Entity<ColorPickerState>,
        synced_hex: Option<String>,
        subscription: Subscription,
    ) -> Self {
        Self {
            state,
            synced_hex,
            _subscription: subscription,
        }
    }
}

impl std::fmt::Debug for BoundColorPicker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundColorPicker")
            .field("synced_hex", &self.synced_hex)
            .finish_non_exhaustive()
    }
}

/// Cross-frame `gpui-kit` slider entity paired with its last synchronized numeric value.
pub struct BoundSlider {
    pub state: Entity<SliderState>,
    pub synced_value: f32,
    _subscription: Subscription,
}

impl BoundSlider {
    /// Wrap a slider entity together with its change/release subscription.
    #[must_use]
    pub fn new(state: Entity<SliderState>, synced_value: f32, subscription: Subscription) -> Self {
        Self {
            state,
            synced_value,
            _subscription: subscription,
        }
    }
}

impl std::fmt::Debug for BoundSlider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundSlider")
            .field("synced_value", &self.synced_value)
            .finish_non_exhaustive()
    }
}

/// Client-side state for the full Settings overlay pages.
#[derive(Debug, Default)]
pub struct SettingsUiState {
    pub serial_rule_selected: usize,
    pub selection_fg_picker: Option<BoundColorPicker>,
    pub selection_bg_picker: Option<BoundColorPicker>,
    pub cursor_blink_slider: Option<BoundSlider>,
    pub cursor_thickness_slider: Option<BoundSlider>,
    pub scroll_speed_slider: Option<BoundSlider>,
    pub tool_progress: HashMap<String, (u64, Option<u64>)>,
    pub tool_proxy_mode_draft: Option<DownloadProxyMode>,
    pub flash_preset_selected: usize,
    pub flash_preset_draft: Option<FlashToolPreset>,
    pub flash_probe_outputs: HashMap<String, FlashProbeOutput>,
    pub agent_reg_selected: usize,
    pub agent_reg_edit: Option<AgentDefinition>,
    pub agent_probe_result: Option<(bool, String)>,
    pub agent_env_selected: Option<String>,
    pub agent_credential_listener: Option<String>,
    pub provider_selected: usize,
    pub provider_test_output: Option<String>,
    pub import_json_draft: String,
    /// Cached list of domains (`root` plus custom domains) from `domain.list`.
    pub domains_cache: Vec<DomainDetailDto>,
    /// Whether `domain.list` has completed at least once for the active target.
    pub domains_loaded: bool,
    /// Whether an async `domain.list` fetch is currently in flight.
    pub domains_loading: bool,
    /// Monotonic generation guarding `domain.list` responses against stale overwrites.
    pub domains_refresh_gen: u64,
    /// Currently selected domain ID on `SettingsPage::Domains`.
    pub selected_domain_id: Option<String>,
    /// Cached shared/inherited images for [`Self::domain_images_for`].
    pub domain_images_cache: Vec<DomainImageDto>,
    /// Domain ID whose shared images are stored in [`Self::domain_images_cache`].
    pub domain_images_for: Option<String>,
    /// Domain ID whose async `domain.images_list` fetch is currently in flight.
    pub domain_images_loading: Option<String>,
    /// Whether the Domains page is currently displaying the New Domain form.
    pub domain_creating: bool,
    /// Draft parent domain ID for create/edit on `SettingsPage::Domains`.
    pub domain_draft_parent: Option<String>,
    /// Draft allowed-actions cap (`None` = inherit parent; `Some` = explicit restriction).
    pub domain_draft_actions: Option<Vec<String>>,
    /// Per-domain `.mcp.json` exports cached on demand (`config.get` redacts tokens).
    pub domain_mcp_export_cache: HashMap<String, ExportedClientConfigDto>,
    /// Selected popup MCP endpoint/transport per domain (shared by Settings → MCP & Domains).
    pub domain_mcp_targets: HashMap<String, mcp_endpoint::McpDisplayTarget>,
    /// Domain whose `.mcp.json` preview block is expanded.
    pub expanded_domain_mcp_config: Option<String>,
    /// Domain ID awaiting inline delete confirmation.
    pub pending_delete_domain_id: Option<String>,
    /// Index of the expanded third-party license notice in Settings > About.
    pub expanded_license: Option<usize>,
}

impl SettingsUiState {
    /// Reset server-scoped caches when switching daemon targets.
    pub fn reset_for_target_switch(&mut self) {
        self.selection_fg_picker = None;
        self.selection_bg_picker = None;
        self.cursor_blink_slider = None;
        self.cursor_thickness_slider = None;
        self.scroll_speed_slider = None;
        self.tool_progress.clear();
        self.tool_proxy_mode_draft = None;
        self.flash_preset_selected = 0;
        self.flash_preset_draft = None;
        self.flash_probe_outputs.clear();
        self.agent_reg_edit = None;
        self.agent_probe_result = None;
        self.agent_credential_listener = None;
        self.provider_test_output = None;
        self.domains_cache.clear();
        self.domains_loaded = false;
        self.domains_loading = false;
        self.domains_refresh_gen = self.domains_refresh_gen.wrapping_add(1);
        self.selected_domain_id = None;
        self.domain_images_cache.clear();
        self.domain_images_for = None;
        self.domain_images_loading = None;
        self.domain_creating = false;
        self.domain_draft_parent = None;
        self.domain_draft_actions = None;
        self.domain_mcp_export_cache.clear();
        self.domain_mcp_targets.clear();
        self.expanded_domain_mcp_config = None;
        self.pending_delete_domain_id = None;
    }

    /// Toggle the expanded third-party license notice in Settings > About.
    pub fn toggle_license(&mut self, index: usize) {
        self.expanded_license = if self.expanded_license == Some(index) {
            None
        } else {
            Some(index)
        };
    }
}

impl Default for ConnectionUiState {
    fn default() -> Self {
        Self {
            open: false,
            scoped_dut_id: None,
            pane_width: px(460.),
            new_connection: None,
            editing_new_connection: false,
            editing_dut: None,
            dirty: false,
            collapsed_panels: HashMap::new(),
            collapsed_capture_sources: HashSet::new(),
            mcp_switch_draft: None,
            mcp_loopback_draft: None,
            expanded_mcp_config: None,
            quick_domain_creating: false,
            agents: AgentsFile::default(),
            agents_revision: 0,
            bindings: AgentBindingsFile::default(),
            bindings_revision: 0,
            usb_devices: None,
            media_devices: None,
            video_modes: HashMap::new(),
            sandbox_cache: None,
            heartbeat_cache: HashMap::new(),
            lease_cache: HashMap::new(),
            dut_mcp_export_cache: HashMap::new(),
            dut_mcp_targets: HashMap::new(),
            a2a_cache: HashMap::new(),
            cache_refresh_gen: 0,
            sandbox_refresh_started: None,
            relay_board_selected: 0,
            relay_board_draft: None,
            flash_output: String::new(),
            media_output: String::new(),
        }
    }
}

impl ConnectionUiState {
    /// Clear server-specific caches and drafts when switching local/remote daemon targets.
    pub fn reset_for_target_switch(&mut self) {
        self.open = false;
        self.scoped_dut_id = None;
        self.new_connection = None;
        self.editing_new_connection = false;
        self.editing_dut = None;
        self.dirty = false;
        self.mcp_switch_draft = None;
        self.mcp_loopback_draft = None;
        self.expanded_mcp_config = None;
        self.quick_domain_creating = false;
        self.usb_devices = None;
        self.media_devices = None;
        self.video_modes.clear();
        self.sandbox_cache = None;
        self.heartbeat_cache.clear();
        self.lease_cache.clear();
        self.dut_mcp_export_cache.clear();
        self.dut_mcp_targets.clear();
        self.a2a_cache.clear();
        self.cache_refresh_gen = self.cache_refresh_gen.wrapping_add(1);
        self.sandbox_refresh_started = None;
        self.relay_board_draft = None;
        self.flash_output.clear();
        self.media_output.clear();
    }

    /// Return the currently edited DUT (either the in-progress new connection or selected working copy).
    #[must_use]
    pub fn selected<'a>(
        &'a self,
        saved: &'a [DutConfig],
        selected_id: Option<&str>,
    ) -> Option<&'a DutConfig> {
        if self.editing_new_connection
            && let Some(draft) = &self.new_connection
        {
            return Some(&draft.dut);
        }
        if let Some(editing) = &self.editing_dut {
            return Some(editing);
        }
        selected_id
            .and_then(|id| saved.iter().find(|d| d.id == id))
            .or_else(|| saved.first())
    }

    /// Mutable access to the active editing DUT (creating the working clone from saved if needed).
    pub fn selected_mut<'a>(
        &'a mut self,
        saved: &[DutConfig],
        selected_id: Option<&str>,
    ) -> Option<&'a mut DutConfig> {
        if self.editing_new_connection {
            return self.new_connection.as_mut().map(|draft| &mut draft.dut);
        }
        if self.editing_dut.is_none() {
            let found = selected_id
                .and_then(|id| saved.iter().find(|d| d.id == id))
                .or_else(|| saved.first())
                .cloned()?;
            self.editing_dut = Some(found);
        }
        self.editing_dut.as_mut()
    }
}

/// Shared collapsible accordion wrapper matching `legacy` Connection Management style.
pub struct ConnectionPanel {
    key: &'static str,
    icon: &'static str,
    title: SharedString,
    control: Option<AnyElement>,
}

impl std::fmt::Debug for ConnectionPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionPanel")
            .field("key", &self.key)
            .field("icon", &self.icon)
            .field("title", &self.title)
            .field("has_control", &self.control.is_some())
            .finish()
    }
}

impl ConnectionPanel {
    #[must_use]
    pub fn new(key: &'static str, icon: &'static str, title: &str) -> Self {
        Self {
            key,
            icon,
            title: title.to_owned().into(),
            control: None,
        }
    }

    #[must_use]
    pub fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }

    pub fn render(
        self,
        w: &mut Workbench,
        body: Option<Div>,
        p: &'static Palette,
        cx: &mut Context<Workbench>,
    ) -> Div {
        let Some(dut_id) = w.selected_dut_view().map(|d| d.id.clone()) else {
            return div();
        };
        let key = self.key;
        let collapsed = w
            .conn
            .collapsed_panels
            .get_mut(&dut_id)
            .is_some_and(|panels| {
                if body.is_none() {
                    panels.remove(key);
                }
                panels.contains(key)
            });
        let header = if body.is_some() {
            let toggle_dut = dut_id;
            let title = Button::new(key)
                .ghost()
                .px(px(4.))
                .text_color(p.text)
                .icon(
                    crate::icons::kit_icon(self.icon)
                        .size(px(17.))
                        .text_color(p.accent),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight(670.0))
                        .text_color(p.text)
                        .child(self.title),
                )
                .child(
                    crate::icons::kit_icon(if collapsed {
                        "chevron-right"
                    } else {
                        "chevron-down"
                    })
                    .size(px(14.))
                    .text_color(p.muted),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let panels = this
                        .conn
                        .collapsed_panels
                        .entry(toggle_dut.clone())
                        .or_default();
                    if !panels.remove(key) {
                        panels.insert(key);
                    }
                    cx.notify();
                }));
            panel_header_row(p).child(title)
        } else {
            panel_head(self.icon, &self.title, p)
        };
        collapsible_panel(
            header.children(self.control),
            body.filter(|_| !collapsed),
            p,
        )
    }
}

#[must_use]
pub fn collapsible_panel(header: Div, body: Option<Div>, p: &'static Palette) -> Div {
    div()
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .rounded(px(12.))
        .min_w_0()
        .child(header.when(body.is_none(), Styled::border_b_0))
        .children(body.map(|body| div().px(px(18.)).py(px(18.)).max_w(px(780.)).child(body)))
}

#[must_use]
pub fn panel_shell(title_icon: &str, title: &str, body: Div, p: &'static Palette) -> Div {
    collapsible_panel(panel_head(title_icon, title, p), Some(body), p)
}

#[must_use]
pub fn setting_row(title: &str, desc: &str, control: impl IntoElement, p: &'static Palette) -> Div {
    let mut labels = div().flex_1().min_w_0().child(
        div()
            .text_size(px(12.))
            .font_weight(gpui_kit::FontWeight(600.0))
            .text_color(p.text)
            .child(SharedString::from(title.to_string())),
    );
    if !desc.is_empty() {
        labels = labels.child(
            div()
                .mt(px(3.))
                .text_size(px(11.))
                .text_color(p.muted)
                .child(SharedString::from(desc.to_string())),
        );
    }
    div()
        .flex()
        .items_center()
        .gap(px(18.))
        .py(px(14.))
        .border_b_1()
        .border_color(p.line)
        .child(labels)
        .child(div().flex_shrink_0().max_w_full().child(control))
}

pub fn endpoint_copy_row(
    label: &str,
    value: &str,
    id: &str,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let copy = value.to_owned();
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .py(px(3.))
        .child(
            div()
                .flex_none()
                .whitespace_nowrap()
                .child(subtle(label, p)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(11.))
                .font_family(crate::theme::MONO_FONT)
                .text_color(p.accent)
                .overflow_hidden()
                .child(SharedString::from(copy.clone())),
        )
        .child(
            icon_btn(id.to_owned(), "copy", p)
                .w(px(28.))
                .h(px(28.))
                .accessibility_label(i18n::label("copySelection"))
                .tooltip(i18n::label("copySelection"))
                .on_click(cx.listener(move |this, _ev, _win, cx| {
                    copy_text(cx, &copy);
                    this.status_toast = Some(i18n::label("addressCopied").to_owned());
                    cx.notify();
                })),
        )
}

pub fn config_block(
    id: impl Into<SharedString>,
    label: Option<&str>,
    text: &str,
    copy_label: &str,
    toast: &str,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Div {
    let id: SharedString = id.into();
    let copy = text.to_owned();
    let toast = toast.to_owned();
    let mut lines = div().flex().flex_col().line_height(px(17.));
    for (index, line) in text.lines().enumerate() {
        lines = lines.child(
            div()
                .when(index < 2, |line| line.pr(px(30.)))
                .font_family(crate::theme::MONO_FONT)
                .text_size(px(11.))
                .text_color(p.text)
                .whitespace_nowrap()
                .child(SharedString::from(line.to_owned())),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(px(6.))
        .py(px(4.))
        .children(label.map(|l| subtle(l, p)))
        .child(
            div()
                .relative()
                .rounded(px(6.))
                .bg(p.term)
                .p(px(10.))
                .overflow_hidden()
                .child(lines)
                .child(
                    div().absolute().top(px(5.)).right(px(5.)).child(
                        icon_btn(id, "copy", p)
                            .w(px(28.))
                            .h(px(28.))
                            .accessibility_label(copy_label)
                            .tooltip(copy_label)
                            .on_click(cx.listener(move |this, _ev, _win, cx| {
                                copy_text(cx, &copy);
                                this.status_toast = Some(toast.clone());
                                cx.notify();
                            })),
                    ),
                ),
        )
}

/// Resolve the active server's real LAN IP address (`network_interfaces`,
/// `mcp_status.lan_ip`, `advertised_host`, then the SSH remote host).
#[must_use]
pub fn detected_lan_ip(w: &Workbench) -> Option<String> {
    if let Some(ip) = w
        .mcp_status
        .as_ref()
        .and_then(|s| {
            s.network_interfaces
                .iter()
                .find(|i| i.kind == duthub_core::net::NetworkKind::Lan)
                .map(|i| i.ip.as_str())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "127.0.0.1" && *s != "localhost" && *s != "0.0.0.0")
    {
        return Some(ip.to_owned());
    }
    if let Some(ip) = w
        .mcp_status
        .as_ref()
        .and_then(|s| s.lan_ip.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "127.0.0.1" && *s != "localhost" && *s != "0.0.0.0")
    {
        return Some(ip.to_owned());
    }
    if let Some(ip) = w
        .mcp_status
        .as_ref()
        .and_then(|s| s.advertised_host.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "127.0.0.1" && *s != "localhost" && *s != "0.0.0.0")
    {
        return Some(ip.to_owned());
    }
    w.core
        .target()
        .address
        .filter(|s| !s.trim().is_empty() && s != "127.0.0.1" && s != "localhost")
}

/// Localized MCP endpoint label key and URL for one DUT.
///
/// `lan_enabled` is the LAN master switch; `loopback_only` narrows a single
/// DUT on top of it. Without a detected LAN address the endpoint falls back to
/// loopback while callers may surface `mcpLanNoIp`.
#[must_use]
pub fn mcp_endpoint_display(
    port: u16,
    lan_ip: Option<&str>,
    loopback_only: bool,
    lan_enabled: bool,
) -> (&'static str, String) {
    match (lan_enabled && !loopback_only, lan_ip) {
        (true, Some(ip)) => (
            "mcpLanAddress",
            format!("http://{}:{port}/mcp", ip.trim_end_matches('/')),
        ),
        _ => ("mcpLocalAddress", format!("http://127.0.0.1:{port}/mcp")),
    }
}

/// Standardized Settings page section container matching `legacy`.
#[must_use]
pub fn settings_panel(
    title_icon: &str,
    title: &str,
    right: Option<&str>,
    body: Div,
    p: &'static Palette,
) -> Div {
    let mut head = panel_head(title_icon, title, p);
    if let Some(right) = right {
        head = head.child(subtle(right, p));
    }
    settings_panel_with_header(head, body, p)
}

/// Settings panel wrapper given a prebuilt header row.
#[must_use]
pub fn settings_panel_with_header(head: Div, body: Div, p: &'static Palette) -> Div {
    div()
        .border_b_1()
        .border_color(p.line)
        .child(head)
        .child(div().pt(px(7.)).pb(px(20.)).child(body))
}

/// Format an MCP listener endpoint string showing either real server LAN IP or loopback.
#[must_use]
pub fn listener_endpoint_label(port: u16, lan_ip: Option<&str>) -> String {
    match lan_ip {
        Some(ip) => format!("http://{ip}:{port}/mcp"),
        None => format!("http://127.0.0.1:{port}/mcp"),
    }
}

/// Map an [`AlertSource`] to its localized i18n label key.
#[must_use]
pub const fn alert_source_label_key(source: AlertSource) -> &'static str {
    match source {
        AlertSource::Heartbeat => "heartbeatTitle",
        AlertSource::Serial => "serialTitle",
        AlertSource::Control => "controlDevice",
        AlertSource::Flash => "flashTitle",
        AlertSource::Agent => "agent",
        AlertSource::Relay => "relayTitle",
        AlertSource::AgentNotice => "agentNoticeAlertTitle",
        AlertSource::SerialGarbled => "serialGarbledTitle",
        AlertSource::Media => "deviceMonitor",
        AlertSource::UsbDebug => "usbDebugTitle",
        AlertSource::DutDirectory => "dutDirectoryAlertTitle",
    }
}

fn settings_form_binding(scope: Option<String>) -> FormBinding<'static, Workbench> {
    FormBinding {
        scope,
        get_value: &|w, id| w.settings_input_value(id),
        set_value: |w, id, v| w.settings_input_set(id, v),
        on_focus: |_w, _id| {},
        on_enter: |w, id, _shift, _window, cx| {
            if matches!(id, In::CfgSearch) && !w.settings_search.trim().is_empty() {
                w.open_first_setting_search_result(cx);
            }
        },
        inputs_mut: |w| &mut w.form,
        inputs_ref: |w| &w.form,
        scope_for: |w, id| Some(w.settings_editor_scope(id)),
    }
}

/// Per-DUT Alert settings accordion panel inside Connection Management.
pub fn alerts_panel(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let Some(dut) = w.selected_dut_view().cloned() else {
        return div();
    };
    let id = dut.id;
    let settings = w
        .duts_file
        .alerts_by_dut
        .get(&id)
        .cloned()
        .unwrap_or_default();
    let enabled = settings.enabled;
    let toggle_id = id.clone();
    let header = ConnectionPanel::new("alertsTitle", "alert", i18n::label("alertsTitle")).control(
        toggle("opt-alerts-enabled", enabled, p).on_click(cx.listener(
            move |this, checked: &bool, _, cx| {
                this.edit_dut_alerts(&toggle_id, |cfg| cfg.enabled = *checked);
                cx.notify();
            },
        )),
    );
    if !enabled {
        return header.render(w, None, p, cx);
    }
    let garbled_on = !settings
        .suppressed_sources
        .iter()
        .any(|key| key == AlertSource::SerialGarbled.key());
    let garbled_id = id.clone();
    let agent_notice_on = !settings
        .suppressed_sources
        .iter()
        .any(|key| key == AlertSource::AgentNotice.key());
    let agent_notice_id = id;
    let rows = div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(setting_row(
            i18n::label("serialGarbledTitle"),
            "",
            toggle("opt-serial-garbled", garbled_on, p).on_click(cx.listener(
                move |this, checked: &bool, _, cx| {
                    let source = AlertSource::SerialGarbled;
                    this.edit_dut_alerts(&garbled_id, |cfg| {
                        if *checked {
                            cfg.suppressed_sources.retain(|key| key != source.key());
                        } else if !cfg.suppressed_sources.iter().any(|key| key == source.key()) {
                            cfg.suppressed_sources.push(source.key().into());
                        }
                    });
                    cx.notify();
                },
            )),
            p,
        ))
        .child(setting_row(
            i18n::label("agentNoticeAlertTitle"),
            "",
            toggle("opt-alert-agent-notice", agent_notice_on, p).on_click(cx.listener(
                move |this, checked: &bool, _, cx| {
                    let source = AlertSource::AgentNotice;
                    this.edit_dut_alerts(&agent_notice_id, |cfg| {
                        if *checked {
                            cfg.suppressed_sources.retain(|key| key != source.key());
                        } else if !cfg.suppressed_sources.iter().any(|key| key == source.key()) {
                            cfg.suppressed_sources.push(source.key().into());
                        }
                    });
                    cx.notify();
                },
            )),
            p,
        ));
    header.render(w, Some(rows), p, cx)
}

/// Optional lease release button in the connection footer.
pub fn connection_lease_action(
    w: &Workbench,
    p: &'static Palette,
    cx: &mut Context<Workbench>,
) -> Option<Button> {
    let dut_id = w.selected_dut_view()?.id.clone();
    let lease = w.conn.lease_cache.get(&dut_id)?;
    let held_by_gui = !lease.temporary
        && lease
            .holder
            .as_deref()
            .is_some_and(|holder| holder.starts_with("GUI"));
    let label = match lease.phase.as_str() {
        _ if lease.manual_control => i18n::label("leaseActionReleaseManual"),
        "held" if held_by_gui => i18n::label("leaseActionRelease"),
        _ => return None,
    };
    let manual_control = lease.manual_control;
    Some(
        btn("connection-lease-action", label, BtnVariant::Tiny, p).on_click(cx.listener(
            move |this, _, _, cx| {
                if manual_control {
                    match this.core.lease_set_manual_control(false) {
                        Ok(()) => {
                            this.manual_control = false;
                            this.status_toast =
                                Some(i18n::label("manualControlReleased").to_owned());
                        }
                        Err(err) => {
                            this.status_toast = Some(err.to_string());
                        }
                    }
                } else {
                    let _ = this.core.lease_release_gui(&dut_id);
                }
                this.refresh_connection_runtime_info(&dut_id, cx);
                cx.notify();
            },
        )),
    )
}

#[must_use]
pub fn prompt_rule_description(_lang: Lang, rule: &PromptRule) -> &str {
    rule.description.as_deref().unwrap_or(rule.regex.as_str())
}

impl Workbench {
    pub(crate) fn selected_dut_view(&self) -> Option<&DutConfig> {
        self.conn
            .selected(&self.duts, self.selected_dut_id.as_deref())
    }

    pub(crate) fn selected_dut_mut(&mut self) -> Option<&mut DutConfig> {
        let selected_id = self.selected_dut_id.clone();
        self.conn.selected_mut(&self.duts, selected_id.as_deref())
    }

    pub(crate) fn edit_dut_alerts(
        &mut self,
        dut_id: &str,
        update: impl FnOnce(&mut AlertSettings),
    ) {
        let cfg = self
            .duts_file
            .alerts_by_dut
            .entry(dut_id.to_owned())
            .or_default();
        update(cfg);
        if self.is_live() {
            let _ = self
                .core
                .config_save_duts(&self.duts_file, Some(self.duts_revision));
            self.refresh_config();
        }
    }

    pub(crate) fn toggle_connection_dock(&mut self, cx: &mut Context<Self>) {
        if self.conn.open {
            self.release_all_holds();
            self.conn.open = false;
            self.conn.scoped_dut_id = None;
            self.form.close_dropdown();
        } else {
            self.conn.scoped_dut_id = self.active_tab_dut.clone();
            if let Some(id) = self.conn.scoped_dut_id.clone() {
                self.selected_dut_id = Some(id.clone());
                self.conn.editing_dut = self.duts.iter().find(|d| d.id == id).cloned();
                self.conn.dirty = false;
            } else if self.conn.editing_dut.is_none() {
                self.conn.editing_dut = self
                    .selected_dut_id
                    .as_deref()
                    .and_then(|id| self.duts.iter().find(|d| d.id == id))
                    .or_else(|| self.duts.first())
                    .cloned();
            }
            self.conn.editing_new_connection = false;
            self.conn.open = true;
            self.settings_overlay = None;
            self.clear_settings_search();
            self.refresh_connection_caches(cx);
        }
    }

    pub(crate) fn refresh_connection_caches(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        self.conn.cache_refresh_gen = self.conn.cache_refresh_gen.wrapping_add(1);
        let refresh_gen = self.conn.cache_refresh_gen;
        let target_id = self.core.target().id;
        let dut_id = self.selected_dut_view().map(|d| d.id.clone());

        // Fast batch: serial port list, sandbox proof, and per-DUT runtime state.
        let core_fast = self.core.clone();
        let target_fast = target_id.clone();
        cx.spawn(async move |weak, cx| {
            let (ports, sandbox, runtime) = cx
                .background_executor()
                .spawn(async move {
                    let ports = core_fast.ports_list().ok();
                    let sandbox = core_fast.sandbox_status().ok();
                    let runtime = dut_id.map(|id| {
                        let hb = core_fast.heartbeat_status(&id).ok();
                        let lease = core_fast.lease_status(&id).ok();
                        let a2a = core_fast.a2a_status(&id).ok().map(|(status, url)| {
                            let tok = core_fast.a2a_get_token(&id).ok();
                            (status, url, tok)
                        });
                        (id, hb, lease, a2a)
                    });
                    (ports, sandbox, runtime)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.core.target().id != target_fast
                    || this.conn.cache_refresh_gen != refresh_gen
                {
                    return;
                }
                if let Some(ports) = ports {
                    this.ports = ports;
                }
                if let Some(sandbox) = sandbox {
                    this.conn.sandbox_cache = Some((Instant::now(), sandbox));
                    this.conn.sandbox_refresh_started = None;
                }
                if let Some((id, hb, lease, a2a)) = runtime {
                    if let Some(hb) = hb {
                        this.conn.heartbeat_cache.insert(id.clone(), hb);
                    }
                    if let Some(lease) = lease {
                        this.manual_control = lease.manual_control;
                        this.conn.lease_cache.insert(id.clone(), lease);
                    }
                    if let Some(a2a) = a2a {
                        this.conn.a2a_cache.insert(id, a2a);
                    }
                }
                cx.notify();
            });
        })
        .detach();

        // USB debug enumeration spawns adb/hdc and can take hundreds of milliseconds.
        let core_usb = self.core.clone();
        let target_usb = target_id.clone();
        cx.spawn(async move |weak, cx| {
            let devs = cx
                .background_executor()
                .spawn(async move { core_usb.usb_list_devices().ok() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.core.target().id != target_usb || this.conn.cache_refresh_gen != refresh_gen
                {
                    return;
                }
                if let Some(devs) = devs {
                    this.conn.usb_devices = Some(devs);
                    cx.notify();
                }
            });
        })
        .detach();

        // Media enumeration spawns ffmpeg -list_devices and must never block UI clicks.
        let core_media = self.core.clone();
        cx.spawn(async move |weak, cx| {
            let media = cx
                .background_executor()
                .spawn(async move { core_media.media_list_devices().ok() })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.core.target().id != target_id || this.conn.cache_refresh_gen != refresh_gen
                {
                    return;
                }
                if let Some(media) = media {
                    this.conn.media_devices = Some(media);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn refresh_connection_runtime_info(&mut self, dut_id: &str, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let target_id = self.core.target().id;
        let core = self.core.clone();
        let dut_id = dut_id.to_owned();
        cx.spawn(async move |weak, cx| {
            let (dut_id, hb, lease, a2a) = cx
                .background_executor()
                .spawn(async move {
                    let hb = core.heartbeat_status(&dut_id).ok();
                    let lease = core.lease_status(&dut_id).ok();
                    let a2a = core.a2a_status(&dut_id).ok().map(|(status, url)| {
                        let tok = core.a2a_get_token(&dut_id).ok();
                        (status, url, tok)
                    });
                    (dut_id, hb, lease, a2a)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                if this.core.target().id != target_id {
                    return;
                }
                if let Some(hb) = hb {
                    this.conn.heartbeat_cache.insert(dut_id.clone(), hb);
                }
                if let Some(lease) = lease {
                    this.manual_control = lease.manual_control;
                    this.conn.lease_cache.insert(dut_id.clone(), lease);
                }
                if let Some(a2a) = a2a {
                    this.conn.a2a_cache.insert(dut_id, a2a);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn cached_sandbox_status(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<SandboxStatusDto> {
        let cached = self.conn.sandbox_cache.as_ref().map(|(_, s)| s.clone());
        if !self.is_live() {
            return cached;
        }
        let stale = self
            .conn
            .sandbox_cache
            .as_ref()
            .is_none_or(|(ts, _)| ts.elapsed().as_secs() >= 10);
        let in_flight = self
            .conn
            .sandbox_refresh_started
            .is_some_and(|ts| ts.elapsed().as_secs() < 10);
        if stale && !in_flight {
            self.conn.sandbox_refresh_started = Some(Instant::now());
            let target_id = self.core.target().id;
            let core = self.core.clone();
            cx.spawn(async move |weak, cx| {
                let status = cx
                    .background_executor()
                    .spawn(async move { core.sandbox_status().ok() })
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    if this.core.target().id != target_id {
                        return;
                    }
                    this.conn.sandbox_refresh_started = None;
                    if let Some(status) = status {
                        this.conn.sandbox_cache = Some((Instant::now(), status));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cached
    }

    pub(crate) fn settings_editor_scope(&self, id: In) -> String {
        match id {
            In::SerialRuleDescription | In::SerialRuleRegex => {
                format!("rule:{}", self.settings_ui.serial_rule_selected)
            }
            In::AgentRegName | In::AgentRegProgram | In::AgentRegArgs | In::AgentRegEnvKeys => {
                format!("agent-reg:{}", self.settings_ui.agent_reg_selected)
            }
            In::HostName | In::HostAddress | In::HostKeyPath => format!(
                "host:{}",
                self.host_form.editing_id.as_deref().unwrap_or("new")
            ),
            In::DomainName | In::DomainDescription | In::DomainMcpPort => format!(
                "{}::domain::{}",
                self.core.target().id,
                if self.settings_ui.domain_creating {
                    "new"
                } else {
                    self.settings_ui
                        .selected_domain_id
                        .as_deref()
                        .unwrap_or(duthub_core::domain::ROOT_DOMAIN_ID)
                }
            ),
            _ => format!("target:{}", self.core.target().id),
        }
    }

    pub(crate) fn settings_input_value(&self, id: In) -> String {
        if let Some(draft) = self.form.drafts.get(&id)
            && (!draft.is_empty() || id.preserves_empty_draft())
        {
            return draft.clone();
        }
        match id {
            In::CfgSearch => self.settings_search.clone(),
            In::AdbExe => self.settings.tools.adb_executable.clone(),
            In::HdcExe => self.settings.tools.hdc_executable.clone(),
            In::WorkDir => self.settings.workspace_dir.clone().unwrap_or_default(),
            In::DutStorageGib => self
                .settings
                .dut_storage_gib
                .map_or_else(String::new, |v| v.to_string()),
            In::SerialAgentMarker => self
                .settings
                .serial
                .effective_agent_command_marker()
                .to_owned(),
            In::SerialScrollback => self
                .settings
                .serial
                .scrollback_rows
                .unwrap_or(duthub_core::model::DEFAULT_SCROLLBACK_ROWS)
                .to_string(),
            In::SerialRuleRegex | In::SerialRuleDescription => {
                let mut rules = self.settings.serial.highlight_rules.clone();
                if rules.is_empty() {
                    rules = self.settings.serial.default_highlight_rules();
                }
                rules
                    .get(self.settings_ui.serial_rule_selected)
                    .map_or_default(|rule| match id {
                        In::SerialRuleRegex => rule.regex.clone(),
                        In::SerialRuleDescription => rule.description.clone().unwrap_or_default(),
                        _ => String::new(),
                    })
            }
            In::ProxyUrl => self.settings.tools.download.proxy.url.clone(),
            In::ToolDownloadUrl(tool_id) => self
                .settings
                .tools
                .download
                .urls
                .get(tool_id)
                .cloned()
                .unwrap_or_default(),
            In::AgentAccessPort => self.settings.agent_access.http_port.to_string(),
            In::AgentAccessTtl => self.settings.agent_access.lease_ttl_secs.to_string(),
            In::DomainName => {
                if self.settings_ui.domain_creating {
                    String::new()
                } else {
                    let sel = self
                        .settings_ui
                        .selected_domain_id
                        .as_deref()
                        .unwrap_or(duthub_core::domain::ROOT_DOMAIN_ID);
                    self.settings_ui
                        .domains_cache
                        .iter()
                        .find(|d| d.id == sel)
                        .map_or_else(String::new, |d| d.name.clone())
                }
            }
            In::DomainDescription => {
                if self.settings_ui.domain_creating {
                    String::new()
                } else {
                    let sel = self
                        .settings_ui
                        .selected_domain_id
                        .as_deref()
                        .unwrap_or(duthub_core::domain::ROOT_DOMAIN_ID);
                    self.settings_ui
                        .domains_cache
                        .iter()
                        .find(|d| d.id == sel)
                        .map_or_else(String::new, |d| d.description.clone())
                }
            }
            In::DomainMcpPort => {
                let sel = self
                    .settings_ui
                    .selected_domain_id
                    .as_deref()
                    .unwrap_or(duthub_core::domain::ROOT_DOMAIN_ID);
                self.settings_ui
                    .domains_cache
                    .iter()
                    .find(|d| d.id == sel)
                    .filter(|d| d.mcp.port != 0)
                    .map_or_else(String::new, |d| d.mcp.port.to_string())
            }
            In::A2aName => self
                .settings
                .a2a
                .as_ref()
                .map_or_else(|| "Duthub Agent".to_owned(), |a| a.agent_name.clone()),
            In::A2aPort => self
                .settings
                .a2a
                .as_ref()
                .map_or_else(|| "8790".to_owned(), |a| a.port.to_string()),
            In::Media(MediaField::Ffmpeg) => self.settings.tools.capture.ffmpeg.clone(),
            In::Media(MediaField::Ffplay) => self.settings.tools.capture.ffplay.clone(),
            In::Media(MediaField::Listen) => self.settings.tools.capture.listen_ip.clone(),
            In::HostName => self.host_form.label.clone(),
            In::HostAddress => self.host_form.address.clone(),
            In::HostKeyPath => self.host_form.key_path.clone(),
            In::AgentRegName | In::AgentRegProgram | In::AgentRegArgs | In::AgentRegEnvKeys => self
                .settings_ui
                .agent_reg_edit
                .as_ref()
                .or_else(|| {
                    self.conn
                        .agents
                        .agents
                        .get(self.settings_ui.agent_reg_selected)
                })
                .map_or_default(|agent| match id {
                    In::AgentRegName => agent.name.clone(),
                    In::AgentRegProgram => agent.program.clone().unwrap_or_default(),
                    In::AgentRegArgs => agent.args.join(" "),
                    In::AgentRegEnvKeys => agent.env_keys.join(", "),
                    _ => String::new(),
                }),
            _ => String::new(),
        }
    }

    pub(crate) fn settings_input_set(&mut self, id: In, value: String) {
        match id {
            In::CfgSearch => self.settings_search.clone_from(&value),
            In::HostName => self.host_form.label.clone_from(&value),
            In::HostAddress => self.host_form.address.clone_from(&value),
            In::HostKeyPath => self.host_form.key_path.clone_from(&value),
            _ => {}
        }
        self.form.drafts.insert(id, value);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI text field wrapper forwards id, value, placeholder, mono, palette, window, and context"
    )]
    pub(crate) fn settings_text_field(
        &mut self,
        id: In,
        value: &str,
        placeholder: &str,
        mono: bool,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::input::Input {
        let binding = settings_form_binding(Some(self.settings_editor_scope(id)));
        text_field(self, &binding, id, value, placeholder, mono, p, window, cx)
    }

    pub(crate) fn settings_masked_field(
        &mut self,
        id: In,
        value: &str,
        placeholder: &str,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::component::input::Input {
        let binding = settings_form_binding(Some(self.settings_editor_scope(id)));
        masked_field(self, &binding, id, value, placeholder, p, window, cx)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "GPUI select wrapper forwards key, label, items, selection, callback, palette, and context"
    )]
    pub(crate) fn settings_select_field(
        &mut self,
        key: &'static str,
        label: String,
        items: Vec<(String, usize)>,
        selected: Option<usize>,
        on_change: SelectChangeFn<Self>,
        p: &'static Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        select_field(
            self,
            |w| &w.form,
            |w| &mut w.form,
            key,
            label,
            items,
            selected,
            on_change,
            p,
            cx,
        )
    }

    pub(crate) fn suppress_alert_source_globally(&mut self, source: AlertSource) {
        if self.is_live() {
            let _ = self.core.alert_suppress(source);
            self.refresh_config();
        }
    }

    pub(crate) fn unsuppress_alert_source_globally(&mut self, source: AlertSource) {
        if self.is_live() {
            let _ = self.core.alert_unsuppress(source);
            self.refresh_config();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ExportedClientConfigDto, SettingsUiState};

    #[test]
    fn settings_ui_state_toggles_expanded_license() {
        let mut ui = SettingsUiState::default();
        assert_eq!(ui.expanded_license, None);

        ui.toggle_license(0);
        assert_eq!(ui.expanded_license, Some(0));

        ui.toggle_license(1);
        assert_eq!(ui.expanded_license, Some(1));

        ui.toggle_license(1);
        assert_eq!(ui.expanded_license, None);
    }

    #[test]
    fn settings_ui_state_resets_domain_mcp_preview_cache_on_target_switch() {
        let mut ui = SettingsUiState {
            expanded_domain_mcp_config: Some("root".to_owned()),
            ..Default::default()
        };
        ui.domain_mcp_export_cache.insert(
            "root".to_owned(),
            ExportedClientConfigDto {
                server_name: "duthub".to_owned(),
                url: "http://127.0.0.1:8797/mcp".to_owned(),
                config_json: "{}".to_owned(),
                token: "dth-secret".to_owned(),
            },
        );
        ui.reset_for_target_switch();
        assert_eq!(ui.expanded_domain_mcp_config, None);
        assert!(ui.domain_mcp_export_cache.is_empty());
    }
}
