//! Cross-frame `gpui-kit` form input state, scoped resynchronization, and combobox/select widgets.
//!
//! Keeps GPUI `InputState` and `TextareaState` entities alive across render frames while
//! binding each editor to a `(target_server, entity_id)` scope so switching DUTs or servers
//! cleanly resynchronizes displayed values without losing in-progress edits on unchanged targets.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use duthub_core::HeartbeatConfig;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AppContext, Context, Div, Entity, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, TestSupportExt, Window, deferred, div, px,
};

use crate::icons::icon;
use crate::theme::{MONO_FONT, Palette};

/// Capture source variant for media binding form keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaSourceKey {
    Hdmi,
    Camera,
    Device(usize),
}

/// Media settings / per-DUT capture form field identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaField {
    Ffmpeg,
    Ffplay,
    Listen,
    Name(MediaSourceKey),
    Description(MediaSourceKey),
    Video(MediaSourceKey),
    Audio(MediaSourceKey),
    Size(MediaSourceKey),
    Rate(MediaSourceKey),
    Port(MediaSourceKey),
}

impl MediaField {
    /// Stable base string key for input IDs and accessibility attributes.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg-exe",
            Self::Ffplay => "ffplay-exe",
            Self::Listen => "media-listen-ip",
            Self::Description(MediaSourceKey::Hdmi) => "hdmi-desc",
            Self::Video(MediaSourceKey::Hdmi) => "hdmi-video",
            Self::Audio(MediaSourceKey::Hdmi) => "hdmi-audio",
            Self::Size(MediaSourceKey::Hdmi) => "hdmi-size",
            Self::Rate(MediaSourceKey::Hdmi) => "hdmi-rate",
            Self::Port(MediaSourceKey::Hdmi) => "hdmi-port",
            Self::Description(MediaSourceKey::Camera) => "camera-desc",
            Self::Video(MediaSourceKey::Camera) => "camera-video",
            Self::Audio(MediaSourceKey::Camera) => "camera-audio",
            Self::Size(MediaSourceKey::Camera) => "camera-size",
            Self::Rate(MediaSourceKey::Camera) => "camera-rate",
            Self::Port(MediaSourceKey::Camera) => "camera-port",
            Self::Name(_) => "capture-name",
            Self::Description(MediaSourceKey::Device(_)) => "capture-desc",
            Self::Video(MediaSourceKey::Device(_)) => "capture-video",
            Self::Audio(MediaSourceKey::Device(_)) => "capture-audio",
            Self::Size(MediaSourceKey::Device(_)) => "capture-size",
            Self::Rate(MediaSourceKey::Device(_)) => "capture-rate",
            Self::Port(MediaSourceKey::Device(_)) => "capture-port",
        }
    }

    /// Unique element ID accounting for dynamic capture device slots.
    #[must_use]
    pub fn element_id(self) -> SharedString {
        match self {
            Self::Name(MediaSourceKey::Device(i))
            | Self::Description(MediaSourceKey::Device(i))
            | Self::Video(MediaSourceKey::Device(i))
            | Self::Audio(MediaSourceKey::Device(i))
            | Self::Size(MediaSourceKey::Device(i))
            | Self::Rate(MediaSourceKey::Device(i))
            | Self::Port(MediaSourceKey::Device(i)) => format!("{}-{i}", self.key()).into(),
            _ => self.key().into(),
        }
    }

    /// Unique dropdown key accounting for dynamic device slots.
    #[must_use]
    pub fn control_key(self) -> Cow<'static, str> {
        match self {
            Self::Size(MediaSourceKey::Device(id)) | Self::Rate(MediaSourceKey::Device(id)) => {
                format!("{}-{id}", self.key()).into()
            }
            _ => self.key().into(),
        }
    }

    /// Whether this field belongs to a per-DUT binding rather than global tool settings.
    #[must_use]
    pub const fn is_dut(self) -> bool {
        !matches!(self, Self::Ffmpeg | Self::Ffplay | Self::Listen)
    }
}

/// Relay built-in description or custom relay key form field identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelayField {
    BuiltinDesc(&'static str),
    CustomName(usize),
    CustomDesc(usize),
}

