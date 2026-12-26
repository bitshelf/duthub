#![forbid(unsafe_code)]

//! Agent notices and DUT folder ownership reach the operator through the daemon
//! event stream instead of only sitting in the alert queue.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use duthub_core::alerts::{AlertCode, AlertItem, AlertSource, AlertText};
use duthub_core::keys::MemorySecretStore;
use duthub_core::model::{DutConfig, DutsFile};
use duthub_core::util::lock_unpoisoned;
use duthub_headless::{DaemonCore, DaemonEvent, DaemonOptions, TakeoverDirError};
use duthub_mcp::notify::{NotifyLevel, NotifyOutcome, NotifyRequest, UserNotifier};
use duthub_mcp::state::McpState;
use tempfile::TempDir;
use tokio::sync::broadcast::Receiver;

const MARKER: &str = ".duthub-dut-id";
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

fn options(dir: &Path) -> DaemonOptions {
    let config_dir = dir.join(".duthub");
    DaemonOptions {
        config_dir,
        work_dir: dir.join(".duthub").join("data"),
        artifact_root: dir.to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
        hid_backend: None,
        control_backend: None,
        network_provider: None,
        start_protocol_servers: false,
        start_device_watchers: false,
        demo_delay_ms: 1,
    }
}

/// Start a core on the test thread's runtime. The core is returned second so it
/// is dropped, and shuts down, before the runtime it borrows a handle from.
fn start(dir: &Path) -> (tokio::runtime::Runtime, Arc<DaemonCore>) {
    let rt = tokio::runtime::Runtime::new().expect("create tokio runtime");
    let core =
        DaemonCore::start_with_handle(options(dir), rt.handle().clone()).expect("start DaemonCore");
    (rt, core)
}

fn dut(id: &str, name: &str) -> DutConfig {
    serde_json::from_str(&format!(
        r#"{{"id":"{id}","name":"{name}","serial":{{"host":"local","port":""}}}}"#
    ))
    .expect("deserialize DutConfig")
}

/// Leave behind the folder of a DUT that is no longer configured.
fn orphaned_folder(dir: &Path, name: &str, owner: &str) {
    let folder = dir.join(name);
    std::fs::create_dir_all(&folder).expect("create DUT folder");
    std::fs::write(folder.join(MARKER), owner).expect("write owner marker");
    std::fs::write(folder.join("boot.log"), b"boot").expect("write artifact");
}

async fn next_event(
    rx: &mut Receiver<DaemonEvent>,
    matches: impl Fn(&DaemonEvent) -> bool,
) -> DaemonEvent {
    let started = Instant::now();
    loop {
        let remaining = EVENT_TIMEOUT.saturating_sub(started.elapsed());
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for a daemon event")
            .expect("daemon event channel closed");
        if matches(&event) {
            return event;
        }
    }
}

async fn no_event_within(
    rx: &mut Receiver<DaemonEvent>,
    matches: impl Fn(&DaemonEvent) -> bool,
    window: Duration,
) -> bool {
    let started = Instant::now();
    while started.elapsed() < window {
        let remaining = window.saturating_sub(started.elapsed());
        let Ok(event) = tokio::time::timeout(remaining, rx.recv()).await else {
            return true;
        };
        let Ok(event) = event else {
            return true;
        };
        if matches(&event) {
            return false;
        }
    }
    true
}

fn is_alert(source: AlertSource) -> impl Fn(&DaemonEvent) -> bool {
    move |event| matches!(event, DaemonEvent::Alert { item } if item.source == source)
}

fn is_resolved(source: AlertSource) -> impl Fn(&DaemonEvent) -> bool {
    move |event| {
        matches!(
            event,
            DaemonEvent::AlertResolved { source: event_source, .. } if *event_source == source
        )
    }
}

async fn next_alert(rx: &mut Receiver<DaemonEvent>, source: AlertSource) -> AlertItem {
    let DaemonEvent::Alert { item } = next_event(rx, is_alert(source)).await else {
        panic!("expected an alert event");
    };
    item
}

