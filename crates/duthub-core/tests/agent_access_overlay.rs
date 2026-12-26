//! Runtime overlay tests for shared `AgentAccessRuntime` under the `EndpointScope` model.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use duthub_core::agent_access::{
    AgentAccessSettings, AgentCredential, AgentListener, AuthError, DutAction, EndpointScope,
    generate_token,
};
use duthub_core::domain::{DomainTopology, DutDomain};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig, HidConfig,
    McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
};
use duthub_core::{AgentAccessRuntime, Principal, store};

fn sample_dut(id: &str, domain_id: Option<&str>) -> DutConfig {
    DutConfig {
        id: id.into(),
        name: id.into(),
        domain_id: domain_id.map(str::to_owned),
        serial: SerialConfig::default(),
        adb: AdbConfig::default(),
        relay: RelayConfig::Disabled,
        mcp: McpConfig::default_http(),
        a2a: DutA2aConfig::default(),
        flash: FlashConfig::default(),
        media: DutMediaConfig::default(),
        heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
        openocd: OpenOcdConfig::default(),
        hid: HidConfig::default(),
    }
}

fn sample_topology() -> DomainTopology {
    DomainTopology::from_duts(&DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: vec![
            DutDomain {
                id: "dom-a".into(),
                name: "DomainA".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            },
            DutDomain {
                id: "dom-b".into(),
                name: "DomainB".into(),
                parent_id: None,
                description: String::new(),
                allowed_actions: None,
            },
        ],
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: vec![
            sample_dut("dut-1", Some("dom-a")),
            sample_dut("dut-2", Some("dom-b")),
        ],
    })
}

fn new_credential(
    id: &str,
    listener_id: Option<&str>,
    scope: EndpointScope,
    token: &str,
    enabled: bool,
    action_filter: Option<Vec<DutAction>>,
) -> AgentCredential {
    AgentCredential {
        id: id.into(),
        listener_id: listener_id.map(str::to_owned),
        scope,
        agent_name: format!("agent-{id}"),
        token: token.into(),
        enabled,
        action_filter,
    }
}

fn listener(id: &str, scope: EndpointScope) -> AgentListener {
    AgentListener {
        id: id.into(),
        port: 0,
        scope,
    }
}

fn registration(
    id: &str,
    scope: EndpointScope,
    token: &str,
    action_filter: Option<Vec<DutAction>>,
) -> (AgentListener, AgentCredential) {
    (
        listener(id, scope.clone()),
        new_credential(
            &format!("cred-{id}"),
            Some(id),
            scope,
            token,
            true,
            action_filter,
        ),
    )
}

fn agent(credential_id: &str) -> Principal {
    Principal::Agent {
        agent_name: format!("agent-{credential_id}"),
        credential_id: credential_id.into(),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "duthub-overlay-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn settings_file_in(dir: &Path) -> PathBuf {
    dir.join("settings.json")
}

fn persistent_off() -> AgentAccessSettings {
    AgentAccessSettings {
        enabled: false,
        ..Default::default()
    }
}

#[test]
fn internal_auth_uses_only_overlay_when_persistent_auth_is_off() {
    let token = generate_token();
    let other_token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(persistent_off(), sample_topology());
    assert!(!rt.enabled());
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();
    let (other, other_credential) = registration(
        "session-b",
        EndpointScope::domain("dom-b"),
        &other_token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(other, other_credential).unwrap();

    let principal = rt.authenticate_internal("session-a", &token).unwrap();
    assert_eq!(
        principal.audit_identity(),
        Some(("agent-cred-session-a", "cred-session-a"))
    );
    assert_eq!(
        rt.authenticate_internal("session-a", ""),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("", &token),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("session-a", "   "),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("session-a", "dth-wrong"),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("session-a", &other_token),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("missing", &token),
        Err(AuthError::Unauthorized)
    );

    assert!(!rt.enabled());
    assert_eq!(rt.settings().agents, []);
    assert_eq!(
        rt.authenticate_http(Some("session-a"), Some(&token)),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_http(None, Some(&token)),
        Err(AuthError::Unauthorized)
    );
}

#[test]
fn http_auth_never_accepts_runtime_tokens_and_internal_never_accepts_persistent_tokens() {
    let persistent_token = generate_token();
    let session_token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings {
            enabled: true,
            agents: vec![new_credential(
                "cred-persist",
                Some("listener-domain-dom-a"),
                EndpointScope::domain("dom-a"),
                &persistent_token,
                true,
                None,
            )],
            listeners: vec![AgentListener {
                id: "listener-domain-dom-a".into(),
                port: 8799,
                scope: EndpointScope::domain("dom-a"),
            }],
            ..Default::default()
        },
        sample_topology(),
    );
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &session_token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();

    assert_eq!(
        rt.authenticate_http(Some("listener-domain-dom-a"), Some(&persistent_token))
            .unwrap()
            .audit_identity(),
        Some(("agent-cred-persist", "cred-persist"))
    );
    assert_eq!(
        rt.authenticate_http(Some("listener-domain-dom-a"), Some(&session_token)),
        Err(AuthError::Unauthorized)
    );
    assert_eq!(
        rt.authenticate_internal("session-a", &persistent_token),
        Err(AuthError::Unauthorized)
    );
    assert!(
        rt.authenticate_internal("session-a", &session_token)
            .is_ok()
    );
}

#[test]
fn update_preserves_overlay_and_persistent_views_stay_clean() {
    let session_token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings::default(),
        sample_topology(),
    );
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &session_token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();

    rt.update(AgentAccessSettings {
        enabled: true,
        agents: vec![new_credential(
            "cred-domain-root",
            None,
            EndpointScope::root_domain(),
            &generate_token(),
            true,
            None,
        )],
        ..Default::default()
    });

    assert!(rt.is_runtime_listener("session-a"));
    assert!(
        rt.authenticate_internal("session-a", &session_token)
            .is_ok()
    );
    assert!(rt.credential_enabled("cred-session-a"));
    rt.authorize(&agent("cred-session-a"), "dut-1", DutAction::Read)
        .unwrap();
    assert!(
        rt.authorize(&agent("cred-session-a"), "dut-2", DutAction::Read)
            .is_err()
    );
    let settings = rt.settings();
    assert_eq!(settings.agents.len(), 1);
    assert_eq!(settings.agents[0].id, "cred-domain-root");
}