/// Identifies a text input or textarea field managed by [`FormInputs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum In {
    Find,
    CfgSearch,
    Target,
    Prompt,
    AgentModel,
    GoosePath,
    AgentRegName,
    AgentRegProgram,
    AgentRegArgs,
    AgentRegEnvKeys,
    AgentRegEnvValue,
    Port,
    Baud,
    SessionBaud,
    AdbSerial,
    DutName,
    BootReference,
    BootSimilarity,
    RelayNode,
    RelayBoardName,
    RelayBoardNode,
    FlashPresetName,
    FlashPresetExe,
    PduAddress,
    PduCredential,
    McpUrl,
    McpCommand,
    McpArgs,
    McpCwd,
    McpEnv,
    SerialRuleRegex,
    SerialRuleDescription,
    SerialAgentMarker,
    SerialScrollback,
    CaptureIdle,
    AdbExe,
    HdcExe,
    WorkDir,
    DutStorageGib,
    HeartbeatInterval,
    HeartbeatCommand,
    HeartbeatExpectedResponse,
    AgentAccessPort,
    AgentAccessExtraPort,
    AgentAccessTtl,
    AgentAccessCredName,
    DomainName,
    DomainDescription,
    DomainMcpPort,
    QuickDomainName,
    DutMcpPort,
    DutA2aPort,
    DutA2aName,
    ProxyUrl,
    ToolDownloadUrl(&'static str),
    Media(MediaField),
    Relay(RelayField),
    A2aName,
    A2aPort,
    CmdName,
    CmdValue,
    CmdIcon,
    PeerName,
    PeerUrl,
    RenameName,
    // Create Connection modal / page drafts
    CreateName,
    CreatePort,
    CreateBaud,
    CreateAdbSerial,
    CreateAgentProgram,
    // Remote host modal / settings form inputs
    HostName,
    HostAddress,
    HostPort,
    HostUser,
    HostKeyPath,
    HostJump,
    HostPassword,
    HostPassphrase,
}

