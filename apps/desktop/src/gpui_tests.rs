//! White-box GPUI tests covering `Workbench` tabs, terminal find, relay safety,
//! and randomized UI navigation invariants.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use duthub_core::alerts::{AlertItem, AlertLevel, AlertSource, AlertText};
use duthub_core::heartbeat::HeartbeatConfig;
use duthub_core::ipc::{GarbledStats, ScreenRow, ScreenSnapshot};
use duthub_core::model::{
    AdbConfig, DutA2aConfig, DutConfig, DutMediaConfig, FlashConfig, HidConfig, McpConfig,
    OpenOcdConfig, RelayConfig, SerialConfig,
};
use gpui_kit::base::Root;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{AppContext as _, Entity, Point, TestAppContext, WindowHandle, px, size};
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
            disable_log_persistence: false,
            reference_log: None,
            reference_similarity: None,
            split_logs: false,
            highlight_agent_commands: true,
            garble_guard: true,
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
fn closing_and_reopening_dut_tab_resets_terminal_buffer_and_scroll(cx: &mut TestAppContext) {
    use duthub_core::ipc::ChunkStyle;

    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        let mut buf = TerminalBuffer::new();
        buf.push_chunk(10, "p\r\nrintenv\r\n", ChunkStyle::Normal);
        buf.update_snapshot(
            12,
            ScreenSnapshot {
                rows: (0..40)
                    .map(|i| ScreenRow {
                        text: format!("old-line-{i}"),
                        fg: None,
                        bg: None,
                        wrapped: false,
                    })
                    .collect(),
                cursor_row: Some(39),
                cursor_char: Some(0),
                cursor_style: None,
                application_cursor: false,
                bracketed_paste: false,
                garbled: GarbledStats::default(),
                baud_override: None,
            },
        );
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        wb.terminal_scroll
            .0
            .borrow()
            .base_handle
            .set_offset(Point::new(px(0.), px(-240.)));
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("tab-close-dut-a", cx);
    })
    .expect("close dut-a tab");

    harness.workbench.read_with(cx, |wb, _| {
        let buf = wb.terminals.get("dut-a").expect("buffer entry retained");
        assert!(buf.snapshot.is_none());
        assert_eq!(buf.chunks, [] as [duthub_proto::dto::SerialChunkDto; 0]);
        assert!(!buf.has_screen_output);
        assert_eq!(buf.min_seq, 12);
        assert_eq!(
            wb.terminal_scroll.0.borrow().base_handle.offset(),
            Point::default()
        );
    });

    harness.workbench.update(cx, |wb, cx| {
        wb.open_dut_tab("dut-a", false);
        let buf = wb.terminals.get_mut("dut-a").expect("buffer exists");
        // Stale events from the closed session must be fenced.
        buf.push_chunk(11, "stale-old-chunk", ChunkStyle::Dim);
        buf.update_snapshot(
            12,
            ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "stale-old-row".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                }],
                ..ScreenSnapshot::default()
            },
        );
        buf.push_chunk(13, "Connecting to COM4 @ 115200...", ChunkStyle::Dim);
        buf.push_chunk(14, "Connected.", ChunkStyle::Dim);
        // Empty resize snapshot right after reopen must not resurrect stale data.
        buf.update_snapshot(15, ScreenSnapshot::default());
        assert_eq!(buf.list_item_count(), 2);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("terminal-viewport").visible());
    })
    .expect("render reopened terminal viewport");

    harness.workbench.update(cx, |wb, cx| {
        let buf = wb.terminals.get_mut("dut-a").expect("buffer exists");
        buf.update_snapshot(
            16,
            ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "fresh-prompt# ".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                }],
                ..ScreenSnapshot::default()
            },
        );
        buf.reset_display();
        assert_eq!(buf.list_item_count(), 0);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render reset terminal viewport");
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
                    wrapped: false,
                },
                ScreenRow {
                    text: "ready: login prompt".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                },
            ],
            cursor_row: Some(1),
            cursor_char: Some(0),
            cursor_style: None,
            application_cursor: false,
            bracketed_paste: false,
            garbled: GarbledStats::default(),
            baud_override: None,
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
        SettingsPage::Serial,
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

    harness.workbench.update(cx, |wb, cx| {
        wb.frame_pump
            .set_placement(crate::capture_ui::MonitorPlacement::Floating);
        wb.open_float_window(cx);
    });
    cx.run_until_parked();

    let (float_entity, float_window_handle) = harness.workbench.update(cx, |wb, _| {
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
fn alert_dialog_opens_while_settings_overlay_is_active(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.open_settings_page(SettingsPage::Mcp);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-overlay-root").visible());
        assert!(!window.has_active_dialog(cx));
    })
    .expect("open settings overlay before alert arrives");

    harness.workbench.update(cx, |wb, cx| {
        wb.alerts.push(AlertItem {
            id: 42,
            text: AlertText::raw("Serial Disconnected", "Port COM3 disconnected unexpectedly"),
            source: AlertSource::Serial,
            level: AlertLevel::Warning,
            at: 1,
            dut_id: "dut-a".to_owned(),
            repeat: 0,
        });
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-overlay-root").visible());
        assert!(
            window.has_active_dialog(cx),
            "notify alert dialog should appear without closing Settings"
        );
        assert!(window.find("alert-ack").visible());
        assert!(window.find("alert-suppress").visible());
        window.click("alert-suppress", cx);
    })
    .expect("verify alert dialog renders above Settings and can be dismissed");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("settings-overlay-root").visible());
        assert!(!window.has_active_dialog(cx));
    })
    .expect("verify Settings remains open after acknowledging alert");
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
        // Header exposes editable DUT name outside the serial panel.
        assert!(window.find("dut-name").visible());
        assert!(window.try_find("opt-serial-garble-guard").is_none());
        assert!(window.find("opt-disable-serial-log-disk").visible());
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
        // Without power/reset relay or live session, button is disabled and must not open dialog.
        window.click("boot-learning-start", cx);
        assert!(!window.has_active_dialog(cx));
    })
    .expect("render split-log boot learning controls");

    harness.workbench.update(cx, |wb, cx| {
        if let Some(dut) = wb.duts.iter_mut().find(|d| d.id == "dut-a") {
            dut.relay = RelayConfig::UsbBoard {
                board_id: "board-1".to_owned(),
                channels: duthub_core::model::RelayChannels {
                    power: Some(4),
                    ..duthub_core::model::RelayChannels::default()
                },
            };
        }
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

#[gpui_kit::test]
fn connection_mcp_panel_hides_port_endpoint_and_token_rows_and_regenerates_port(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings
            .agent_access
            .listeners
            .push(duthub_core::agent_access::AgentListener {
                id: "listener-dut-a".to_owned(),
                port: 8799,
                dut_id: Some("dut-a".to_owned()),
            });
        wb.conn.dut_mcp_export_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::ExportedClientConfigDto {
                server_name: "duthub-dut-a".to_owned(),
                url: "http://127.0.0.1:8799/mcp".to_owned(),
                config_json: "{}".to_owned(),
                token: "dth-test-token-value".to_owned(),
            },
        );
        wb.conn
            .collapsed_panels
            .entry("dut-a".to_owned())
            .or_default()
            .insert("serialBinding");
        wb.toggle_connection_dock(cx);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        for removed in [
            "dut-mcp-port",
            "dut-mcp-random-port",
            "dut-mcp-save-port",
            "dut-mcp-copy-endpoint",
            "dut-mcp-copy-token",
        ] {
            assert!(
                window.try_find(removed).is_none(),
                "expected {removed} to be hidden"
            );
        }
        assert!(window.find("dut-mcp-loopback-toggle").visible());
        let regen_port_btn = window.find("dut-mcp-regen-port");
        assert!(regen_port_btn.visible());
        assert_eq!(regen_port_btn.label(), Some(crate::i18n::label("mcpPort")));
        assert!(window.find("dut-mcp-regen-token").visible());
        assert!(window.find("dut-mcp-config-toggle").visible());

        window.click("dut-mcp-config-toggle", cx);
    })
    .expect("verify simplified MCP panel controls and open .mcp.json");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dut-mcp-config").visible());
    })
    .expect("verify .mcp.json config block expands");

    harness.workbench.update(cx, |wb, cx| {
        let (next, new_port) = wb
            .next_settings_with_regenerated_dut_mcp_port("dut-a")
            .expect("pick a free replacement MCP port");
        assert_ne!(new_port, 8799);
        assert_eq!(
            next.agent_access
                .listener_for_dut("dut-a")
                .map(|listener| listener.port),
            Some(new_port)
        );
        wb.settings = next;
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dut-mcp-config").visible());
    })
    .expect("verify .mcp.json config block stays visible after port update");
}