#[test]
fn runtime_listener_registration_rejects_invalid_shapes() {
    let token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings::default(),
        sample_topology(),
    );
    let scope = EndpointScope::domain("dom-a");

    // Empty listener id.
    for id in ["", "   "] {
        let err = rt
            .set_runtime_listener(
                listener(id, scope.clone()),
                new_credential("cred-x", Some(id), scope.clone(), &token, true, None),
            )
            .unwrap_err();
        assert!(matches!(err, AuthError::InvalidListener(_)));
    }

    // Empty credential id or token.
    for cred in [
        new_credential("", Some("session-x"), scope.clone(), &token, true, None),
        new_credential("cred-x", Some("session-x"), scope.clone(), "", true, None),
    ] {
        let err = rt
            .set_runtime_listener(listener("session-x", scope.clone()), cred)
            .unwrap_err();
        assert!(matches!(err, AuthError::InvalidListener(_)));
    }

    // Mismatched listenerId.
    let err = rt
        .set_runtime_listener(
            listener("session-x", scope.clone()),
            new_credential("cred-x", None, scope.clone(), &token, true, None),
        )
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidListener(_)));

    // Mismatched scope.
    let err = rt
        .set_runtime_listener(
            listener("session-x", scope.clone()),
            new_credential(
                "cred-x",
                Some("session-x"),
                EndpointScope::domain("dom-b"),
                &token,
                true,
                None,
            ),
        )
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidListener(_)));

    // Duplicate registration.
    rt.set_runtime_listener(
        listener("session-x", scope.clone()),
        new_credential(
            "cred-x",
            Some("session-x"),
            scope.clone(),
            &token,
            true,
            None,
        ),
    )
    .unwrap();
    let err = rt
        .set_runtime_listener(
            listener("session-x", scope.clone()),
            new_credential("cred-y", Some("session-x"), scope, &token, true, None),
        )
        .unwrap_err();
    assert!(matches!(err, AuthError::InvalidListener(_)));
}

#[test]
fn remove_runtime_listener_is_idempotent_and_revokes_token() {
    let token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings::default(),
        sample_topology(),
    );
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();
    assert!(rt.authenticate_internal("session-a", &token).is_ok());

    rt.remove_runtime_listener("session-a").unwrap();
    assert!(!rt.is_runtime_listener("session-a"));
    assert_eq!(
        rt.authenticate_internal("session-a", &token),
        Err(AuthError::Unauthorized)
    );
    assert!(!rt.credential_enabled("cred-session-a"));
    rt.remove_runtime_listener("session-a").unwrap();
    rt.remove_runtime_listener("never-registered").unwrap();
}

#[test]
fn credential_debug_masks_token() {
    let token = generate_token();
    let credential = new_credential(
        "cred-a",
        Some("session-a"),
        EndpointScope::domain("dom-a"),
        &token,
        true,
        Some(vec![DutAction::Read]),
    );
    let debug = format!("{credential:?}");
    assert!(!debug.contains(&token), "Debug leaked token: {debug}");
    assert!(debug.contains("[REDACTED]"));
}

#[test]
fn session_token_is_never_written_to_settings_json() {
    let dir = temp_dir("settings-json");
    let session_token = generate_token();
    let persistent_token = generate_token();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings {
            enabled: true,
            agents: vec![new_credential(
                "cred-domain-root",
                None,
                EndpointScope::root_domain(),
                &persistent_token,
                true,
                None,
            )],
            ..Default::default()
        },
        sample_topology(),
    );
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &session_token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();

    let mut settings = store::load_settings(&dir).unwrap();
    settings.agent_access = rt.settings();
    store::save_settings_atomic(&dir, &settings).unwrap();

    let raw = std::fs::read_to_string(settings_file_in(&dir)).unwrap();
    assert!(!raw.contains(&session_token));
    assert!(!raw.contains("cred-session-a"));
    assert!(!raw.contains("session-a"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lease_credential_enabled_merges_overlay() {
    let rt = AgentAccessRuntime::from_settings_and_topology(persistent_off(), sample_topology());
    assert!(rt.lease_credential_enabled("local-admin"));

    let token = generate_token();
    let (session, credential) = registration(
        "session-a",
        EndpointScope::domain("dom-a"),
        &token,
        Some(vec![DutAction::Read]),
    );
    rt.set_session_listener(session, credential).unwrap();
    assert!(rt.lease_credential_enabled("cred-session-a"));
    assert!(!rt.lease_credential_enabled("cred-unknown"));

    let mut settings = AgentAccessSettings {
        enabled: true,
        agents: vec![new_credential(
            "cred-domain-root",
            None,
            EndpointScope::root_domain(),
            &generate_token(),
            true,
            None,
        )],
        ..Default::default()
    };
    rt.update(settings.clone());
    assert!(rt.lease_credential_enabled("cred-domain-root"));
    assert!(!rt.lease_credential_enabled("local-admin"));
    settings.agents[0].enabled = false;
    rt.update(settings);
    assert!(!rt.lease_credential_enabled("cred-domain-root"));
}