impl In {
    /// Stable identifier for GPUI elements and accessibility attributes.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::CfgSearch => "cfg-search",
            Self::Target => "target",
            Self::Prompt => "prompt",
            Self::AgentModel => "agent-model",
            Self::GoosePath => "goose-path",
            Self::AgentRegName => "agent-reg-name",
            Self::AgentRegProgram => "agent-reg-program",
            Self::AgentRegArgs => "agent-reg-args",
            Self::AgentRegEnvKeys => "agent-reg-env-keys",
            Self::AgentRegEnvValue => "agent-reg-env-value",
            Self::Port => "port",
            Self::Baud => "baud",
            Self::SessionBaud => "session-baud",
            Self::AdbSerial => "adb-serial",
            Self::DutName => "dut-name",
            Self::BootReference => "boot-reference",
            Self::BootSimilarity => "boot-similarity",
            Self::RelayNode => "relay-node",
            Self::RelayBoardName => "relay-board-name",
            Self::RelayBoardNode => "relay-board-node",
            Self::FlashPresetName => "flash-preset-name",
            Self::FlashPresetExe => "flash-preset-exe",
            Self::PduAddress => "pdu-address",
            Self::PduCredential => "pdu-credential",
            Self::McpUrl => "mcp-url",
            Self::McpCommand => "mcp-command",
            Self::McpArgs => "mcp-args",
            Self::McpCwd => "mcp-cwd",
            Self::McpEnv => "mcp-env",
            Self::SerialRuleRegex => "serial-rule-regex",
            Self::SerialRuleDescription => "serial-rule-description",
            Self::SerialAgentMarker => "serial-agent-marker",
            Self::SerialScrollback => "serial-scrollback",
            Self::CaptureIdle => "capture-idle",
            Self::AdbExe => "adb-exe",
            Self::HdcExe => "hdc-exe",
            Self::WorkDir => "work-dir",
            Self::DutStorageGib => "dut-storage-gib",
            Self::HeartbeatInterval => "hb-interval",
            Self::HeartbeatCommand => "hb-command",
            Self::HeartbeatExpectedResponse => "hb-expected-response",
            Self::AgentAccessPort => "aa-port",
            Self::AgentAccessExtraPort => "aa-extra-port",
            Self::AgentAccessTtl => "aa-ttl",
            Self::AgentAccessCredName => "aa-cred-name",
            Self::DomainName => "domain-name",
            Self::DomainDescription => "domain-description",
            Self::DomainMcpPort => "domain-mcp-port",
            Self::QuickDomainName => "dut-quick-domain-name",
            Self::DutMcpPort => "dut-mcp-port",
            Self::DutA2aPort => "dut-a2a-port",
            Self::DutA2aName => "dut-a2a-name",
            Self::ProxyUrl => "tool-proxy-url",
            Self::ToolDownloadUrl(tool) => tool,
            Self::Media(field) => field.key(),
            Self::Relay(RelayField::BuiltinDesc(_)) => "relay-builtin-desc",
            Self::Relay(RelayField::CustomName(_)) => "relay-custom-name",
            Self::Relay(RelayField::CustomDesc(_)) => "relay-custom-desc",
            Self::A2aName => "a2a-name",
            Self::A2aPort => "a2a-port",
            Self::CmdName => "cmd-name",
            Self::CmdValue => "cmd-value",
            Self::CmdIcon => "cmd-icon",
            Self::PeerName => "peer-name",
            Self::PeerUrl => "peer-url",
            Self::RenameName => "rename-name",
            Self::CreateName => "create-dut-name",
            Self::CreatePort => "create-dut-port",
            Self::CreateBaud => "create-dut-baud",
            Self::CreateAdbSerial => "create-dut-adb-serial",
            Self::CreateAgentProgram => "create-dut-agent-program",
            Self::HostName => "host-name",
            Self::HostAddress => "host-address",
            Self::HostPort => "host-port",
            Self::HostUser => "host-user",
            Self::HostKeyPath => "host-key-path",
            Self::HostJump => "host-jump",
            Self::HostPassword => "host-password",
            Self::HostPassphrase => "host-passphrase",
        }
    }

    /// Whether empty drafts represent deliberate clearing rather than missing drafts.
    #[must_use]
    pub const fn preserves_empty_draft(self) -> bool {
        matches!(
            self,
            Self::GoosePath
                | Self::ProxyUrl
                | Self::ToolDownloadUrl(_)
                | Self::CaptureIdle
                | Self::SerialAgentMarker
                | Self::SerialScrollback
                | Self::WorkDir
                | Self::DutStorageGib
                | Self::AgentAccessPort
                | Self::AgentAccessTtl
                | Self::DomainDescription
                | Self::DomainMcpPort
                | Self::QuickDomainName
                | Self::DutMcpPort
                | Self::DutA2aPort
                | Self::DutA2aName
        )
    }

    /// Unique element ID across indexed dynamic fields (capture devices and custom relay keys).
    #[must_use]
    pub fn element_id(self) -> SharedString {
        match self {
            Self::Media(field) => field.element_id(),
            Self::Relay(RelayField::BuiltinDesc(role)) => format!("relay-desc-{role}").into(),
            Self::Relay(RelayField::CustomName(idx)) => format!("relay-custom-name-{idx}").into(),
            Self::Relay(RelayField::CustomDesc(idx)) => format!("relay-custom-desc-{idx}").into(),
            _ => self.key().into(),
        }
    }
}

/// Identifies a dropdown or combobox list anchored to an input field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dd {
    Port,
    RelayBoardPort,
    Baud,
    AdbSerial,
    CaptureMode(MediaField),
}

impl Dd {
    /// Stable dropdown key matching legacy identifiers.
    #[must_use]
    pub fn key(self) -> Cow<'static, str> {
        match self {
            Self::Port => "dd-port".into(),
            Self::RelayBoardPort => "dd-relay-board-port".into(),
            Self::Baud => "dd-baud".into(),
            Self::AdbSerial => "dd-adb".into(),
            Self::CaptureMode(field) => field.control_key(),
        }
    }
}

/// Bound GPUI input entity tracking the last synchronized model value and ownership scope.
pub struct BoundEditor<S> {
    pub state: Entity<S>,
    pub model_value: String,
    pub placeholder: String,
    pub scope: Option<String>,
    _subscription: Subscription,
}

impl<S> std::fmt::Debug for BoundEditor<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundEditor")
            .field("model_value", &self.model_value)
            .field("placeholder", &self.placeholder)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Callback type for [`select_field`] choice changes.
pub type SelectChangeFn<T> = Arc<dyn Fn(&mut T, usize, &mut Window, &mut Context<T>) + 'static>;

