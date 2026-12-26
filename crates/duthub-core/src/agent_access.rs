//! Agent authentication, authorization, and listener scoping.
//!
//! Security model (`.specify/specs/004-security-sandbox/spec.md`):
//! - **Authentication**: Who can connect (Bearer token indexed by SHA-256
//!   fingerprint and compared in constant time via `subtle::ConstantTimeEq`).
//! - **Authorization**: Which scope (`EndpointScope::Domain` or
//!   `EndpointScope::Dut`) and actions (`DutAction`) the principal may perform.
//!   Domain membership and action caps are resolved dynamically from the live
//!   [`DomainTopology`] snapshot so moving a DUT updates permissions immediately.
//! - **HTTP fail-closed**: HTTP requests always return 401 when
//!   `agentAccess.enabled == false`. Stdio and in-process GUI use
//!   `Principal::LocalAdmin`.
//! - **Root domain unification**: The built-in `root` domain (`"root"`)
//!   covers all DUTs on the main HTTP port (`http_port`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::domain::{DomainTopology, ISOLATED_DOMAIN_ID, ROOT_DOMAIN_ID};

fn default_http_port() -> u16 {
    8797
}

fn default_lease_ttl() -> u32 {
    120
}

/// Default whole-file `resources/read` size limit (4 MiB).
pub const DEFAULT_MAX_BINARY_RESOURCE_BYTES: u64 = 4 * 1024 * 1024;

/// Server-side hard cap for `maxBinaryResourceBytes` (64 MiB).
pub const MAX_BINARY_RESOURCE_BYTES_CAP: u64 = 64 * 1024 * 1024;

fn default_max_binary_resource_bytes() -> u64 {
    DEFAULT_MAX_BINARY_RESOURCE_BYTES
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a path to a fn taking &T"
)]
fn is_default_max_binary_resource_bytes(value: &u64) -> bool {
    *value == DEFAULT_MAX_BINARY_RESOURCE_BYTES
}

fn default_true() -> bool {
    true
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a path to a fn taking &T"
)]
fn is_true(value: &bool) -> bool {
    *value
}

/// Strongly typed scope attached to every MCP listener and credential.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum EndpointScope {
    /// Dedicated endpoint scoped to one DUT (plus read-only access to its ancestor domains' shared images).
    Dut {
        #[serde(rename = "dutId")]
        dut_id: String,
    },
    /// Domain endpoint covering direct DUTs and all descendant subdomains (built-in `"root"` covers all DUTs).
    Domain {
        #[serde(rename = "domainId")]
        domain_id: String,
    },
}

impl EndpointScope {
    /// Construct a scope targeting the built-in `root` global domain.
    #[must_use]
    pub fn root_domain() -> Self {
        Self::Domain {
            domain_id: ROOT_DOMAIN_ID.to_owned(),
        }
    }

    /// Construct a scope targeting a specific domain ID.
    #[must_use]
    pub fn domain(domain_id: &str) -> Self {
        Self::Domain {
            domain_id: domain_id.to_owned(),
        }
    }

    /// Construct a scope targeting a single DUT ID.
    #[must_use]
    pub fn dut(dut_id: &str) -> Self {
        Self::Dut {
            dut_id: dut_id.to_owned(),
        }
    }

    /// Return the bound DUT ID when this scope is [`Self::Dut`].
    #[must_use]
    pub fn as_dut_id(&self) -> Option<&str> {
        match self {
            Self::Dut { dut_id } => Some(dut_id.as_str()),
            Self::Domain { .. } => None,
        }
    }

    /// Return the bound domain ID when this scope is [`Self::Domain`].
    #[must_use]
    pub fn as_domain_id(&self) -> Option<&str> {
        match self {
            Self::Domain { domain_id } => Some(domain_id.as_str()),
            Self::Dut { .. } => None,
        }
    }

    /// Whether this scope targets the built-in `root` global domain.
    #[must_use]
    pub fn is_root_domain(&self) -> bool {
        matches!(self, Self::Domain { domain_id } if domain_id == ROOT_DOMAIN_ID)
    }
}

/// The `agentAccess` section in `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAccessSettings {
    /// Master HTTP Bearer authentication switch (`false` fails closed with HTTP 401).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Master LAN bind switch (`true` binds `0.0.0.0` unless narrowed per domain/DUT; `false` binds `127.0.0.1`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub lan_access: bool,
    /// Additional accepted HTTP `Host` header entries (`host` or `host:port`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
    /// Main HTTP port serving the built-in `root` global domain.
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    /// Default control lease TTL in seconds.
    #[serde(default = "default_lease_ttl")]
    pub lease_ttl_secs: u32,
    /// Persistent scoped credentials (`cred-domain-root`, `cred-domain-*`, `cred-dut-*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<AgentCredential>,
    /// Dedicated listeners for custom domains and individual DUTs (`root` uses `http_port`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listeners: Vec<AgentListener>,
    /// Whole-file `resources/read` size limit in bytes (clamped to [`MAX_BINARY_RESOURCE_BYTES_CAP`]).
    #[serde(
        default = "default_max_binary_resource_bytes",
        skip_serializing_if = "is_default_max_binary_resource_bytes"
    )]
    pub max_binary_resource_bytes: u64,
    /// Allow negotiated file transfers over MCP HTTP (default: `true`).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub experimental_file_uploads: bool,
}

/// Persistent dedicated MCP HTTP listener bound to one DUT or one custom domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentListener {
    pub id: String,
    pub port: u16,
    pub scope: EndpointScope,
}

impl AgentAccessSettings {
    /// Look up the dedicated listener bound to `dut_id`.
    #[must_use]
    pub fn listener_for_dut(&self, dut_id: &str) -> Option<&AgentListener> {
        self.listeners
            .iter()
            .find(|listener| listener.scope.as_dut_id() == Some(dut_id))
    }

