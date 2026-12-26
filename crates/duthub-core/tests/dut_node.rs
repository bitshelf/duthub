//! Tests for `DutNode` aggregation, recipe planning, resource conflict
//! validation, and backward-compatible `duts.json` serialization.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use duthub_core::agent_access::DutAction;
use duthub_core::model::{
    AdbConfig, CaptureInput, DutA2aConfig, DutConfig, DutMediaConfig, DutsFile, FlashConfig,
    HidConfig, McpConfig, OpenOcdConfig, RelayBoard, RelayChannels, RelayConfig, SerialConfig,
};
use duthub_core::node::{
    DutNode, NodeCapability, NodeRecipe, NodeResource, RecipeError, RecipeStep, RelayRole,
    ResourceConflict, plan_recipe, required_actions, validate_node_resources,
};

fn sample_dut(id: &str, port: &str) -> DutConfig {
    DutConfig {
        id: id.into(),
        name: format!("Board {id}"),
        domain_id: None,
        serial: SerialConfig {
            host: "local".into(),
            port: port.into(),
            baud: 115_200,
            format: "8N1".into(),
            disable_log_persistence: false,
            reference_log: None,
            split_logs: false,
            reference_similarity: None,
            highlight_agent_commands: true,
            garble_guard: true,
        },
        adb: AdbConfig::default(),
        relay: RelayConfig::Disabled,
        mcp: McpConfig::StreamableHttp {
            url: "http://127.0.0.1:8797/mcp".into(),
        },
        a2a: DutA2aConfig::default(),
        flash: FlashConfig::default(),
        media: DutMediaConfig::default(),
        heartbeat: duthub_core::HeartbeatConfig::default(),
        openocd: OpenOcdConfig::default(),
        hid: HidConfig::default(),
    }
}

#[test]
fn example_duts_json_roundtrips_without_openocd_or_hid_keys() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let example_path = manifest_dir.join("../../docs/examples/duts.json");
    let raw = std::fs::read_to_string(&example_path).expect("read example duts.json");
    let parsed: DutsFile = serde_json::from_str(&raw).expect("parse duts.json");
    let serialized = serde_json::to_string(&parsed).expect("serialize duts.json");
    assert!(!serialized.contains("\"openocd\""));
    assert!(!serialized.contains("\"hid\""));
}