/// Hooks passed by the enclosing view (`Workbench`) to bind scoped [`InputState`] and
/// [`TextareaState`] editors across render frames.
pub struct FormBinding<'a, T: 'static> {
    pub scope: Option<String>,
    pub get_value: &'a dyn Fn(&T, In) -> String,
    pub set_value: fn(&mut T, In, String),
    pub on_focus: fn(&mut T, In),
    pub on_enter: fn(&mut T, In, bool, &mut Window, &mut Context<T>),
    pub inputs_mut: fn(&mut T) -> &mut FormInputs,
    pub inputs_ref: fn(&T) -> &FormInputs,
    pub scope_for: fn(&T, In) -> Option<String>,
}

impl<T: 'static> std::fmt::Debug for FormBinding<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormBinding")
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Container holding cross-frame input states, drafts, dropdowns, and explicit-save buffers.
#[derive(Debug, Default)]
pub struct FormInputs {
    pub text_editors: HashMap<In, BoundEditor<InputState>>,
    pub textareas: HashMap<In, BoundEditor<TextareaState>>,
    pub drafts: HashMap<In, String>,
    pub open_dd: Option<String>,
    pub heartbeat_drafts: HashMap<String, HeartbeatConfig>,
    pub boot_similarity_drafts: HashMap<String, String>,
    pub boot_reference_edits: HashSet<String>,
    pub pending_boot_learn: Option<String>,
}

impl FormInputs {
    /// Reset transient editors, open dropdowns, and unsaved target drafts when switching servers.
    pub fn clear_for_target_switch(&mut self) {
        self.text_editors.clear();
        self.textareas.clear();
        self.drafts.clear();
        self.open_dd = None;
        self.heartbeat_drafts.clear();
        self.boot_similarity_drafts.clear();
        self.boot_reference_edits.clear();
        self.pending_boot_learn = None;
    }

    /// Drop cached editors for a specific field (e.g. switching highlighted serial rule index).
    pub fn reset_field(&mut self, id: In) {
        self.text_editors.remove(&id);
        self.textareas.remove(&id);
    }

    /// Drop cached editors matching a predicate (e.g. dynamic capture or custom relay rows).
    pub fn reset_fields_where(&mut self, mut predicate: impl FnMut(&In) -> bool) {
        self.text_editors.retain(|id, _| !predicate(id));
        self.textareas.retain(|id, _| !predicate(id));
    }

    /// Drop any open dropdown popover.
    pub fn close_dropdown(&mut self) {
        self.open_dd = None;
    }
}

/// Resolve draft-first input text while preserving intentionally empty drafts.
#[must_use]
pub fn draft_or_recorded(draft: Option<&str>, recorded: Option<&str>) -> String {
    draft.map_or_else(|| recorded.unwrap_or_default().to_owned(), str::to_owned)
}

/// Ensure or reuse a scoped single-line [`InputState`] bound to field `id`.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI form binding connects field metadata, state accessors, and window context"
)]
pub fn ensure_line_editor<T: 'static>(
    view: &mut T,
    binding: &FormBinding<'_, T>,
    id: In,
    value: &str,
    placeholder: &str,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Entity<InputState> {
    let scope = binding.scope.clone();
    let inputs = (binding.inputs_mut)(view);
    if let Some(editor) = inputs.text_editors.get_mut(&id)
        && editor.scope == scope
    {
        if editor.model_value != value || editor.placeholder != placeholder {
            editor.state.update(cx, |state, cx| {
                if editor.placeholder != placeholder {
                    state.set_placeholder(placeholder.to_owned(), window, cx);
                }
                if editor.model_value != value && state.value().as_ref() != value {
                    state.set_value(value.to_owned(), window, cx);
                }
            });
            value.clone_into(&mut editor.model_value);
            placeholder.clone_into(&mut editor.placeholder);
        }
        return editor.state.clone();
    }

    let state = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder.to_owned())
            .default_value(value.to_owned())
            .masked(masked)
    });

    let owner = scope.clone();
    let inputs_ref = binding.inputs_ref;
    let inputs_mut = binding.inputs_mut;
    let scope_for = binding.scope_for;
    let set_value = binding.set_value;
    let on_focus = binding.on_focus;
    let on_enter = binding.on_enter;
    // Extract current value directly via stored model callback inside Workbench wrappers;
    // here we track `model_value` as `new_value` unless normalized externally on next frame.
    let subscription = cx.subscribe_in(&state, window, move |this, state, event, window, cx| {
        if scope_for(this, id) != owner
            || inputs_ref(this)
                .text_editors
                .get(&id)
                .is_none_or(|editor| editor.state != *state)
        {
            return;
        }
        match event {
            InputEvent::Change => {
                let raw = state.read(cx).value().to_string();
                set_value(this, id, raw.clone());
                if let Some(editor) = inputs_mut(this).text_editors.get_mut(&id) {
                    editor.model_value = raw;
                }
            }
            InputEvent::Focus => {
                on_focus(this, id);
            }
            InputEvent::PressEnter { secondary, .. } => {
                on_enter(this, id, *secondary, window, cx);
            }
            InputEvent::Blur => return,
        }
        cx.notify();
    });

    (binding.inputs_mut)(view).text_editors.insert(
        id,
        BoundEditor {
            state: state.clone(),
            model_value: value.to_owned(),
            placeholder: placeholder.to_owned(),
            scope,
            _subscription: subscription,
        },
    );
    state
}