#[gpui_kit::test]
fn connection_header_dut_name_stays_visible_when_serial_collapsed_and_edits_name(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.conn
            .collapsed_panels
            .entry("dut-a".to_owned())
            .or_default()
            .insert("serialBinding");
        wb.toggle_connection_dock(cx);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        // Header DUT name input stays visible even when serialBinding is collapsed.
        assert!(window.find("dut-name").visible());

        window.click("dut-name", cx);
        window.render_frame(cx);
        window.press("ctrl-a", cx);
        window.input("YR3588-Renamed", cx);
        window.render_frame(cx);
    })
    .expect("edit dut-name in connection header");

    harness.workbench.update(cx, |wb, _cx| {
        let draft = wb.selected_dut_view().expect("selected dut draft");
        assert_eq!(draft.name, "YR3588-Renamed");
        assert!(wb.conn.dirty);
        // Saved DUT list remains untouched until the user explicitly saves.
        assert_eq!(wb.duts[0].name, "Board Alpha");
    });
}

#[gpui_kit::test]
fn serial_settings_panels_render_and_wire_cursor_hide_and_copy_flash(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.settings.serial.selection_foreground = Some("#112233".into());
        wb.settings.serial.selection_background = Some("#44556680".into());
        wb.smooth_scroll_main.active = true;
        wb.wheel_autoscroll = Some(crate::terminal_panel::WheelAutoscroll {
            target: crate::terminal_panel::WheelScrollTarget::MainTerminal,
            dut_id: "dut-a".to_owned(),
            origin: Point::new(px(100.), px(100.)),
            current: Point::new(px(100.), px(120.)),
            scrolling: true,
            sticky: true,
            generation: 1,
        });
        wb.open_settings_page(SettingsPage::Serial);
        assert!(wb.wheel_autoscroll.is_none());
        assert!(!wb.smooth_scroll_main.active);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        for id in [
            "serial-cursor-force-style",
            "serial-cursor-blink",
            "serial-cursor-rounded",
            "serial-hide-mouse-typing",
            "terminal-copy-on-select",
            "terminal-copy-animation",
            "terminal-paste-right-click",
            "terminal-paste-middle-click",
            "terminal-paste-trim-whitespace",
            "selection-colors-preview",
            "serial-smooth-scrolling",
            "serial-scroll-wheel-click",
            "serial-ctrl-scroll-font-size",
        ] {
            let mut steps = 0;
            while !window.find(id).visible() && steps < 20 {
                window.scroll(
                    "settings-scroll-body",
                    gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-220.))),
                    cx,
                );
                window.render_frame(cx);
                steps += 1;
            }
            assert!(
                window.find(id).visible(),
                "expected serial settings control {id} to be visible after scrolling"
            );
        }
        assert_eq!(cx.cursor_hide_mode(), gpui_kit::CursorHideMode::OnTyping);
    })
    .expect("render serial settings panels");

    harness.workbench.update(cx, |wb, cx| {
        wb.settings.serial.hide_mouse_while_typing = false;
        wb.sync_cursor_hide_mode(cx);
        assert_eq!(cx.cursor_hide_mode(), gpui_kit::CursorHideMode::Never);

        let colors = crate::terminal_view::resolve_selection_colors(
            &wb.settings.serial,
            wb.palette(),
            wb.theme_mode,
        );
        assert_eq!(colors.fg, crate::theme::parse_hex_color("#112233"));
        assert_eq!(
            colors.bg,
            crate::theme::parse_hex_color("#44556680").unwrap()
        );

        wb.settings.serial.selection_foreground = None;
        wb.settings.serial.selection_background = None;
        let theme_colors = crate::terminal_view::resolve_selection_colors(
            &wb.settings.serial,
            wb.palette(),
            wb.theme_mode,
        );
        assert_eq!(theme_colors.fg, None);
        assert_eq!(
            theme_colors.bg,
            crate::terminal_view::terminal_selection_bg(wb.palette(), wb.theme_mode)
        );

        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "hello world".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                }],
                ..ScreenSnapshot::default()
            },
        );
        let mut sel = crate::terminal_selection::TerminalSelection::start_char(
            crate::terminal_selection::TextPoint { row: 0, col: 0 },
        );
        sel.update(
            crate::terminal_selection::TextPoint { row: 0, col: 5 },
            "hello world",
        );
        sel.dragging = false;
        buf.selection = Some(sel);
        wb.terminals.insert("dut-a".to_owned(), buf);

        wb.settings.serial.play_animation_on_copy = true;
        assert!(wb.copy_terminal_selection("dut-a", true, cx));
        assert!(wb.terminals["dut-a"].selection.is_none());
        assert!(wb.terminals["dut-a"].copy_flash.is_some());

        wb.terminals.get_mut("dut-a").unwrap().copy_flash = None;
        wb.terminals.get_mut("dut-a").unwrap().selection = Some(sel);
        wb.settings.serial.play_animation_on_copy = false;
        assert!(wb.copy_terminal_selection("dut-a", true, cx));
        assert!(wb.terminals["dut-a"].copy_flash.is_none());
    });
}