#[test]
fn notify_user_alert_is_pushed_to_subscribers() {
    let dir = TempDir::new().unwrap();
    let (rt, core) = start(dir.path());
    assert_eq!(
        UserNotifier::ui_connected(core.mcp_state().as_ref()),
        Some(false)
    );
    let mut events = core.subscribe();
    assert_eq!(
        UserNotifier::ui_connected(core.mcp_state().as_ref()),
        Some(true)
    );

    let outcome = UserNotifier::notify(
        core.mcp_state().as_ref(),
        &NotifyRequest {
            message: "please check the board".into(),
            title: Some("Agent".into()),
            level: NotifyLevel::Warning,
            dut_id: None,
            credential_id: None,
        },
    );
    assert_eq!(outcome, NotifyOutcome::Queued);

    let item = rt.block_on(next_alert(&mut events, AlertSource::AgentNotice));
    assert_eq!(item.text, AlertText::raw("Agent", "please check the board"));
    assert!(
        lock_unpoisoned(core.alerts())
            .pending_items()
            .iter()
            .any(|pending| pending.id == item.id)
    );
    core.shutdown();
}

#[test]
fn orphaned_folder_asks_the_operator_once_and_takeover_resolves_it() {
    let dir = TempDir::new().unwrap();
    orphaned_folder(dir.path(), "RK3576", "dut-dead");
    let (rt, core) = start(dir.path());
    let mut events = core.subscribe();
    let marker = dir.path().join("RK3576").join(MARKER);

    core.upsert_dut(dut("dut-live", "RK3576"), None)
        .expect("save DUT");
    let item = rt.block_on(next_alert(&mut events, AlertSource::DutDirectory));
    assert_eq!(item.dut_id, "dut-live");
    assert!(matches!(
        item.text,
        AlertText::Templated {
            code: AlertCode::DutDirectoryOrphaned,
            ..
        }
    ));
    // Until the operator decides, the folder stays closed.
    assert_eq!(
        duthub_core::dut_artifacts::list_files(dir.path(), "dut-live", "RK3576")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );

    // A later config commit does not ask again.
    core.upsert_dut(dut("dut-live", "RK3576"), None)
        .expect("save DUT again");
    assert!(rt.block_on(no_event_within(
        &mut events,
        is_alert(AlertSource::DutDirectory),
        Duration::from_millis(300)
    )));

    // The operator hands the folder over.
    let previous = core
        .takeover_dut_directory("dut-live")
        .expect("takeover")
        .expect("previous owner");
    assert_eq!(
        (previous.directory.as_str(), previous.owner.as_str()),
        ("RK3576", "dut-dead")
    );
    rt.block_on(next_event(
        &mut events,
        is_resolved(AlertSource::DutDirectory),
    ));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "dut-live");
    let files = duthub_core::dut_artifacts::list_files(dir.path(), "dut-live", "RK3576").unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| file.id.as_str())
            .collect::<Vec<_>>(),
        ["boot.log"]
    );
    core.shutdown();
}

#[test]
fn orphaned_folder_found_at_startup_is_pending_for_the_first_client() {
    let dir = TempDir::new().unwrap();
    orphaned_folder(dir.path(), "RK3576", "dut-dead");
    let mut file: DutsFile = serde_json::from_str(r#"{"version":1}"#).unwrap();
    file.duts = vec![dut("dut-live", "RK3576")];
    let config_dir = dir.path().join(".duthub");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("duts.json"),
        serde_json::to_vec(&file).unwrap(),
    )
    .unwrap();

    let (rt, core) = start(dir.path());
    let pending = lock_unpoisoned(core.alerts()).pending_items();
    assert!(
        pending
            .iter()
            .any(|item| item.dut_id == "dut-live" && item.source == AlertSource::DutDirectory)
    );
    // The core borrows a handle from the runtime, so it goes first.
    drop(core);
    drop(rt);
}