/// Build a single-line `gpui-kit` [`Input`] bound to field `id`.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI text field builder accepts id, value, placeholder, monospace flag, palette, and window context"
)]
pub fn text_field<T: 'static>(
    view: &mut T,
    binding: &FormBinding<'_, T>,
    id: In,
    value: &str,
    placeholder: &str,
    mono: bool,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Input {
    let state = ensure_line_editor(view, binding, id, value, placeholder, false, window, cx);
    let elem_id = id.element_id();
    let input = Input::new(&state)
        .id(elem_id.clone())
        .accessibility_id(elem_id)
        .w_full()
        .bg(p.bg)
        .text_size(px(13.));
    if mono {
        input.font_family(MONO_FONT)
    } else {
        input
    }
}

/// Build a password-masked `gpui-kit` [`Input`] with built-in reveal toggle.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI masked field builder matches text_field parameters"
)]
pub fn masked_field<T: 'static>(
    view: &mut T,
    binding: &FormBinding<'_, T>,
    id: In,
    value: &str,
    placeholder: &str,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Input {
    let state = ensure_line_editor(view, binding, id, value, placeholder, true, window, cx);
    Input::new(&state)
        .id(id.key())
        .accessibility_id(id.key())
        .w_full()
        .bg(p.bg)
        .text_size(px(13.))
        .mask_toggle()
}

/// Build a multi-line `gpui-kit` [`Textarea`] bound to field `id`.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI textarea builder accepts binding hooks, value, placeholder, palette, and context"
)]
pub fn multiline_field<T: 'static>(
    view: &mut T,
    binding: &FormBinding<'_, T>,
    id: In,
    value: &str,
    placeholder: &str,
    rows: usize,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Textarea {
    let scope = binding.scope.clone();
    let needs_create = (binding.inputs_ref)(view)
        .textareas
        .get(&id)
        .is_none_or(|editor| editor.scope != scope);

    if needs_create {
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(rows)
                .placeholder(placeholder.to_owned())
                .default_value(value.to_owned())
        });
        let owner = scope.clone();
        let inputs_ref = binding.inputs_ref;
        let inputs_mut = binding.inputs_mut;
        let scope_for = binding.scope_for;
        let set_value = binding.set_value;
        let subscription = cx.subscribe(&state, move |this, state, event, cx| {
            if scope_for(this, id) != owner
                || inputs_ref(this)
                    .textareas
                    .get(&id)
                    .is_none_or(|editor| editor.state != state)
            {
                return;
            }
            match event {
                InputEvent::Change => {
                    let raw = state.read(cx).value().to_string();
                    set_value(this, id, raw.clone());
                    if let Some(editor) = inputs_mut(this).textareas.get_mut(&id) {
                        editor.model_value = raw;
                    }
                }
                InputEvent::Focus => {
                    inputs_mut(this).open_dd = None;
                }
                _ => return,
            }
            cx.notify();
        });
        (binding.inputs_mut)(view).textareas.insert(
            id,
            BoundEditor {
                state,
                model_value: value.to_owned(),
                placeholder: placeholder.to_owned(),
                scope,
                _subscription: subscription,
            },
        );
    }

    let editor = (binding.inputs_mut)(view)
        .textareas
        .get_mut(&id)
        .expect("textarea editor initialized");
    if editor.model_value != value || editor.placeholder != placeholder {
        editor.state.update(cx, |state, cx| {
            if editor.placeholder != placeholder {
                state.set_placeholder(placeholder.to_owned(), window, cx);
            }
            if editor.model_value != value && state.value().as_ref() != value {
                state.set_value(value.to_owned(), window, cx);
            }
        });
        value.clone_into(&mut editor.model_value);
        placeholder.clone_into(&mut editor.placeholder);
    }
    Textarea::new(&editor.state)
        .accessibility_id(id.key())
        .w_full()
        .bg(p.bg)
        .font_family(MONO_FONT)
        .text_size(px(13.))
}