#[gpui_kit::test]
fn baud_override_banner_renders_revert_button(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        let buf = wb.terminals.entry("dut-a".to_owned()).or_default();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "U-Boot 2026".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                }],
                baud_override: Some(duthub_core::ipc::BaudOverrideInfo {
                    baud: 1_500_000,
                    configured_baud: 115_200,
                    expires_at_unix_ms: duthub_core::audit::unix_ms() + 120_000,
                    holder: Some("agent-1".into()),
                    reason: Some("uboot 1.5M".into()),
                }),
                ..ScreenSnapshot::default()
            },
        );
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("baud-override-revert").visible());
    })
    .expect("baud override banner visible");
}

#[gpui_kit::test]
fn protected_phase_suppresses_banner_and_write_toast(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "protected".to_owned(),
                holder: Some("Agent flasher".to_owned()),
                session_name: Some("flash".to_owned()),
                manual_control: false,
                occupied_secs: Some(3),
                remaining_secs: None,
                generation: 2,
                queue_len: 0,
                protected_op: Some("flash_update image/update.img".to_owned()),
                temporary: false,
            },
        );
        wb.open_dut_tab("dut-a", false);
        wb.handle_serial_write_error(
            "dut-a",
            "DUT is protected while flash_update is in progress",
            cx,
        );
        assert!(
            wb.status_toast.is_none(),
            "Protected write rejection must stay silent"
        );
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("terminal-protected-banner").is_none(),
            "Protected flashing banner must not render"
        );
    })
    .expect("verify protected phase stays silent");
}

