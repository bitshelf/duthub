//! UI-free Agent runtime support: LLM provider probes, model base-URL
//! validation, and headless Goose ACP / CLI agent hosting.

#![forbid(unsafe_code)]

pub mod host;
pub mod llm;

pub use host::{
    AcpClient, AcpEvent, AgentLaunchSpec, AgentPaths, BindingSource, BundleError,
    CLAUDE_CODE_PROFILE, CliEvent, CliPlan, GOOSE_AGENT_ID, GOOSE_TOOL_ID, GOOSE_VERSION,
    GooseBinding, GooseInstallState, HostError, HostEvents, HostManager, InitializeInfo,
    ListenerError, MIN_GOOSE_VERSION, McpServerRef, ProgramProbe, RegistryError, SandboxError,
    SessionInfo, SessionListener, SessionStatus, SessionView, StopJoin, TranscriptEntry,
    TranscriptKind, TranscriptWriter, claude_code_plan, claude_code_plan_with_resume,
    downloaded_goose, ensure_cli_launchable, ensure_goose_version, ensure_launchable,
    goose_install_state, goose_install_state_from, goose_install_state_in, is_absolute_program,
    parse_claude_event, parse_version, probe_program, resolve, resolve_builtin_from,
    version_at_least,
};
pub use llm::{
    LlmError, TestRequest, TestResponse, fetch_available_models, test_model_api,
    test_model_connection, validate_model_base,
};
