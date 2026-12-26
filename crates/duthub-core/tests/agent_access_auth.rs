//! Agent access model integration tests under the `EndpointScope` / `Domain` model.

use std::collections::{BTreeMap, BTreeSet};

use duthub_core::agent_access::{
    AgentAccessSettings, AgentCredential, DutAction, EndpointScope, generate_token,
};
use duthub_core::domain::{DomainTopology, DutDomain};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig, HidConfig,
    McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
};
use duthub_core::{AgentAccessRuntime, Principal, SettingsFile};

fn settings_with(agents: Vec<AgentCredential>, enabled: bool) -> SettingsFile {
    let mut settings = duthub_core::store::default_settings();
    settings.agent_access = AgentAccessSettings {
        enabled,
        agents,
        ..Default::default()
    };
    settings
}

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

fn sample_duts() -> DutsFile {
    DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: vec![DutDomain {
            id: "dom-a".into(),
            name: "LabA".into(),
            parent_id: None,
            description: String::new(),
            allowed_actions: None,
        }],
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: vec![
            sample_dut("dut-1", Some("dom-a")),
            sample_dut("dut-2", None),
        ],
    }
}

#[test]
fn legacy_settings_file_defaults_mcp_switches_on_and_omits_section() {
    let legacy = serde_json::json!({
        "version": 1,
        "appearance": { "theme": "dark", "language": "zh-CN", "platform": "windows" }
    });
    let parsed: SettingsFile = serde_json::from_value(legacy).unwrap();
    assert_eq!(parsed.agent_access, AgentAccessSettings::default());
    assert!(parsed.agent_access.enabled);
    assert!(parsed.agent_access.lan_access);
    assert!(parsed.agent_access.experimental_file_uploads);
    assert_eq!(parsed.agent_access.http_port, 8797);
    assert_eq!(parsed.agent_access.lease_ttl_secs, 120);
    let back = serde_json::to_value(&parsed).unwrap();
    assert!(back.get("agentAccess").is_none());
}

#[test]
fn agent_access_section_roundtrips_camel_case() {
    let token = generate_token();
    let settings = settings_with(
        vec![AgentCredential {
            listener_id: None,
            id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
            scope: EndpointScope::root_domain(),
            agent_name: "Global Domain (root)".into(),
            token: token.clone(),
            enabled: true,
            action_filter: None,
        }],
        true,
    );
    let value = serde_json::to_value(&settings).unwrap();
    let section = value
        .get("agentAccess")
        .expect("non-default section must be serialized");
    assert_eq!(section["httpPort"], serde_json::json!(8797));
    assert_eq!(section["leaseTtlSecs"], serde_json::json!(120));
    assert_eq!(
        section["agents"][0]["scope"],
        serde_json::json!({ "kind": "domain", "domainId": "root" })
    );
    let re: SettingsFile = serde_json::from_value(value).unwrap();
    assert_eq!(re, settings);
    assert_eq!(re.agent_access.agents[0].token, token);
}

#[test]
fn settings_file_store_roundtrip_with_agent_access() {
    let dir = tempfile::tempdir().unwrap();
    let token = generate_token();
    let settings = settings_with(
        vec![AgentCredential {
            listener_id: None,
            id: DutAction::ROOT_DOMAIN_CREDENTIAL_ID.into(),
            scope: EndpointScope::root_domain(),
            agent_name: "Root".into(),
            token,
            enabled: false,
            action_filter: Some(vec![DutAction::Read]),
        }],
        false,
    );
    duthub_core::store::save_settings_atomic(dir.path(), &settings).unwrap();
    let loaded = duthub_core::store::load_settings(dir.path()).unwrap();
    assert_eq!(loaded, settings);
}

#[test]
fn runtime_auth_matrix_follows_dynamic_topology() {
    let token = generate_token();
    let mut duts = sample_duts();
    let rt = AgentAccessRuntime::from_settings_and_topology(
        AgentAccessSettings {
            enabled: false,
            agents: vec![AgentCredential {
                listener_id: None,
                id: "cred-domain-dom-a".into(),
                scope: EndpointScope::domain("dom-a"),
                agent_name: "LabA".into(),
                token: token.clone(),
                enabled: true,
                action_filter: Some(vec![DutAction::Read]),
            }],
            ..Default::default()
        },
        DomainTopology::from_duts(&duts),
    );
    assert_eq!(rt.authenticate(None).unwrap(), Principal::LocalAdmin);

    rt.update(AgentAccessSettings {
        enabled: true,
        agents: rt.settings().agents.clone(),
        ..Default::default()
    });
    let p = rt.authenticate(Some(&token)).unwrap();
    assert!(p.audit_identity().is_some());
    assert!(rt.authenticate(Some(&generate_token())).is_err());

    rt.authorize(&p, "dut-1", DutAction::Read).unwrap();
    assert!(rt.authorize(&p, "dut-1", DutAction::SerialWrite).is_err());
    assert!(rt.authorize(&p, "dut-2", DutAction::Read).is_err());
    rt.authorize(&Principal::LocalAdmin, "dut-9", DutAction::Flash)
        .unwrap();

    // Moving dut-2 into dom-a grants read access immediately via topology swap.
    duts.assign_dut_domain("dut-2", Some("dom-a")).unwrap();
    rt.update_topology(DomainTopology::from_duts(&duts));
    rt.authorize(&p, "dut-2", DutAction::Read).unwrap();
}