/// Editable combobox with an [`Input`], chevron toggle, and scope-guarded candidate list.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI combobox helper takes binding, dropdown key, candidate list, palette, and context"
)]
pub fn combobox<T: 'static>(
    view: &mut T,
    binding: &FormBinding<'_, T>,
    id: In,
    dd: Dd,
    value: &str,
    placeholder: &str,
    mono: bool,
    options: &[(String, String)],
    on_open_combo: fn(&mut T, Dd),
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Div {
    let dd_key = dd.key();
    let open = (binding.inputs_ref)(view).open_dd.as_deref() == Some(dd_key.as_ref());
    let expected_scope = (binding.scope_for)(view, id);
    let inputs_ref = binding.inputs_ref;
    let inputs_mut = binding.inputs_mut;
    let scope_for = binding.scope_for;
    let set_value = binding.set_value;
    let key = id.key();

    let input = text_field(view, binding, id, value, placeholder, mono, p, window, cx);
    let mut row = div()
        .flex()
        .items_center()
        .gap(px(4.))
        .child(div().flex_1().min_w_0().child(input));

    row = row.child(
        div()
            .id(SharedString::from(format!("{key}-toggle")))
            .flex_none()
            .size(px(34.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(4.))
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|s| s.bg(p.hover).text_color(p.text))
            .on_click(cx.listener(move |this, _ev, _win, cx| {
                let is_open = inputs_ref(this).open_dd.as_deref() == Some(dd.key().as_ref());
                if is_open {
                    inputs_mut(this).open_dd = None;
                } else {
                    on_open_combo(this, dd);
                }
                cx.notify();
            }))
            .child(icon("chevron").size(px(16.)).text_color(p.muted)),
    );

    let mut container = div().relative().w_full().child(row);
    if open {
        let mut list = div()
            .id(SharedString::from(format!("{key}-list")))
            .absolute()
            .top_full()
            .left_0()
            .mt(px(4.))
            .w_full()
            .max_h(px(250.))
            .overflow_y_scroll()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .rounded(px(8.))
            .shadow_md()
            .p(px(4.))
            .occlude();
        if options.is_empty() {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(8.))
                    .text_color(p.muted)
                    .child(crate::i18n::label("noCandidates")),
            );
        }
        for (value_label, detail) in options {
            let active = value_label == value;
            let chosen = value_label.clone();
            let guard_scope = expected_scope.clone();
            let (label, detail_text) = if value_label.is_empty() {
                (detail.as_str(), "")
            } else {
                (value_label.as_str(), detail.as_str())
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!(
                        "{key}-opt-{}",
                        value_label.replace(['\\', '/'], "-")
                    )))
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        // Guard async/deferred selection against target server or DUT switch.
                        if scope_for(this, id) != guard_scope {
                            return;
                        }
                        set_value(this, id, chosen.clone());
                        if let Some(editor) = inputs_mut(this).text_editors.get_mut(&id) {
                            editor.state.update(cx, |state, cx| {
                                if state.value().as_ref() != chosen {
                                    state.set_value(chosen.clone(), window, cx);
                                }
                            });
                            editor.model_value.clone_from(&chosen);
                        }
                        inputs_mut(this).open_dd = None;
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .gap(px(11.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .text_color(p.text)
                    .hover(|s| s.bg(p.hover))
                    .when(active, |el| el.bg(p.accent_weak))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_family(MONO_FONT)
                            .font_weight(gpui_kit::FontWeight(600.0))
                            .child(SharedString::from(label.to_owned())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.))
                            .font_family(MONO_FONT)
                            .text_color(p.faint)
                            .overflow_hidden()
                            .child(SharedString::from(detail_text.to_owned())),
                    )
                    .when(active, |el| {
                        el.child(icon("check").size(px(14.)).text_color(p.accent))
                    }),
            );
        }
        container = container.child(deferred(list).with_priority(1));
    }
    container
}