    /// Look up the dedicated listener bound to custom `domain_id`.
    #[must_use]
    pub fn listener_for_domain(&self, domain_id: &str) -> Option<&AgentListener> {
        self.listeners
            .iter()
            .find(|listener| listener.scope.as_domain_id() == Some(domain_id))
    }

    /// Look up the credential bound to `listener_id`.
    #[must_use]
    pub fn credential_for_listener(&self, listener_id: &str) -> Option<&AgentCredential> {
        self.agents
            .iter()
            .find(|cred| cred.listener_id.as_deref() == Some(listener_id))
    }

    /// Look up the credential for `domain_id` (handles both built-in `"root"` and custom domains).
    #[must_use]
    pub fn credential_for_domain(&self, domain_id: &str) -> Option<&AgentCredential> {
        if domain_id == ROOT_DOMAIN_ID {
            self.agents.iter().find(|cred| {
                cred.listener_id.is_none() && cred.scope.as_domain_id() == Some(ROOT_DOMAIN_ID)
            })
        } else {
            self.agents
                .iter()
                .find(|cred| cred.scope.as_domain_id() == Some(domain_id))
        }
    }

    /// Look up the credential for a dedicated single-DUT endpoint.
    #[must_use]
    pub fn credential_for_dut(&self, dut_id: &str) -> Option<&AgentCredential> {
        self.agents
            .iter()
            .find(|cred| cred.scope.as_dut_id() == Some(dut_id))
    }
}

impl Default for AgentAccessSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            lan_access: true,
            allowed_hosts: Vec::new(),
            http_port: default_http_port(),
            lease_ttl_secs: default_lease_ttl(),
            agents: Vec::new(),
            listeners: Vec::new(),
            max_binary_resource_bytes: default_max_binary_resource_bytes(),
            experimental_file_uploads: true,
        }
    }
}

/// Returns `true` when `settings` equals the default value and should be omitted on serialize.
#[must_use]
pub fn agent_access_is_default(settings: &AgentAccessSettings) -> bool {
    settings == &AgentAccessSettings::default()
}

fn deserialize_known_actions_opt<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<DutAction>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Vec<DutAction>>::deserialize(deserializer)?;
    Ok(opt.map(|actions| {
        actions
            .into_iter()
            .filter(|action| *action != DutAction::Unknown)
            .collect()
    }))
}

/// DUT control action classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DutAction {
    Read,
    SerialWrite,
    Adb,
    Relay,
    Power,
    Reset,
    Flash,
    Capture,
    Probe,
    Hid,
    /// Sink for forward-compatible unknown action names (never matches a grant).
    #[serde(other)]
    Unknown,
}

impl DutAction {
    /// Credential ID prefix for dedicated single-DUT endpoints.
    pub const DUT_ENDPOINT_CREDENTIAL_PREFIX: &str = "cred-dut-";
    /// Listener ID prefix for dedicated single-DUT endpoints.
    pub const DUT_LISTENER_PREFIX: &str = "listener-dut-";
    /// Credential ID prefix for domain endpoints.
    pub const DOMAIN_ENDPOINT_CREDENTIAL_PREFIX: &str = "cred-domain-";
    /// Credential ID for the built-in `root` global domain.
    pub const ROOT_DOMAIN_CREDENTIAL_ID: &str = "cred-domain-root";
    /// Listener ID prefix for custom domain endpoints.
    pub const DOMAIN_LISTENER_PREFIX: &str = "listener-domain-";

    /// Full action set rooted at the built-in `root` global domain (including `probe` and `hid`).
    pub const ALL_DOMAIN_ACTIONS: &'static [Self] = &[
        Self::Read,
        Self::Capture,
        Self::SerialWrite,
        Self::Reset,
        Self::Power,
        Self::Relay,
        Self::Adb,
        Self::Flash,
        Self::Probe,
        Self::Hid,
    ];

    /// Default action set granted by dedicated DUT endpoints and uncapped domains.
    pub const DEDICATED_ENDPOINT_ACTIONS: &'static [Self] = &[
        Self::Read,
        Self::Capture,
        Self::SerialWrite,
        Self::Reset,
        Self::Power,
        Self::Relay,
        Self::Adb,
        Self::Flash,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::SerialWrite => "serialWrite",
            Self::Adb => "adb",
            Self::Relay => "relay",
            Self::Power => "power",
            Self::Reset => "reset",
            Self::Flash => "flash",
            Self::Capture => "capture",
            Self::Probe => "probe",
            Self::Hid => "hid",
            Self::Unknown => "unknown",
        }
    }
}

/// Scoped Agent credential (token redacted in `Debug`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCredential {
    /// Stable identifier (`cred-domain-root`, `cred-domain-<id>`, `cred-dut-<id>`, or `cred-session-<uuid>`).
    pub id: String,
    /// `None` for the built-in `root` domain served on the main `http_port`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_id: Option<String>,
    /// Target scope (`Domain` or `Dut`).
    pub scope: EndpointScope,
    /// Display name (never used for authentication).
    pub agent_name: String,
    /// Bearer token (`dth-<43 chars>`). Stored in the OS keyring (`mcp/<id>`) by `save_settings_secured`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional action cap intersected with the scope's effective actions.
    /// Used by hosted Agent session listeners to enforce read-only access.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_known_actions_opt"
    )]
    pub action_filter: Option<Vec<DutAction>>,
}

impl AgentCredential {
    /// Return whether `action` passes this credential's optional `action_filter`.
    #[must_use]
    pub fn allows_filtered_action(&self, action: DutAction) -> bool {
        if action == DutAction::Unknown {
            return false;
        }
        match self.action_filter.as_deref() {
            Some(filter) => filter.contains(&action),
            None => true,
        }
    }

    /// Return whether `action` is permitted on a single-DUT credential scope.
    #[must_use]
    pub fn allows_dut_scope_action(&self, action: DutAction) -> bool {
        DutAction::DEDICATED_ENDPOINT_ACTIONS.contains(&action)
            && self.allows_filtered_action(action)
    }
}