#[gpui_kit::test]
fn busy_serial_write_error_surfaces_toast(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.handle_serial_write_error("dut-a", "Busy: DUT is held by Agent alpha", cx);
        let toast = wb
            .status_toast
            .as_deref()
            .expect("Busy write rejection must set status toast");
        assert!(toast.contains("Agent alpha"), "{toast}");
    });
}

#[gpui_kit::test]
fn connection_flash_panel_buttons_follow_preset_commands(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        let mut dut = sample_dut("dut-a", "Board Alpha");
        dut.flash.preset_id = Some("preset-list-only".to_owned());
        dut.flash.executable = "custom_flash".to_owned();
        wb.duts = vec![dut.clone()];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.flash_tools = vec![duthub_core::model::FlashToolPreset {
            id: "preset-list-only".to_owned(),
            name: "custom_flash".to_owned(),
            executable: "custom_flash".to_owned(),
            test_args: String::new(),
            list_args: "ls".to_owned(),
            reboot_args: String::new(),
            flash_args: "write {image}".to_owned(),
            target_select_args: "-s {target}".to_owned(),
            list_parser: duthub_core::model::FlashListParser::default(),
            no_device_markers: Vec::new(),
        }];
        wb.conn.open = true;
        wb.conn.editing_dut = Some(dut);
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("flash-list-btn").is_some());
        assert!(window.try_find("flash-test-btn").is_none());
        assert!(window.try_find("flash-reboot-btn").is_none());
    })
    .expect("verify flash panel buttons match preset config");
}

