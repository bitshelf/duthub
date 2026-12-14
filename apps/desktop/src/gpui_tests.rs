//! White-box GPUI tests covering `Workbench` tabs, terminal find, relay safety,
//! and randomized UI navigation invariants.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use duthub_core::heartbeat::HeartbeatConfig;
use duthub_core::ipc::{GarbledStats, ScreenRow, ScreenSnapshot};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, FlashConfig, HidConfig, McpConfig,
    OpenOcdConfig, RelayConfig, SerialConfig,
};
use gpui_kit::base::Root;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, px, size};
use rand::RngExt as _;
use rand::rngs::StdRng;
use tempfile::TempDir;

use crate::core_handle::CoreHandle;
use crate::settings_overlay::SettingsPage;
use crate::terminal_view::TerminalBuffer;
use crate::theme::{self, ThemeMode};
use crate::workbench::Workbench;

struct WhiteboxHarness {
    _temp_dir: TempDir,
    window: WindowHandle<Root>,
    workbench: Entity<Workbench>,
    frames: Arc<AtomicUsize>,
}

fn sample_dut(id: &str, name: &str) -> DutConfig {
    DutConfig {
        id: id.to_owned(),
        name: name.to_owned(),
        serial: SerialConfig {
            host: "local".to_owned(),
            port: "DEMO".to_owned(),
            baud: 115_200,
            format: "8N1".to_owned(),
            reference_log: None,
            reference_similarity: None,
            split_logs: false,
        },
        adb: AdbConfig::default(),
        relay: RelayConfig::Disabled,
        mcp: McpConfig::StreamableHttp { url: String::new() },
        a2a: DutA2aConfig::default(),
        flash: FlashConfig::default(),
        media: DutMediaConfig::default(),
        heartbeat: HeartbeatConfig::default(),
        openocd: OpenOcdConfig::default(),
        hid: HidConfig::default(),
    }
}

fn open_test_workbench(cx: &mut TestAppContext) -> WhiteboxHarness {
    let temp_dir = TempDir::new().expect("create temp dir");
    let workdir = temp_dir.path().to_path_buf();
    let cfg_dir = workdir.join(".duthub");
    std::fs::create_dir_all(&cfg_dir).expect("create .duthub dir");
    let core = CoreHandle::new_with_mode(cfg_dir, workdir.clone(), Some(workdir), false)
        .expect("create offline CoreHandle");
    let frames = Arc::new(AtomicUsize::new(0));

    cx.update(|cx| {
        gpui_kit::init(cx);
        theme::apply_brand(cx, ThemeMode::default());
    });
    let mut built = None;
    let frames_for_view = Arc::clone(&frames);
    let window = cx.open_window(size(px(1200.), px(760.)), |window, cx| {
        let view = cx.new(|cx| Workbench::new(cx, core, Vec::new(), frames_for_view, true));
        built = Some(view.clone());
        Root::new(view, window, cx)
    });
    let workbench = built.expect("test workbench builder ran");

    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render initial frame");

    WhiteboxHarness {
        _temp_dir: temp_dir,
        window,
        workbench,
        frames,
    }
}

#[gpui_kit::test]
fn dut_tabs_open_switch_and_close_via_ui(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![
            sample_dut("dut-a", "Board Alpha"),
            sample_dut("dut-b", "Board Beta"),
        ];
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("home-card-dut-a", cx);
        assert!(window.find("tab-dut-a").visible());
        assert!(window.find("terminal-viewport").visible());
    })
    .expect("open dut-a tab from home card");

    assert_eq!(
        harness
            .workbench
            .read_with(cx, |wb, _| wb.active_tab_dut.clone()),
        Some("dut-a".to_owned())
    );

    harness.workbench.update(cx, |wb, cx| {
        wb.open_dut_tab("dut-b", false);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("tab-dut-a", cx);
    })
    .expect("switch back to dut-a tab");

    assert_eq!(
        harness
            .workbench
            .read_with(cx, |wb, _| wb.active_tab_dut.clone()),
        Some("dut-a".to_owned())
    );

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("tab-close-dut-a", cx);
    })
    .expect("close dut-a tab");

    let (open_tabs, active_tab) = harness.workbench.read_with(cx, |wb, _| {
        (wb.open_tabs.clone(), wb.active_tab_dut.clone())
    });
    assert_eq!(open_tabs, vec!["dut-b".to_owned()]);
    assert_eq!(active_tab, Some("dut-b".to_owned()));
}