impl std::fmt::Debug for AgentCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AgentCredential")
            .field("id", &self.id)
            .field("listener_id", &self.listener_id)
            .field("scope", &self.scope)
            .field("agent_name", &self.agent_name)
            .field_with("token", |fmt| fmt.write_str("[REDACTED]"))
            .field("enabled", &self.enabled)
            .field("action_filter", &self.action_filter)
            .finish_non_exhaustive()
    }
}

/// Ephemeral per-session runtime listener held in memory only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeListener {
    pub listener: AgentListener,
    pub credential: AgentCredential,
}

/// Server-verified caller identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// In-process GUI / stdio transport.
    LocalAdmin,
    Agent {
        agent_name: String,
        credential_id: String,
    },
}

impl Principal {
    /// Return `(agent_name, credential_id)` for audit logging (`None` for local admin).
    #[must_use]
    pub fn audit_identity(&self) -> Option<(&str, &str)> {
        match self {
            Self::LocalAdmin => None,
            Self::Agent {
                agent_name,
                credential_id,
            } => Some((agent_name.as_str(), credential_id.as_str())),
        }
    }
}

/// Authentication / authorization error category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthError {
    /// Missing, invalid, or disabled Bearer token (always HTTP 401).
    Unauthorized,
    /// Authenticated principal lacks permission for `(target, action)`.
    NotGranted { dut_id: String, action: String },
    /// Invalid runtime listener registration request.
    InvalidListener(String),
}

impl AuthError {
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Unauthorized => "Unauthorized: missing or invalid Bearer token".into(),
            Self::NotGranted { dut_id, action } => {
                format!("Forbidden: credential is not granted '{action}' on '{dut_id}'")
            }
            Self::InvalidListener(reason) => {
                format!("Runtime listener registration rejected: {reason}")
            }
        }
    }

    fn invalid_listener(reason: &str) -> Self {
        Self::InvalidListener(reason.to_owned())
    }
}

/// Compute lowercase hex SHA-256 fingerprint for indexing and auditing.
#[must_use]
pub fn token_fingerprint(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hasher.finalize();
    crate::util::hex_lower(&digest)
}

/// Generate a CSPRNG Bearer token (`dth-<43 base64url chars>`, 256-bit entropy).
///
/// # Panics
///
/// Panics if the OS cryptographic RNG (`getrandom`) fails.
#[must_use]
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS CSPRNG is available");
    format!("dth-{}", B64.encode(bytes))
}

struct AuthSnapshot {
    settings: AgentAccessSettings,
    by_fingerprint: HashMap<String, Option<Arc<AgentCredential>>>,
}

impl AuthSnapshot {
    fn build(settings: AgentAccessSettings) -> Self {
        let mut by_fingerprint = HashMap::new();
        for cred in &settings.agents {
            by_fingerprint
                .entry(token_fingerprint(&cred.token))
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| Some(Arc::new(cred.clone())));
        }
        Self {
            settings,
            by_fingerprint,
        }
    }
}

#[derive(Default)]
struct RuntimeOverlay {
    by_fingerprint: HashMap<String, Option<Arc<AgentCredential>>>,
    listeners: HashMap<String, Arc<RuntimeListener>>,
}

impl RuntimeOverlay {
    fn rebuild_fingerprints(&mut self) {
        self.by_fingerprint.clear();
        for listener in self.listeners.values() {
            self.by_fingerprint
                .entry(token_fingerprint(&listener.credential.token))
                .and_modify(|candidate| *candidate = None)
                .or_insert_with(|| Some(Arc::new(listener.credential.clone())));
        }
    }
}

/// Thread-safe runtime authorization engine shared across MCP, lease manager, and daemon services.
pub struct AgentAccessRuntime {
    snapshot: RwLock<Arc<AuthSnapshot>>,
    runtime: RwLock<RuntimeOverlay>,
    topology: RwLock<Arc<DomainTopology>>,
}

impl std::fmt::Debug for AgentAccessRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot = crate::util::read_unpoisoned(&self.snapshot);
        let runtime = crate::util::read_unpoisoned(&self.runtime);
        let topology = crate::util::read_unpoisoned(&self.topology);
        f.debug_struct("AgentAccessRuntime")
            .field("enabled", &snapshot.settings.enabled)
            .field("http_port", &snapshot.settings.http_port)
            .field("persistent_listeners", &snapshot.settings.listeners.len())
            .field("runtime_listeners", &runtime.listeners.len())
            .field("domains", &topology.all_domain_ids().len())
            .finish_non_exhaustive()
    }
}

impl AgentAccessRuntime {
    #[must_use]
    pub fn from_settings(settings: AgentAccessSettings) -> Arc<Self> {
        Self::from_settings_and_topology(settings, DomainTopology::default())
    }

    #[must_use]
    pub fn from_settings_and_topology(
        settings: AgentAccessSettings,
        topology: DomainTopology,
    ) -> Arc<Self> {
        Arc::new(Self {
            snapshot: RwLock::new(Arc::new(AuthSnapshot::build(settings))),
            runtime: RwLock::new(RuntimeOverlay::default()),
            topology: RwLock::new(Arc::new(topology)),
        })
    }

    /// Replace persistent settings snapshot without disturbing active runtime session listeners.
    pub fn update(&self, settings: AgentAccessSettings) {
        let mut guard = crate::util::write_unpoisoned(&self.snapshot);
        *guard = Arc::new(AuthSnapshot::build(settings));
    }

    /// Replace the live domain topology snapshot atomically.
    pub fn update_topology(&self, topology: DomainTopology) {
        let mut guard = crate::util::write_unpoisoned(&self.topology);
        *guard = Arc::new(topology);
    }

    /// Return the current immutable domain topology snapshot.
    #[must_use]
    pub fn topology(&self) -> Arc<DomainTopology> {
        crate::util::read_unpoisoned(&self.topology).clone()
    }