#[test]
fn dut_node_aggregates_all_channels_and_plans_recipes() {
    let mut dut = sample_dut("board-a", "COM8");
    dut.relay = RelayConfig::UsbBoard {
        board_id: "relay-1".into(),
        channels: RelayChannels {
            power: Some(1),
            reset: Some(2),
            power_key: Some(3),
            download: Some(4),
            ..RelayChannels::default()
        },
    };
    dut.adb = AdbConfig {
        mode: "manual".into(),
        host: "local".into(),
        serial: "0402101560".into(),
        tool: "adb".into(),
    };
    dut.media.hdmi = CaptureInput {
        enabled: Some(true),
        video: "UGREEN 35866".into(),
        ..CaptureInput::default()
    };
    dut.openocd = OpenOcdConfig {
        enabled: true,
        adapter: "cmsis-dap".into(),
        probe_serial: "DAP-001".into(),
        transport: "swd".into(),
        target: "stm32f4x".into(),
        speed_khz: Some(4_000),
        executable: String::new(),
        extra_args: Vec::new(),
    };
    dut.hid = HidConfig {
        enabled: true,
        vendor_id: Some(0x1234),
        product_id: Some(0x5678),
        serial: "HID-01".into(),
        usage_page: Some(0x01),
        usage: Some(0x06),
    };

    let file = DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: vec![RelayBoard {
            id: "relay-1".into(),
            name: "Bench Relay".into(),
            host: "local".into(),
            node: "COM23".into(),
            driver: "ch340".into(),
            channel_count: 8,
        }],
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: vec![dut],
    };

    let node = DutNode::new(&file, &file.duts[0]);
    let resources = node.resources();
    assert!(
        resources
            .iter()
            .any(|r| matches!(r, NodeResource::Uart { port, .. } if port == "COM8"))
    );
    assert!(
        resources
            .iter()
            .any(|r| matches!(r, NodeResource::Adb { serial, .. } if serial == "0402101560"))
    );
    assert!(
        resources
            .iter()
            .any(|r| matches!(r, NodeResource::Capture { source, description, .. } if source == "hdmi" && !description.is_empty()))
    );
    assert!(
        resources
            .iter()
            .any(|r| matches!(r, NodeResource::Relay { role: RelayRole::PowerKey, description, .. } if !description.is_empty()))
    );
    assert!(resources.iter().any(
        |r| matches!(r, NodeResource::OpenOcd { probe_serial, .. } if probe_serial == "DAP-001")
    ));
    assert!(
        resources
            .iter()
            .any(|r| matches!(r, NodeResource::Hid { serial, .. } if serial == "HID-01"))
    );

    let caps = node.capabilities();
    assert!(caps.contains(&NodeCapability::UartConsole));
    assert!(caps.contains(&NodeCapability::Power));
    assert!(caps.contains(&NodeCapability::EnterDownload));
    assert!(caps.contains(&NodeCapability::ProbeDebug));
    assert!(caps.contains(&NodeCapability::HidInject));

    let reboot_steps = plan_recipe(&node, NodeRecipe::Reboot).unwrap();
    assert_eq!(reboot_steps, vec![RecipeStep::PowerCycle]);
    assert!(required_actions(&reboot_steps).contains(&DutAction::Power));

    let download_steps = plan_recipe(&node, NodeRecipe::RebootIntoDownload).unwrap();
    assert_eq!(download_steps, vec![RecipeStep::EnterDownload]);
    assert!(required_actions(&download_steps).contains(&DutAction::Relay));
}

#[test]
fn missing_relay_returns_unavailable_error() {
    let file = DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: vec![sample_dut("board-bare", "COM9")],
    };
    let node = DutNode::new(&file, &file.duts[0]);
    assert!(matches!(
        plan_recipe(&node, NodeRecipe::RebootIntoDownload),
        Err(RecipeError::Unavailable { .. })
    ));
}

#[test]
fn validate_node_resources_detects_cross_dut_conflicts() {
    let mut a = sample_dut("dut-a", "COM8");
    let mut b = sample_dut("dut-b", "COM8");
    a.relay = RelayConfig::UsbSerial {
        host: "local".into(),
        node: "COM23".into(),
        driver: "ch340".into(),
        channels: RelayChannels {
            reset: Some(1),
            ..RelayChannels::default()
        },
    };
    b.relay = RelayConfig::UsbSerial {
        host: "local".into(),
        node: "COM23".into(),
        driver: "ch340".into(),
        channels: RelayChannels {
            power: Some(1),
            ..RelayChannels::default()
        },
    };
    a.openocd = OpenOcdConfig {
        enabled: true,
        probe_serial: "PROBE-99".into(),
        ..OpenOcdConfig::default()
    };
    b.openocd = a.openocd.clone();

    let file = DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: BTreeMap::new(),
        disabled_mcp_duts: BTreeSet::new(),
        mcp_loopback_only_duts: BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: BTreeSet::new(),
        mcp_loopback_only_domains: BTreeSet::new(),
        duts: vec![a, b],
    };

    let conflicts = validate_node_resources(&file);
    assert!(
        conflicts
            .iter()
            .any(|c| matches!(c, ResourceConflict::DuplicateUart { .. }))
    );
    assert!(conflicts.iter().any(|c| matches!(
        c,
        ResourceConflict::DuplicateRelayChannel { channel: 1, .. }
    )));
    assert!(
        conflicts
            .iter()
            .any(|c| matches!(c, ResourceConflict::DuplicateOpenOcdProbe { .. }))
    );
}