#[gpui_kit::test]
fn terminal_find_bar_searches_snapshot_and_restores_focus(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        let mut buf = TerminalBuffer::new();
        buf.seq = 1;
        buf.snapshot = Some(Arc::new(ScreenSnapshot {
            rows: vec![
                ScreenRow {
                    text: "boot: starting kernel".to_owned(),
                    fg: None,
                    bg: None,
                },
                ScreenRow {
                    text: "ready: login prompt".to_owned(),
                    fg: None,
                    bg: None,
                },
            ],
            cursor_row: Some(1),
            cursor_char: Some(0),
            application_cursor: false,
            bracketed_paste: false,
            garbled: GarbledStats::default(),
        }));
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("ctrl-f", cx);
        window.input("kernel", cx);
    })
    .expect("open find bar and enter search query");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("schedule background terminal find scan");

    cx.run_until_parked();

    let (find_open, hit_count) = harness
        .workbench
        .read_with(cx, |wb, _| (wb.find.open, wb.find.count()));
    assert!(find_open);
    assert_eq!(hit_count, 1);

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.press("escape", cx);
    })
    .expect("press escape to close terminal find bar");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("workbench-root").focused(), Some(true));
    })
    .expect("verify focus restored to workbench-root");

    assert!(
        !harness.workbench.read_with(cx, |wb, _| wb.find.open),
        "find bar should close on Escape"
    );
}

#[gpui_kit::test]
fn relay_hold_releases_when_opening_non_relay_settings(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.active_relay_holds
            .insert(("dut-a".to_owned(), "relay-power".to_owned()), 1);
        wb.open_settings_page(SettingsPage::General);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-overlay-root").visible());
    })
    .expect("render settings overlay");

    assert!(
        harness
            .workbench
            .read_with(cx, |wb, _| wb.active_relay_holds.is_empty())
    );
}

#[gpui_kit::test(iterations = 10)]
fn randomized_workbench_navigation_preserves_invariants(cx: &mut TestAppContext, mut rng: StdRng) {
    let harness = open_test_workbench(cx);
    let pages = [
        SettingsPage::Agent,
        SettingsPage::Mcp,
        SettingsPage::Relay,
        SettingsPage::General,
        SettingsPage::RemoteHosts,
        SettingsPage::About,
    ];

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![
            sample_dut("dut-a", "Board Alpha"),
            sample_dut("dut-b", "Board Beta"),
        ];
        cx.notify();
    });

    let mut prev_frames = harness.frames.load(std::sync::atomic::Ordering::Relaxed);
    for _ in 0..25 {
        let action = rng.random_range(0..7);
        match action {
            0 => {
                cx.update_window(harness.window.into(), |_, window, cx| {
                    window.click("tb-menu", cx);
                })
                .expect("toggle workspace menu");
            }
            1 => {
                let page = pages[rng.random_range(0..pages.len())];
                harness.workbench.update(cx, |wb, cx| {
                    wb.open_settings_page(page);
                    cx.notify();
                });
            }
            2 => {
                cx.update_window(harness.window.into(), |_, window, cx| {
                    window.press("ctrl-shift-k", cx);
                })
                .expect("toggle host switcher");
            }
            3 => {
                let dut = if rng.random_bool(0.5) {
                    "dut-a"
                } else {
                    "dut-b"
                };
                harness.workbench.update(cx, |wb, cx| {
                    wb.open_dut_tab(dut, false);
                    cx.notify();
                });
            }
            4 => {
                cx.update_window(harness.window.into(), |_, window, cx| {
                    window.press("escape", cx);
                })
                .expect("dispatch escape");
            }
            5 => {
                harness.workbench.update(cx, |wb, cx| {
                    wb.close_settings();
                    cx.notify();
                });
            }
            _ => {
                cx.update_window(harness.window.into(), |_, window, cx| {
                    window.click("tb-plus", cx);
                })
                .expect("open new connection view");
            }
        }

        cx.update_window(harness.window.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .expect("render frame after randomized step");

        let now_frames = harness.frames.load(std::sync::atomic::Ordering::Relaxed);
        assert!(now_frames > prev_frames, "frame counter must advance");
        prev_frames = now_frames;

        harness.workbench.read_with(cx, |wb, _| {
            if let Some(active) = wb.active_tab_dut.as_ref() {
                assert!(
                    wb.open_tabs.contains(active),
                    "active_tab_dut {active} must remain inside open_tabs"
                );
            }
            assert!(
                !(wb.settings_overlay.is_some() && wb.switcher.open),
                "settings overlay and host switcher must never be open together"
            );
        });
    }
}