    /// Current persistent configuration snapshot (excludes runtime overlay).
    #[must_use]
    pub fn settings(&self) -> AgentAccessSettings {
        crate::util::read_unpoisoned(&self.snapshot)
            .settings
            .clone()
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        crate::util::read_unpoisoned(&self.snapshot)
            .settings
            .enabled
    }

    #[must_use]
    pub fn http_port(&self) -> u16 {
        crate::util::read_unpoisoned(&self.snapshot)
            .settings
            .http_port
    }

    #[must_use]
    pub fn lease_ttl_secs(&self) -> u32 {
        crate::util::read_unpoisoned(&self.snapshot)
            .settings
            .lease_ttl_secs
    }

    /// Register an ephemeral runtime listener in the in-memory overlay.
    pub fn set_runtime_listener(
        &self,
        listener: AgentListener,
        credential: AgentCredential,
    ) -> Result<(), AuthError> {
        if listener.id.trim().is_empty() {
            return Err(AuthError::invalid_listener("listener id must not be empty"));
        }
        if credential.id.trim().is_empty() || credential.token.trim().is_empty() {
            return Err(AuthError::invalid_listener(
                "credential id and token must not be empty",
            ));
        }
        if credential.listener_id.as_deref() != Some(listener.id.as_str()) {
            return Err(AuthError::invalid_listener(
                "credential listenerId must match listener id",
            ));
        }
        if credential.scope != listener.scope {
            return Err(AuthError::invalid_listener(
                "credential scope must match listener scope",
            ));
        }
        {
            let snapshot = crate::util::read_unpoisoned(&self.snapshot);
            if snapshot
                .settings
                .listeners
                .iter()
                .any(|known| known.id == listener.id)
            {
                return Err(AuthError::invalid_listener(
                    "listener id conflicts with a persistent listener",
                ));
            }
            if snapshot
                .settings
                .agents
                .iter()
                .any(|known| known.id == credential.id)
            {
                return Err(AuthError::invalid_listener(
                    "credential id conflicts with a persistent credential",
                ));
            }
        }
        let mut runtime = crate::util::write_unpoisoned(&self.runtime);
        if runtime.listeners.contains_key(&listener.id) {
            return Err(AuthError::invalid_listener(
                "listener id already registered",
            ));
        }
        runtime.listeners.insert(
            listener.id.clone(),
            Arc::new(RuntimeListener {
                listener,
                credential,
            }),
        );
        runtime.rebuild_fingerprints();
        Ok(())
    }