#[gpui_kit::test]
fn connection_lease_action_hides_takeover_and_temporary_release(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    let dut = sample_dut("dut-a", "Board Alpha");

    // 1) Agent holds lease: no takeover button shown.
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![dut.clone()];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.conn.open = true;
        wb.conn.editing_dut = Some(dut.clone());
        wb.manual_control = false;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("Agent alpha".to_owned()),
                session_name: Some("alpha".to_owned()),
                manual_control: false,
                occupied_secs: Some(5),
                remaining_secs: Some(115),
                generation: 1,
                queue_len: 0,
                protected_op: None,
                temporary: false,
            },
        );
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("connection-lease-action").is_none(),
            "connection footer must not render a stealth takeover button for Agent leases"
        );
    })
    .expect("verify no takeover button when Agent holds lease");

    // 2) Temporary GUI lease: no release button shown.
    harness.workbench.update(cx, |wb, cx| {
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: false,
                occupied_secs: Some(1),
                remaining_secs: Some(119),
                generation: 2,
                queue_len: 0,
                protected_op: None,
                temporary: true,
            },
        );
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("connection-lease-action").is_none(),
            "connection footer must not render release button for temporary GUI leases"
        );
    })
    .expect("verify no release button for temporary GUI lease");

    // 3) Manual control active: shows leaseActionReleaseManual.
    harness.workbench.update(cx, |wb, cx| {
        wb.manual_control = true;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: true,
                occupied_secs: Some(3),
                remaining_secs: None,
                generation: 3,
                queue_len: 0,
                protected_op: None,
                temporary: false,
            },
        );
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        let action = window.find("connection-lease-action");
        assert!(action.visible());
        assert_eq!(
            action.label(),
            Some(crate::i18n::label("leaseActionReleaseManual"))
        );
    })
    .expect("verify release manual control button");

    // 4) Persistent non-temporary GUI lease without manual control: shows leaseActionRelease.
    harness.workbench.update(cx, |wb, cx| {
        wb.manual_control = false;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: false,
                occupied_secs: Some(4),
                remaining_secs: Some(116),
                generation: 4,
                queue_len: 0,
                protected_op: None,
                temporary: false,
            },
        );
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        let action = window.find("connection-lease-action");
        assert!(action.visible());
        assert_eq!(
            action.label(),
            Some(crate::i18n::label("leaseActionRelease"))
        );
    })
    .expect("verify release persistent GUI lease button");
}

#[gpui_kit::test]
fn agent_notice_dialog_shows_release_actions_only_for_non_temporary_holds(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    let agent_notice = |id: u64| AlertItem {
        id,
        text: AlertText::raw("Agent notice", "Agent blocked by operator control"),
        source: AlertSource::AgentNotice,
        level: AlertLevel::Info,
        at: id,
        dut_id: "dut-a".to_owned(),
        repeat: 0,
    };

    // 1) Manual control active: shows alert-release-manual.
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.manual_control = true;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: true,
                occupied_secs: Some(2),
                remaining_secs: None,
                generation: 1,
                queue_len: 0,
                protected_op: None,
                temporary: false,
            },
        );
        wb.alerts.push(agent_notice(101));
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.has_active_dialog(cx));
        assert!(window.find("alert-release-manual").visible());
        assert!(window.try_find("alert-release-gui").is_none());
        assert!(window.find("alert-ack").visible());
        window.close_dialog(cx);
    })
    .expect("verify AgentNotice shows release manual button");

    // 2) Persistent non-temporary GUI lease (manual control off): shows alert-release-gui.
    harness.workbench.update(cx, |wb, cx| {
        wb.alerts.clear();
        wb.active_alert_dialog = None;
        wb.manual_control = false;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: false,
                occupied_secs: Some(3),
                remaining_secs: Some(117),
                generation: 2,
                queue_len: 0,
                protected_op: None,
                temporary: false,
            },
        );
        wb.alerts.push(agent_notice(102));
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.has_active_dialog(cx));
        assert!(window.try_find("alert-release-manual").is_none());
        assert!(window.find("alert-release-gui").visible());
        assert!(window.find("alert-ack").visible());
        window.close_dialog(cx);
    })
    .expect("verify AgentNotice shows release GUI button");

    // 3) Temporary GUI lease (manual control off): shows neither release button.
    harness.workbench.update(cx, |wb, cx| {
        wb.alerts.clear();
        wb.active_alert_dialog = None;
        wb.manual_control = false;
        wb.conn.lease_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::LeaseStatusDto {
                dut_id: "dut-a".to_owned(),
                phase: "held".to_owned(),
                holder: Some("GUI（人类在场）".to_owned()),
                session_name: None,
                manual_control: false,
                occupied_secs: Some(1),
                remaining_secs: Some(119),
                generation: 3,
                queue_len: 0,
                protected_op: None,
                temporary: true,
            },
        );
        wb.alerts.push(agent_notice(103));
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.has_active_dialog(cx));
        assert!(window.try_find("alert-release-manual").is_none());
        assert!(window.try_find("alert-release-gui").is_none());
        assert!(window.find("alert-ack").visible());
    })
    .expect("verify AgentNotice hides release buttons for temporary GUI lease");
}