#[test]
fn folder_owned_by_another_configured_dut_is_never_offered() {
    let dir = TempDir::new().unwrap();
    let (rt, core) = start(dir.path());
    let mut events = core.subscribe();

    core.upsert_dut(dut("dut-a", "RK3576"), None)
        .expect("save first DUT");
    duthub_core::dut_artifacts::create_file(dir.path(), "dut-a", "RK3576", "boot.log")
        .expect("claim the folder");
    // A second DUT with the same name collides with a configured owner.
    core.upsert_dut(dut("dut-b", "RK3576"), None)
        .expect("save second DUT");
    assert!(rt.block_on(no_event_within(
        &mut events,
        is_alert(AlertSource::DutDirectory),
        Duration::from_millis(300)
    )));

    // Taking over is refused, and the MCP side raises no decision for it.
    let error = core.takeover_dut_directory("dut-b").unwrap_err();
    assert!(matches!(
        &error,
        TakeoverDirError::Directory(error) if error.kind() == std::io::ErrorKind::PermissionDenied
    ));
    assert!(
        !core
            .mcp_state()
            .report_dut_dir_orphan("dut-b", "RK3576", "dut-a")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("RK3576").join(MARKER)).unwrap(),
        "dut-a"
    );
    assert!(matches!(
        core.takeover_dut_directory("dut-missing"),
        Err(TakeoverDirError::DutNotFound(_))
    ));
    core.shutdown();
}

#[test]
fn mcp_folder_conflict_raises_one_decision_at_a_time() {
    let dir = TempDir::new().unwrap();
    orphaned_folder(dir.path(), "RK3576", "dut-dead");
    let (rt, core) = start(dir.path());
    let mut events = core.subscribe();
    core.upsert_dut(dut("dut-live", "RK3576"), None)
        .expect("save DUT");
    rt.block_on(next_alert(&mut events, AlertSource::DutDirectory));

    // While the decision is pending, a blocked Agent call does not ask twice.
    assert!(
        core.mcp_state()
            .report_dut_dir_orphan("dut-live", "RK3576", "dut-dead")
    );
    assert!(rt.block_on(no_event_within(
        &mut events,
        is_alert(AlertSource::DutDirectory),
        Duration::from_millis(200)
    )));

    // Once the operator dismissed it without deciding, the next blocked call
    // asks again. The dedup window is cleared the same way a resolved alert
    // clears it.
    {
        let mut center = lock_unpoisoned(core.alerts());
        center.acknowledge_pending();
        center.clear_dedup_for("dut-live", AlertSource::DutDirectory);
    }
    assert!(
        core.mcp_state()
            .report_dut_dir_orphan("dut-live", "RK3576", "dut-dead")
    );
    assert_eq!(
        rt.block_on(next_alert(&mut events, AlertSource::DutDirectory))
            .dut_id,
        "dut-live"
    );
    core.shutdown();
}

#[test]
fn decision_raised_by_a_blocked_call_is_not_repeated_by_config_commits() {
    let dir = TempDir::new().unwrap();
    let (rt, core) = start(dir.path());
    let mut events = core.subscribe();

    core.upsert_dut(dut("dut-live", "RK3576"), None)
        .expect("save DUT");
    // The stale folder only shows up after the DUT exists, so the first alert
    // comes from a blocked Agent call instead of the config commit.
    orphaned_folder(dir.path(), "RK3576", "dut-dead");
    assert!(
        core.mcp_state()
            .report_dut_dir_orphan("dut-live", "RK3576", "dut-dead")
    );
    rt.block_on(next_alert(&mut events, AlertSource::DutDirectory));

    // The operator dismisses it without deciding.
    lock_unpoisoned(core.alerts()).acknowledge_pending();

    // A later config commit knows the operator was already told.
    core.upsert_dut(dut("dut-live", "RK3576"), None)
        .expect("save DUT again");
    assert!(rt.block_on(no_event_within(
        &mut events,
        is_alert(AlertSource::DutDirectory),
        Duration::from_millis(300)
    )));
    core.shutdown();
}