    /// Register a read-only domain-scoped ephemeral listener for a hosted Agent session.
    pub fn set_session_listener(
        &self,
        mut listener: AgentListener,
        mut credential: AgentCredential,
    ) -> Result<(), AuthError> {
        let Some(domain_id) = listener
            .scope
            .as_domain_id()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Err(AuthError::invalid_listener(
                "hosted Agent session listener must target a domain scope",
            ));
        };
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err(AuthError::invalid_listener(
                "built-in isolated domain does not support hosted Agent sessions",
            ));
        }
        let read_only = credential.action_filter.as_deref() == Some(&[DutAction::Read]);
        if !read_only {
            return Err(AuthError::invalid_listener(
                "hosted Agent session credential must set actionFilter to [read] only",
            ));
        }
        let normalized_scope = EndpointScope::domain(&domain_id);
        listener.scope = normalized_scope.clone();
        credential.scope = normalized_scope;
        self.set_runtime_listener(listener, credential)
    }

    /// Remove a runtime session listener (idempotent).
    pub fn remove_runtime_listener(&self, listener_id: &str) -> Result<(), AuthError> {
        let mut runtime = crate::util::write_unpoisoned(&self.runtime);
        runtime.listeners.remove(listener_id);
        runtime.rebuild_fingerprints();
        Ok(())
    }

    /// Whether `listener_id` belongs to the runtime session overlay (never persistent listeners).
    #[must_use]
    pub fn is_runtime_listener(&self, listener_id: &str) -> bool {
        if listener_id.is_empty() {
            return false;
        }
        let registered = crate::util::read_unpoisoned(&self.runtime)
            .listeners
            .contains_key(listener_id);
        registered
            && !crate::util::read_unpoisoned(&self.snapshot)
                .settings
                .listeners
                .iter()
                .any(|listener| listener.id == listener_id)
    }

    /// Authenticate a Bearer token strictly against the runtime session overlay.
    pub fn authenticate_internal(
        &self,
        listener_id: &str,
        bearer: &str,
    ) -> Result<Principal, AuthError> {
        let listener_id = listener_id.trim();
        let bearer = bearer.trim();
        if listener_id.is_empty() || bearer.is_empty() {
            return Err(AuthError::Unauthorized);
        }
        let runtime = crate::util::read_unpoisoned(&self.runtime);
        let Some(listener) = runtime.listeners.get(listener_id) else {
            return Err(AuthError::Unauthorized);
        };
        let credential = runtime
            .by_fingerprint
            .get(&token_fingerprint(bearer))
            .and_then(Option::as_ref)
            .filter(|credential| credential.enabled)
            .filter(|credential| credential.id == listener.credential.id)
            .filter(|credential| credential.listener_id.as_deref() == Some(listener_id))
            .filter(|credential| bool::from(bearer.as_bytes().ct_eq(credential.token.as_bytes())))
            .ok_or(AuthError::Unauthorized)?;
        Ok(Principal::Agent {
            agent_name: credential.agent_name.clone(),
            credential_id: credential.id.clone(),
        })
    }

    /// Look up the effective [`EndpointScope`] of an enabled credential (persistent or runtime).
    /// Fails closed if any matching entry across persistent and runtime tables is disabled.
    #[must_use]
    pub fn credential_scope(&self, credential_id: &str) -> Option<EndpointScope> {
        self.find_enabled_credential(credential_id)
            .map(|cred| cred.scope)
    }

    /// Whether any enabled credential with this ID exists in persistent or runtime tables.
    #[must_use]
    pub fn credential_enabled(&self, id: &str) -> bool {
        self.credential_scope(id).is_some()
    }

    /// Whether a lease holder credential is still enabled.
    #[must_use]
    pub fn lease_credential_enabled(&self, id: &str) -> bool {
        if id == "local-admin" {
            let snapshot = crate::util::read_unpoisoned(&self.snapshot);
            let settings = &snapshot.settings;
            return !settings.enabled && settings.listeners.is_empty();
        }
        self.credential_enabled(id)
    }

    /// Whether `credential_id` currently covers `dut_id` under the live topology.
    #[must_use]
    pub fn credential_can_access_dut(&self, credential_id: &str, dut_id: &str) -> bool {
        let Some(scope) = self.credential_scope(credential_id) else {
            return false;
        };
        let topology = self.topology();
        match scope {
            EndpointScope::Dut { dut_id: bound } => bound == dut_id,
            EndpointScope::Domain { domain_id } => {
                domain_id != ISOLATED_DOMAIN_ID
                    && !topology.is_dut_isolated(dut_id)
                    && (domain_id == ROOT_DOMAIN_ID
                        || topology.domain_contains_dut(&domain_id, dut_id))
            }
        }
    }

    /// Resolve effective allowed actions for `credential_id` on `dut_id`.
    #[must_use]
    pub fn effective_actions_for_dut(&self, credential_id: &str, dut_id: &str) -> Vec<DutAction> {
        let topology = self.topology();
        let cred = self.find_enabled_credential(credential_id);
        let Some(cred) = cred else {
            return Vec::new();
        };
        match &cred.scope {
            EndpointScope::Dut { dut_id: bound } if bound == dut_id => {
                DutAction::DEDICATED_ENDPOINT_ACTIONS
                    .iter()
                    .copied()
                    .filter(|action| cred.allows_filtered_action(*action))
                    .collect()
            }
            EndpointScope::Domain { domain_id }
                if domain_id != ISOLATED_DOMAIN_ID
                    && !topology.is_dut_isolated(dut_id)
                    && (domain_id == ROOT_DOMAIN_ID
                        || topology.domain_contains_dut(domain_id, dut_id)) =>
            {
                topology
                    .effective_actions(domain_id)
                    .iter()
                    .copied()
                    .filter(|action| cred.allows_filtered_action(*action))
                    .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Check whether `principal` carries read access on at least one DUT or domain.
    #[must_use]
    pub fn has_any_read(&self, principal: &Principal) -> bool {
        let Principal::Agent { credential_id, .. } = principal else {
            return true;
        };
        let Some(cred) = self.find_enabled_credential(credential_id) else {
            return false;
        };
        match &cred.scope {
            EndpointScope::Dut { .. } => cred.allows_dut_scope_action(DutAction::Read),
            EndpointScope::Domain { domain_id } => {
                let topology = self.topology();
                topology
                    .effective_actions(domain_id)
                    .contains(&DutAction::Read)
                    && cred.allows_filtered_action(DutAction::Read)
            }
        }
    }

    fn find_enabled_credential(&self, credential_id: &str) -> Option<AgentCredential> {
        let id = credential_id.trim();
        if id.is_empty() {
            return None;
        }
        let mut found: Option<AgentCredential> = None;
        {
            let snapshot = crate::util::read_unpoisoned(&self.snapshot);
            for cred in snapshot.settings.agents.iter().filter(|c| c.id == id) {
                if !cred.enabled {
                    return None;
                }
                if found.is_none() {
                    found = Some(cred.clone());
                }
            }
        }
        let runtime = crate::util::read_unpoisoned(&self.runtime);
        for cred in runtime
            .listeners
            .values()
            .map(|l| &l.credential)
            .filter(|c| c.id == id)
        {
            if !cred.enabled {
                return None;
            }
            if found.is_none() {
                found = Some(cred.clone());
            }
        }
        found
    }

    /// Authenticate against the main listener (`root` domain) allowing `LocalAdmin` when auth is off.
    pub fn authenticate(&self, bearer: Option<&str>) -> Result<Principal, AuthError> {
        self.authenticate_on(None, bearer)
    }

    pub fn authenticate_on(
        &self,
        listener_id: Option<&str>,
        bearer: Option<&str>,
    ) -> Result<Principal, AuthError> {
        self.authenticate_with_policy(listener_id, bearer, false)
    }

    /// Authenticate an HTTP request; always fails closed when `agentAccess.enabled == false`.
    pub fn authenticate_http(
        &self,
        listener_id: Option<&str>,
        bearer: Option<&str>,
    ) -> Result<Principal, AuthError> {
        self.authenticate_with_policy(listener_id, bearer, true)
    }

    fn authenticate_with_policy(
        &self,
        listener_id: Option<&str>,
        bearer: Option<&str>,
        require_enabled: bool,
    ) -> Result<Principal, AuthError> {
        let snapshot = crate::util::read_unpoisoned(&self.snapshot).clone();
        if require_enabled && !snapshot.settings.enabled {
            return Err(AuthError::Unauthorized);
        }
        if let Some(id) = listener_id {
            if !snapshot
                .settings
                .listeners
                .iter()
                .any(|listener| listener.id == id)
            {
                return Err(AuthError::Unauthorized);
            }
        } else if !snapshot.settings.enabled {
            return Ok(Principal::LocalAdmin);
        }
        let Some(token) = bearer.map(str::trim).filter(|t| !t.is_empty()) else {
            return Err(AuthError::Unauthorized);
        };
        let cred = snapshot
            .by_fingerprint
            .get(&token_fingerprint(token))
            .and_then(Option::as_ref)
            .filter(|cred| bool::from(token.as_bytes().ct_eq(cred.token.as_bytes())))
            .filter(|cred| cred.enabled && cred.listener_id.as_deref() == listener_id)
            .ok_or(AuthError::Unauthorized)?;
        Ok(Principal::Agent {
            agent_name: cred.agent_name.clone(),
            credential_id: cred.id.clone(),
        })
    }

    /// Authorize `principal` to perform `action` on `dut_id` using the live domain topology.
    pub fn authorize(
        &self,
        principal: &Principal,
        dut_id: &str,
        action: DutAction,
    ) -> Result<(), AuthError> {
        let Principal::Agent { credential_id, .. } = principal else {
            return Ok(());
        };
        let Some(cred) = self.find_enabled_credential(credential_id) else {
            return Err(AuthError::NotGranted {
                dut_id: dut_id.to_owned(),
                action: action.as_str().to_owned(),
            });
        };
        let allowed = match &cred.scope {
            EndpointScope::Dut { dut_id: bound } => {
                bound == dut_id && cred.allows_dut_scope_action(action)
            }
            EndpointScope::Domain { domain_id } => {
                let topology = self.topology();
                domain_id != ISOLATED_DOMAIN_ID
                    && !topology.is_dut_isolated(dut_id)
                    && (domain_id == ROOT_DOMAIN_ID
                        || topology.domain_contains_dut(domain_id, dut_id))
                    && topology.effective_actions(domain_id).contains(&action)
                    && cred.allows_filtered_action(action)
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(AuthError::NotGranted {
                dut_id: dut_id.to_owned(),
                action: action.as_str().to_owned(),
            })
        }
    }

    /// Authorize `principal` to access a domain's shared image directory.
    ///
    /// - `DutAction::Read`: allowed for the credential's domain, its ancestors
    ///   (inherited images), and its descendants; single-DUT credentials may read
    ///   their own ancestor domains.
    /// - Mutating actions (e.g. `DutAction::Flash`): allowed ONLY for the
    ///   credential's own domain or a descendant domain (child domains can never
    ///   modify ancestor shared images; single-DUT tokens cannot mutate domain images).
    pub fn authorize_domain(
        &self,
        principal: &Principal,
        domain_id: &str,
        action: DutAction,
    ) -> Result<(), AuthError> {
        if domain_id == ISOLATED_DOMAIN_ID {
            return Err(AuthError::NotGranted {
                dut_id: format!("domain:{domain_id}"),
                action: action.as_str().to_owned(),
            });
        }
        let Principal::Agent { credential_id, .. } = principal else {
            return Ok(());
        };
        let deny = || AuthError::NotGranted {
            dut_id: format!("domain:{domain_id}"),
            action: action.as_str().to_owned(),
        };
        let Some(cred) = self.find_enabled_credential(credential_id) else {
            return Err(deny());
        };
        let topology = self.topology();
        if !topology.domain_exists(domain_id) {
            return Err(deny());
        }
        let allowed = match (&cred.scope, action) {
            (
                EndpointScope::Domain {
                    domain_id: cred_dom,
                },
                DutAction::Read,
            ) => {
                (topology.is_ancestor_or_self(cred_dom, domain_id)
                    || topology.is_ancestor_or_self(domain_id, cred_dom))
                    && topology
                        .effective_actions(cred_dom)
                        .contains(&DutAction::Read)
                    && cred.allows_filtered_action(DutAction::Read)
            }
            (EndpointScope::Dut { dut_id }, DutAction::Read) => {
                topology
                    .ancestors_of_dut(dut_id)
                    .iter()
                    .any(|a| a == domain_id)
                    && cred.allows_dut_scope_action(DutAction::Read)
            }
            (
                EndpointScope::Domain {
                    domain_id: cred_dom,
                },
                act,
            ) => {
                topology.is_ancestor_or_self(cred_dom, domain_id)
                    && topology.effective_actions(cred_dom).contains(&act)
                    && cred.allows_filtered_action(act)
            }
            (EndpointScope::Dut { .. }, _) => false,
        };
        if allowed { Ok(()) } else { Err(deny()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DutDomain;
    use crate::model::{
        AdbConfig, DutConfig, DutsFile, FlashConfig, McpConfig, RelayConfig, SerialConfig,
    };

    fn sample_dut(id: &str, domain_id: Option<&str>) -> DutConfig {
        DutConfig {
            id: id.into(),
            name: id.into(),
            domain_id: domain_id.map(str::to_owned),
            serial: SerialConfig::default(),
            adb: AdbConfig::default(),
            relay: RelayConfig::Disabled,
            mcp: McpConfig::default_http(),
            a2a: crate::model::DutA2aConfig::default(),
            flash: FlashConfig::default(),
            media: crate::model::DutMediaConfig::default(),
            heartbeat: crate::heartbeat::HeartbeatConfig::default(),
            openocd: crate::model::OpenOcdConfig::default(),
            hid: crate::model::HidConfig::default(),
        }
    }

    fn sample_duts() -> DutsFile {
        DutsFile {
            version: 1,
            hosts: Vec::new(),
            relay_boards: Vec::new(),
            alerts_by_dut: std::collections::BTreeMap::new(),
            disabled_mcp_duts: std::collections::BTreeSet::new(),
            mcp_loopback_only_duts: std::collections::BTreeSet::new(),
            domains: vec![
                DutDomain {
                    id: "dom-lab".into(),
                    name: "LabA".into(),
                    parent_id: None,
                    description: String::new(),
                    allowed_actions: None,
                },
                DutDomain {
                    id: "dom-rk".into(),
                    name: "RK3576".into(),
                    parent_id: Some("dom-lab".into()),
                    description: String::new(),
                    allowed_actions: Some(vec![DutAction::Read, DutAction::SerialWrite]),
                },
            ],
            disabled_mcp_domains: std::collections::BTreeSet::new(),
            mcp_loopback_only_domains: std::collections::BTreeSet::new(),
            duts: vec![
                sample_dut("dut-root", None),
                sample_dut("dut-lab", Some("dom-lab")),
                sample_dut("dut-rk", Some("dom-rk")),
            ],
        }
    }

    #[test]
    fn root_and_nested_domain_authorization_follow_topology() {
        let root_tok = generate_token();
        let lab_tok = generate_token();
        let rk_tok = generate_token();
        let dut_tok = generate_token();

        let settings = AgentAccessSettings {
            enabled: true,
            listeners: vec![
                AgentListener {
                    id: "listener-domain-dom-lab".into(),
                    port: 8801,
                    scope: EndpointScope::domain("dom-lab"),
                },
                AgentListener {
                    id: "listener-domain-dom-rk".into(),
                    port: 8802,
                    scope: EndpointScope::domain("dom-rk"),
                },
                AgentListener {
                    id: "listener-dut-dut-rk".into(),
                    port: 8803,
                    scope: EndpointScope::dut("dut-rk"),
                },
            ],
            agents: vec![
                AgentCredential {
                    id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                    listener_id: None,
                    scope: EndpointScope::root_domain(),
                    agent_name: "Root".into(),
                    token: root_tok.clone(),
                    enabled: true,
                    action_filter: None,
                },
                AgentCredential {
                    id: "cred-domain-dom-lab".into(),
                    listener_id: Some("listener-domain-dom-lab".into()),
                    scope: EndpointScope::domain("dom-lab"),
                    agent_name: "LabA".into(),
                    token: lab_tok.clone(),
                    enabled: true,
                    action_filter: None,
                },
                AgentCredential {
                    id: "cred-domain-dom-rk".into(),
                    listener_id: Some("listener-domain-dom-rk".into()),
                    scope: EndpointScope::domain("dom-rk"),
                    agent_name: "RK3576".into(),
                    token: rk_tok.clone(),
                    enabled: true,
                    action_filter: None,
                },
                AgentCredential {
                    id: "cred-dut-dut-rk".into(),
                    listener_id: Some("listener-dut-dut-rk".into()),
                    scope: EndpointScope::dut("dut-rk"),
                    agent_name: "DUT RK".into(),
                    token: dut_tok.clone(),
                    enabled: true,
                    action_filter: None,
                },
            ],
            ..Default::default()
        };

        let rt = AgentAccessRuntime::from_settings_and_topology(
            settings,
            DomainTopology::from_duts(&sample_duts()),
        );

        let root_p = rt.authenticate_http(None, Some(&root_tok)).unwrap();
        let lab_p = rt
            .authenticate_http(Some("listener-domain-dom-lab"), Some(&lab_tok))
            .unwrap();
        let rk_p = rt
            .authenticate_http(Some("listener-domain-dom-rk"), Some(&rk_tok))
            .unwrap();
        let dut_p = rt
            .authenticate_http(Some("listener-dut-dut-rk"), Some(&dut_tok))
            .unwrap();

        // Root accesses every DUT and every domain.
        rt.authorize(&root_p, "dut-root", DutAction::Flash).unwrap();
        rt.authorize(&root_p, "dut-rk", DutAction::Flash).unwrap();
        rt.authorize_domain(&root_p, "dom-rk", DutAction::Flash)
            .unwrap();

        // Lab accesses direct + descendant DUTs, not root DUT; can write self/child images, not root.
        assert!(rt.authorize(&lab_p, "dut-root", DutAction::Read).is_err());
        rt.authorize(&lab_p, "dut-lab", DutAction::Flash).unwrap();
        rt.authorize(&lab_p, "dut-rk", DutAction::Flash).unwrap();
        rt.authorize_domain(&lab_p, "root", DutAction::Read)
            .unwrap();
        assert!(
            rt.authorize_domain(&lab_p, "root", DutAction::Flash)
                .is_err()
        );
        rt.authorize_domain(&lab_p, "dom-rk", DutAction::Flash)
            .unwrap();

        // RK is capped to [read, serialWrite] and sees only dut-rk.
        assert!(rt.authorize(&rk_p, "dut-lab", DutAction::Read).is_err());
        rt.authorize(&rk_p, "dut-rk", DutAction::SerialWrite)
            .unwrap();
        assert!(rt.authorize(&rk_p, "dut-rk", DutAction::Flash).is_err());
        rt.authorize_domain(&rk_p, "dom-lab", DutAction::Read)
            .unwrap();
        rt.authorize_domain(&rk_p, "root", DutAction::Read).unwrap();

        // Single-DUT token reads ancestor domain images but cannot mutate them.
        rt.authorize(&dut_p, "dut-rk", DutAction::Flash).unwrap();
        assert!(rt.authorize(&dut_p, "dut-lab", DutAction::Read).is_err());
        rt.authorize_domain(&dut_p, "dom-rk", DutAction::Read)
            .unwrap();
        rt.authorize_domain(&dut_p, "dom-lab", DutAction::Read)
            .unwrap();
        rt.authorize_domain(&dut_p, "root", DutAction::Read)
            .unwrap();
        assert!(
            rt.authorize_domain(&dut_p, "dom-rk", DutAction::Flash)
                .is_err()
        );
    }

    #[test]
    fn auth_disabled_fails_closed_for_http_and_local_admin_for_internal() {
        let token = generate_token();
        let rt = AgentAccessRuntime::from_settings(AgentAccessSettings {
            enabled: false,
            agents: vec![AgentCredential {
                id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                listener_id: None,
                scope: EndpointScope::root_domain(),
                agent_name: "Root".into(),
                token: token.clone(),
                enabled: true,
                action_filter: None,
            }],
            ..Default::default()
        });
        assert_eq!(rt.authenticate(None).unwrap(), Principal::LocalAdmin);
        assert_eq!(
            rt.authenticate_http(None, Some(&token)),
            Err(AuthError::Unauthorized)
        );
    }

    #[test]
    fn generated_token_shape_and_fingerprint_stability() {
        let t1 = generate_token();
        let t2 = generate_token();
        assert!(t1.starts_with("dth-"));
        assert_eq!(t1.len(), 4 + 43);
        assert_ne!(t1, t2);
        assert_eq!(token_fingerprint(&t1), token_fingerprint(&t1));
        assert_ne!(token_fingerprint(&t1), token_fingerprint(&t2));
    }

    #[test]
    fn session_listener_enforces_domain_read_only_scope() {
        let rt = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings::default(),
            DomainTopology::from_duts(&sample_duts()),
        );
        let token = generate_token();
        let bad_cred = AgentCredential {
            id: "cred-session-1".into(),
            listener_id: Some("session-1".into()),
            scope: EndpointScope::domain("dom-lab"),
            agent_name: "agent".into(),
            token: token.clone(),
            enabled: true,
            action_filter: Some(vec![DutAction::Read, DutAction::SerialWrite]),
        };
        let listener = AgentListener {
            id: "session-1".into(),
            port: 0,
            scope: EndpointScope::domain("dom-lab"),
        };
        assert!(rt.set_session_listener(listener.clone(), bad_cred).is_err());

        let good_cred = AgentCredential {
            id: "cred-session-1".into(),
            listener_id: Some("session-1".into()),
            scope: EndpointScope::domain("dom-lab"),
            agent_name: "agent".into(),
            token: token.clone(),
            enabled: true,
            action_filter: Some(vec![DutAction::Read]),
        };
        rt.set_session_listener(listener, good_cred).unwrap();
        let p = rt.authenticate_internal("session-1", &token).unwrap();
        rt.authorize(&p, "dut-lab", DutAction::Read).unwrap();
        rt.authorize(&p, "dut-rk", DutAction::Read).unwrap();
        assert!(rt.authorize(&p, "dut-lab", DutAction::SerialWrite).is_err());
        assert!(rt.authorize(&p, "dut-root", DutAction::Read).is_err());
    }

    #[test]
    fn authenticate_enabled_rejects_wrong_whitespace_and_disabled_credentials() {
        let token = generate_token();
        let rt = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings {
                enabled: true,
                agents: vec![AgentCredential {
                    id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                    listener_id: None,
                    scope: EndpointScope::root_domain(),
                    agent_name: "Root".into(),
                    token: token.clone(),
                    enabled: true,
                    action_filter: None,
                }],
                ..Default::default()
            },
            DomainTopology::from_duts(&sample_duts()),
        );
        assert_eq!(rt.authenticate(None), Err(AuthError::Unauthorized));
        assert_eq!(rt.authenticate(Some("   ")), Err(AuthError::Unauthorized));
        assert_eq!(rt.authenticate(Some("wrong")), Err(AuthError::Unauthorized));
        assert!(rt.authenticate(Some(&token)).is_ok());

        let disabled = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings {
                enabled: true,
                agents: vec![AgentCredential {
                    id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
                    listener_id: None,
                    scope: EndpointScope::root_domain(),
                    agent_name: "Root".into(),
                    token: token.clone(),
                    enabled: false,
                    action_filter: None,
                }],
                ..Default::default()
            },
            DomainTopology::from_duts(&sample_duts()),
        );
        assert_eq!(
            disabled.authenticate(Some(&token)),
            Err(AuthError::Unauthorized)
        );
        assert!(!disabled.credential_enabled(DutAction::ROOT_DOMAIN_CREDENTIAL_ID));
    }

    #[test]
    fn duplicate_credential_id_disabled_fails_closed() {
        let tok1 = generate_token();
        let tok2 = generate_token();
        let rt = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings {
                enabled: true,
                agents: vec![
                    AgentCredential {
                        id: "dup-cred".into(),
                        listener_id: None,
                        scope: EndpointScope::root_domain(),
                        agent_name: "A".into(),
                        token: tok1,
                        enabled: true,
                        action_filter: None,
                    },
                    AgentCredential {
                        id: "dup-cred".into(),
                        listener_id: None,
                        scope: EndpointScope::root_domain(),
                        agent_name: "B".into(),
                        token: tok2,
                        enabled: false,
                        action_filter: None,
                    },
                ],
                ..Default::default()
            },
            DomainTopology::from_duts(&sample_duts()),
        );
        assert!(rt.credential_scope("dup-cred").is_none());
        assert!(!rt.credential_enabled("dup-cred"));
    }

    #[test]
    fn agent_access_settings_roundtrip_and_default_omission() {
        let defaults = AgentAccessSettings::default();
        let val = serde_json::to_value(&defaults).unwrap();
        assert!(val.get("lanAccess").is_none());
        assert!(val.get("allowedHosts").is_none());
        assert!(val.get("maxBinaryResourceBytes").is_none());
        let custom = AgentAccessSettings {
            lan_access: false,
            allowed_hosts: vec!["lab.local".into()],
            max_binary_resource_bytes: 1024,
            ..Default::default()
        };
        let raw = serde_json::to_string(&custom).unwrap();
        assert!(raw.contains("\"lanAccess\":false"));
        assert!(raw.contains("\"allowedHosts\":[\"lab.local\"]"));
        assert!(raw.contains("\"maxBinaryResourceBytes\":1024"));
        let decoded: AgentAccessSettings = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, custom);
    }

    #[test]
    fn set_runtime_listener_rejects_persistent_credential_id_collision() {
        let token = generate_token();
        let rt = AgentAccessRuntime::from_settings_and_topology(
            AgentAccessSettings {
                enabled: true,
                agents: vec![AgentCredential {
                    id: "cred-existing".into(),
                    listener_id: None,
                    scope: EndpointScope::root_domain(),
                    agent_name: "Existing".into(),
                    token: token.clone(),
                    enabled: true,
                    action_filter: None,
                }],
                ..Default::default()
            },
            DomainTopology::from_duts(&sample_duts()),
        );
        let res = rt.set_runtime_listener(
            AgentListener {
                id: "session-collide".into(),
                port: 0,
                scope: EndpointScope::domain("dom-lab"),
            },
            AgentCredential {
                id: "cred-existing".into(),
                listener_id: Some("session-collide".into()),
                scope: EndpointScope::domain("dom-lab"),
                agent_name: "Clash".into(),
                token,
                enabled: true,
                action_filter: Some(vec![DutAction::Read]),
            },
        );
        assert!(res.is_err());
    }
}