/// Fixed-choice dropdown selector matching `legacy` `select_field` visual style.
#[expect(
    clippy::too_many_arguments,
    reason = "GPUI select field builder accepts key, value, options, selected index, callback, palette, and context"
)]
pub fn select_field<T: 'static>(
    view: &T,
    inputs_ref: fn(&T) -> &FormInputs,
    inputs_mut: fn(&mut T) -> &mut FormInputs,
    key: impl Into<SharedString>,
    value: String,
    options: Vec<(String, usize)>,
    selected: Option<usize>,
    on_change: SelectChangeFn<T>,
    p: &'static Palette,
    cx: &mut Context<T>,
) -> Div {
    let key: SharedString = key.into();
    let open = inputs_ref(view).open_dd.as_deref() == Some(key.as_ref());
    let mut container = div().relative().min_w_0();
    let btn_key = key.clone();
    container = container.child(
        div()
            .id(SharedString::from(format!("{key}-btn")))
            .test_support()
            .on_click(cx.listener(move |this, _ev, _win, cx| {
                let cur = inputs_ref(this).open_dd.as_deref() == Some(btn_key.as_ref());
                inputs_mut(this).open_dd = (!cur).then(|| btn_key.to_string());
                cx.notify();
            }))
            .min_h(px(33.))
            .w_full()
            .px(px(11.))
            .py(px(6.))
            .rounded(px(8.))
            .bg(p.bg)
            .border_1()
            .border_color(p.border)
            .text_size(px(12.5))
            .text_color(p.text)
            .overflow_hidden()
            .cursor_pointer()
            .flex()
            .items_center()
            .child(SharedString::from(value))
            .child(
                div()
                    .ml_auto()
                    .pl(px(6.))
                    .child(icon("chevron").size(px(14.)).text_color(p.muted)),
            ),
    );
    if open {
        let mut list = div()
            .absolute()
            .top_full()
            .left_0()
            .mt(px(4.))
            .w_full()
            .max_h(px(240.))
            .id(SharedString::from(format!("{key}-list")))
            .overflow_y_scroll()
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .rounded(px(8.))
            .shadow_md()
            .p(px(4.))
            .occlude();
        let callbacks = std::iter::repeat_n(on_change, options.len());
        for ((label, index), on_change) in options.into_iter().zip(callbacks) {
            let active = selected == Some(index);
            list = list.child(
                div()
                    .id(SharedString::from(format!("{key}-opt-{index}")))
                    .test_support()
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        inputs_mut(this).open_dd = None;
                        on_change(this, index, window, cx);
                        cx.notify();
                    }))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_size(px(12.5))
                    .text_color(if active { p.accent } else { p.text })
                    .hover(|s| s.bg(p.hover))
                    .when(active, |el| el.bg(p.accent_weak))
                    .child(SharedString::from(label)),
            );
        }
        container = container.child(deferred(list).with_priority(1));
    }
    container
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_draft_wins_over_recorded_path_so_clearing_sticks() {
        assert_eq!(draft_or_recorded(Some(""), Some("/usr/bin/goose")), "");
        assert_eq!(
            draft_or_recorded(None, Some("/usr/bin/goose")),
            "/usr/bin/goose"
        );
    }

    #[test]
    fn input_keys_and_media_keys_stay_stable() {
        assert_eq!(In::Find.key(), "find");
        assert_eq!(In::DutMcpPort.key(), "dut-mcp-port");
        assert_eq!(Dd::Baud.key().as_ref(), "dd-baud");
        assert_eq!(
            Dd::CaptureMode(MediaField::Size(MediaSourceKey::Device(2)))
                .key()
                .as_ref(),
            "capture-size-2"
        );
        assert!(!MediaField::Ffmpeg.is_dut());
        assert!(MediaField::Video(MediaSourceKey::Hdmi).is_dut());
    }
}
