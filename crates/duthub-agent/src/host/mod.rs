//! Goose ACP Host + Universal ACP/CLI Agent Registry.
//!
//! Layers:
//! - [`bundle`]: Goose release details and version detection. Goose is installed via Tool
//!   Downloads (`duthub-tooldown`) rather than embedded in the binary.
//! - [`registry`]: `agents.json` resolution (external paths/hashes/version gates) and
//!   [`registry::goose_install_state`].
//! - [`acp`]: line-delimited JSON-RPC ACP client; stdout follows the protocol only.
//! - [`model_env`]: model provider -> goose environment and managed config.
//! - [`sandbox`]: per-DUT sandbox / `GOOSE_PATH_ROOT` / transcript layout and unified MXC policy.
//! - [`listener`]: per-session loopback MCP listener with read-only token.
//! - [`session`]: session state and bounded in-memory/file transcript limits.
//! - [`transcript`]: bounded asynchronous transcript writer thread (keeps disk I/O off the ACP loop).
//! - [`manager`]: per-DUT `HostManager` coordinating ACP and CLI agent lifecycles.
//! - [`cli`]: CLI agent profiles (starting with Claude Code: argv/NDJSON parsing/resume).

pub mod acp;
pub mod bundle;
pub mod cli;
pub mod listener;
pub mod manager;
pub mod model_env;
pub mod registry;
pub mod sandbox;
pub mod session;
pub mod transcript;

pub use acp::{AcpClient, AcpEvent, InitializeInfo, McpServerRef, SessionInfo};
pub use bundle::{BundleError, GOOSE_VERSION};
pub use cli::{
    CLAUDE_CODE_PROFILE, CliEvent, CliPlan, claude_code_plan, claude_code_plan_with_resume,
    ensure_cli_launchable, parse_claude_event,
};
pub use listener::{ListenerError, SessionListener};
pub use manager::{BindingSource, HostError, HostEvents, HostManager, StopJoin};
pub use model_env::GooseBinding;
pub use registry::{
    AgentLaunchSpec, GOOSE_AGENT_ID, GOOSE_TOOL_ID, GooseInstallState, MIN_GOOSE_VERSION,
    ProgramProbe, RegistryError, downloaded_goose, ensure_goose_version, ensure_launchable,
    goose_install_state, goose_install_state_from, goose_install_state_in, is_absolute_program,
    parse_version, probe_program, resolve, resolve_builtin_from, version_at_least,
};
pub use sandbox::{AgentPaths, SandboxError};
pub use session::{SessionStatus, SessionView, TranscriptEntry, TranscriptKind};
pub use transcript::TranscriptWriter;
