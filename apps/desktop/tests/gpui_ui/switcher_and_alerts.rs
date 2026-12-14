//! Black-box GPUI UI integration tests for host switcher, alerts, and test-clock timers.

use std::time::Duration;

use duthub_core::alerts::{AlertItem, AlertLevel, AlertSource, AlertText};
use duthub_remote::{AuthPreference, HostsFile, RemoteHostEntry, RemoteShell};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, TestAppContext};

use crate::common::{FixtureOptions, open_workbench};

#[gpui_kit::test]
fn host_switcher_opens_with_shortcut_filters_and_jumps_to_remote_settings(cx: &mut TestAppContext) {
    let mut hosts = HostsFile::default();
    hosts.hosts.push(RemoteHostEntry {
        id: "lab-rig-1".to_owned(),
        label: "Lab Bench Alpha".to_owned(),
        address: "192.168.10.21:22".to_owned(),
        auth: AuthPreference::Agent,
        shell: RemoteShell::Posix,
        remote_binary: None,
        remote_workdir: None,
        remember_secret: false,
    });

    let harness = open_workbench(
        cx,
        FixtureOptions {
            remote_hosts: Some(hosts),
            ..FixtureOptions::default()
        },
    );

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.press("ctrl-shift-k", cx);
        assert!(window.find("switcher-card").visible());
        assert!(window.find("sw-item-0").visible());
        assert!(window.find("sw-item-1").visible());

        window.input("lab", cx);
        assert!(window.find("sw-item-0").visible());
        assert!(window.try_find("sw-item-1").is_none());

        window.click("sw-add-remote", cx);
        assert!(window.find("settings-overlay-root").visible());
        assert!(window.find("remote-row-local").visible());
        assert!(window.find("remote-row-lab-rig-1").visible());
    })
    .expect("open switcher via shortcut and jump to remote hosts settings");
}

#[gpui_kit::test]
fn initial_alert_opens_dialog_and_suppress_dismisses_it(cx: &mut TestAppContext) {
    let alert = AlertItem {
        id: 1,
        text: AlertText::raw("Serial Link Lost", "Port COM9 disconnected unexpectedly"),
        source: AlertSource::Serial,
        level: AlertLevel::Warning,
        at: 1,
        dut_id: "dut-a".to_owned(),
        repeat: 0,
    };

    let harness = open_workbench(
        cx,
        FixtureOptions {
            initial_alerts: vec![alert],
            ..FixtureOptions::default()
        },
    );

    cx.update_window(harness.window.into(), |_, window, cx| {
        assert!(window.has_active_dialog(cx));
        assert!(window.find("alert-suppress").visible());
        assert!(window.find("alert-ack").visible());

        window.click("alert-suppress", cx);
    })
    .expect("suppress initial alert dialog");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(!window.has_active_dialog(cx));
    })
    .expect("verify initial alert dialog closed");
}

#[gpui_kit::test]
fn housekeeping_timer_ticks_deterministically_on_test_clock(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    cx.executor().advance_clock(Duration::from_millis(40));
    cx.run_until_parked();

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("workbench-root").visible());
    })
    .expect("render after deterministic housekeeping tick");
}