#[gpui_kit::test]
fn terminal_tab_keeps_focus_instead_of_cycling_controls(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        let focus = harness.workbench.read(cx).focus.clone();
        window.focus(&focus, cx);
        window.render_frame(cx);
        assert!(harness.workbench.read(cx).focus.is_focused(window));

        window.press("tab", cx);
        window.render_frame(cx);
        assert!(
            harness.workbench.read(cx).focus.is_focused(window),
            "Tab inside active terminal must stay in terminal instead of cycling UI focus"
        );

        window.press("shift-tab", cx);
        window.render_frame(cx);
        assert!(
            harness.workbench.read(cx).focus.is_focused(window),
            "Shift+Tab inside active terminal must stay in terminal instead of cycling UI focus"
        );
    })
    .expect("test terminal Tab focus retention");

    harness.workbench.update(cx, |wb, cx| {
        wb.open_settings_page(SettingsPage::General);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.press("tab", cx);
        window.render_frame(cx);
        assert!(
            !harness.workbench.read(cx).focus.is_focused(window),
            "Tab inside settings overlay should allow normal focus navigation"
        );
    })
    .expect("test settings overlay Tab navigation");
}

#[gpui_kit::test]
fn float_window_opens_without_reentrant_borrow_and_syncs_palette(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    let (float_entity, float_window_handle) = harness.workbench.update(cx, |wb, cx| {
        wb.open_float_window(cx);
        let float_entity = wb
            .frame_pump
            .float_handle()
            .and_then(|weak| weak.upgrade())
            .expect("float monitor entity should be registered");
        let float_window = wb
            .float_window
            .as_ref()
            .map(|f| f.handle)
            .expect("float window handle should be tracked");
        (float_entity, float_window)
    });

    let initial_palette = float_entity.read_with(cx, |monitor, _| monitor.palette());
    assert!(
        std::ptr::eq(initial_palette, ThemeMode::default().palette()),
        "float monitor should initialize with default theme palette"
    );

    harness.workbench.update(cx, |wb, cx| {
        wb.theme_mode = ThemeMode::GitHubLight;
        wb.sync_brand_theme(cx);
    });

    let updated_palette = float_entity.read_with(cx, |monitor, _| monitor.palette());
    assert!(
        std::ptr::eq(updated_palette, ThemeMode::GitHubLight.palette()),
        "float monitor palette should update when sync_brand_theme runs"
    );

    cx.update_window(float_window_handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render float monitor frame with updated palette");

    harness.workbench.update(cx, |wb, cx| {
        wb.close_float_window(cx);
        assert!(wb.float_window.is_none());
        wb.theme_mode = ThemeMode::Nord;
        wb.sync_brand_theme(cx);
        assert!(wb.float_window.is_none());
    });
}

#[gpui_kit::test]
fn connection_boot_learning_panel_reflects_pending_state_and_never_blocks_ui(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        let mut dut = sample_dut("dut-a", "Board Alpha");
        dut.serial.split_logs = true;
        wb.duts = vec![dut];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.conn
            .collapsed_panels
            .entry("dut-a".to_owned())
            .or_default()
            .extend([
                "serialBinding",
                "mcpServiceTitle",
                "usbDebug",
                "relay",
                "flashTitle",
                "agentSessionTitle",
                "sessionHeartbeat",
            ]);
        wb.toggle_connection_dock(cx);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        if !window.find("boot-learning-start").visible() {
            window.scroll(
                "serialBinding",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-300.))),
                cx,
            );
        }
        let btn = window.find("boot-learning-start");
        assert!(btn.visible());
        assert_eq!(btn.label(), Some(crate::i18n::label("bootLearningStart")));
        // Offline button is disabled and must not open the confirmation dialog.
        window.click("boot-learning-start", cx);
        assert!(!window.has_active_dialog(cx));
    })
    .expect("render split-log boot learning controls");

    harness.workbench.update(cx, |wb, cx| {
        wb.form.pending_boot_learn = Some("dut-a".to_owned());
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        let btn = window.find("boot-learning-start");
        assert!(btn.visible());
        assert_eq!(btn.label(), Some(crate::i18n::label("bootLearningRunning")));
        window.click("boot-learning-start", cx);
        assert!(!window.has_active_dialog(cx));
    })
    .expect("verify pending_boot_learn shows running label and disables button");

    harness.workbench.update(cx, |wb, cx| {
        wb.form.pending_boot_learn = None;
        wb.start_boot_learning("dut-a".to_owned(), 95, cx);
        assert!(wb.form.pending_boot_learn.is_none());
        let toast = wb.status_toast.as_deref().unwrap_or_default();
        assert_ne!(toast, "");
    });
}
