//! serde contract for `duts.json` strict schema enforcement, `SerialConfig.garbleGuard`,
//! and `alertsByDut` persistence.

use duthub_core::model::{AlertSettings, DutsFile, SerialConfig};

fn empty_duts() -> DutsFile {
    DutsFile {
        version: 1,
        hosts: Vec::new(),
        relay_boards: Vec::new(),
        alerts_by_dut: std::collections::BTreeMap::new(),
        disabled_mcp_duts: std::collections::BTreeSet::new(),
        mcp_loopback_only_duts: std::collections::BTreeSet::new(),
        domains: Vec::new(),
        disabled_mcp_domains: std::collections::BTreeSet::new(),
        mcp_loopback_only_domains: std::collections::BTreeSet::new(),
        duts: Vec::new(),
    }
}

#[test]
fn empty_optional_maps_are_not_serialized() {
    let raw = serde_json::to_value(empty_duts()).unwrap();
    assert!(raw.get("alertsByDut").is_none(), "{raw}");
    assert!(raw.get("disabledMcpDuts").is_none(), "{raw}");
    assert!(raw.get("mcpLoopbackOnlyDuts").is_none(), "{raw}");
}

#[test]
fn dedicated_mcp_defaults_on_and_disabled_ids_survive_reload() {
    let minimal = serde_json::json!({"version": 1});
    let mut file: DutsFile = serde_json::from_value(minimal).unwrap();
    assert!(
        serde_json::to_value(&file)
            .unwrap()
            .get("disabledMcpDuts")
            .is_none()
    );
    file.disabled_mcp_duts.insert("dut-a".into());
    let raw = serde_json::to_value(&file).unwrap();
    assert_eq!(raw["disabledMcpDuts"], serde_json::json!(["dut-a"]));
    assert_eq!(serde_json::from_value::<DutsFile>(raw).unwrap(), file);
}

#[test]
fn legacy_garbled_by_dut_is_rejected_with_error() {
    let legacy = serde_json::json!({
        "version": 1,
        "garbledByDut": {
            "dut-1": { "enabled": true }
        }
    });
    let err = serde_json::from_value::<DutsFile>(legacy.clone())
        .expect_err("legacy garbledByDut must be rejected");
    assert!(
        err.to_string().contains("garbledByDut"),
        "unexpected error: {err}"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("duts.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let load_err = duthub_core::store::load_duts(dir.path())
        .expect_err("load_duts must reject legacy garbledByDut");
    assert!(
        load_err.to_string().contains("garbledByDut"),
        "unexpected load_duts error: {load_err}"
    );
    let has_backup = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("duts.corrupt-") && name.ends_with(".json")
        });
    assert!(
        has_backup,
        "load_duts should create a corrupt backup for incompatible duts.json"
    );
}

#[test]
fn serial_garble_guard_defaults_true_roundtrips_false_and_rejects_unknown_fields() {
    let raw_minimal = serde_json::json!({
        "version": 1,
        "duts": [{
            "id": "dut-1",
            "name": "Board 1",
            "serial": {
                "host": "local",
                "port": "COM3"
            }
        }]
    });
    let mut file: DutsFile = serde_json::from_value(raw_minimal).unwrap();
    assert!(file.duts[0].serial.garble_guard);
    let serialized = serde_json::to_value(&file).unwrap();
    assert!(
        serialized["duts"][0]["serial"].get("garbleGuard").is_none(),
        "default true garbleGuard should be omitted: {serialized}"
    );

    let dir = tempfile::tempdir().unwrap();
    file.duts[0].serial.garble_guard = false;
    duthub_core::store::save_duts_atomic(dir.path(), &file).unwrap();
    let raw_saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("duts.json")).unwrap())
            .unwrap();
    assert_eq!(
        raw_saved["duts"][0]["serial"]["garbleGuard"],
        serde_json::json!(false)
    );

    let loaded = duthub_core::store::load_duts(dir.path())
        .unwrap()
        .expect("duts.json should exist");
    assert!(!loaded.duts[0].serial.garble_guard);

    let err = serde_json::from_value::<SerialConfig>(serde_json::json!({
        "host": "local",
        "port": "COM3",
        "unknownSerialFlag": true
    }))
    .expect_err("unknown SerialConfig field must be rejected");
    assert!(
        err.to_string().contains("unknownSerialFlag"),
        "unexpected error: {err}"
    );
}

#[test]
fn alerts_map_save_load_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let mut file = empty_duts();
    file.alerts_by_dut.insert(
        "dut-1".into(),
        AlertSettings {
            enabled: false,
            suppressed_sources: vec!["serial".into()],
        },
    );
    duthub_core::store::save_duts_atomic(dir.path(), &file).unwrap();

    let loaded = duthub_core::store::load_duts(dir.path()).unwrap().unwrap();
    assert!(!loaded.alerts_by_dut["dut-1"].enabled);
    assert_eq!(loaded.alerts_by_dut["dut-1"].suppressed_sources, ["serial"]);
}
