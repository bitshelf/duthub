//! Black-box GPUI UI integration tests for workbench boot, settings, and dialogs.

use std::sync::atomic::Ordering;

use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, TestAppContext};

use crate::common::{FixtureOptions, open_workbench};

#[gpui_kit::test]
fn workbench_boots_renders_home_and_tracks_focus(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    assert!(
        harness.frames.load(Ordering::Relaxed) >= 1,
        "initial frame should increment render counter"
    );

    cx.update_window(harness.window.into(), |_, window, _| {
        let root = window.find("workbench-root");
        assert!(root.visible());
        assert_eq!(root.focused(), Some(true));
        assert!(root.bounds().size.width > gpui_kit::px(0.));
        assert!(root.bounds().size.height > gpui_kit::px(0.));

        assert!(window.find("tb-menu").visible());
        assert!(window.find("tb-host-switcher").visible());
        assert!(window.find("tb-plus").visible());
    })
    .expect("inspect home workbench");
}

#[gpui_kit::test]
fn workspace_menu_opens_settings_navigates_and_closes_on_escape(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("tb-menu", cx);
        assert!(window.find("ws-menu-popup").visible());

        window.click("menu-settings", cx);
        assert!(window.find("settings-overlay-root").visible());

        window.click("nav-mcp", cx);
        window.click("nav-about", cx);
        assert!(window.find("settings-overlay-root").visible());

        window.press("escape", cx);
        assert!(window.try_find("settings-overlay-root").is_none());
    })
    .expect("navigate and dismiss settings via workspace menu");
}

#[gpui_kit::test]
fn settings_search_filters_and_escape_clears_before_closing(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("tb-menu", cx);
        window.click("menu-settings", cx);
        assert!(window.find("settings-overlay-root").visible());

        window.click("cfg-search", cx);
        window.input("relay", cx);
    })
    .expect("type query into settings search input");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-search-results").visible());
        assert!(window.find("settings-search-hit-0").visible());

        window.press("escape", cx);
    })
    .expect("press escape once to clear settings search");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-overlay-root").visible());
        assert!(window.try_find("settings-search-results").is_none());

        window.press("escape", cx);
    })
    .expect("press escape again to close settings overlay");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("settings-overlay-root").is_none());
    })
    .expect("verify settings overlay closed");
}

#[gpui_kit::test]
fn new_connection_view_opens_from_home_and_closes_on_escape(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("home-create-conn", cx);
        assert!(window.find("conn-close-create").visible());

        window.press("escape", cx);
        assert!(window.try_find("conn-close-create").is_none());
    })
    .expect("open and dismiss new connection view from home");
}

#[gpui_kit::test]
fn new_connection_split_logs_toggle_reveals_boot_reference_fields(cx: &mut TestAppContext) {
    let harness = open_workbench(cx, FixtureOptions::default());

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("home-create-conn", cx);
        assert!(window.find("dut-name").visible());
        assert!(window.try_find("opt-serial-garble-guard").is_none());
        assert!(window.find("opt-save-serial-logs").visible());
        assert!(window.find("opt-split-serial-logs").visible());
        assert!(window.try_find("boot-reference").is_none());

        window.click("opt-split-serial-logs", cx);
    })
    .expect("enable split serial logs toggle");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        for _ in 0..4 {
            if window.find("boot-similarity").visible() {
                break;
            }
            window.scroll(
                "opt-split-serial-logs",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                    gpui_kit::px(0.),
                    gpui_kit::px(-200.),
                )),
                cx,
            );
        }
        assert!(window.find("boot-reference").visible());
        assert!(window.find("boot-similarity").visible());

        // Turning off "Save logs" hides boot log splitting and its dependent controls.
        window.click("opt-save-serial-logs", cx);
    })
    .expect("verify boot reference and similarity inputs appear and hide when saving logs is off");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("opt-split-serial-logs").is_none());
        assert!(window.try_find("boot-reference").is_none());
        assert!(window.try_find("boot-similarity").is_none());
    })
    .expect("verify split log controls hide when saving logs is disabled");
}
