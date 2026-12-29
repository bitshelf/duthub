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
use gpui_kit::test::{TestEventExt as _, TestWindowExt};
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
        domain_id: None,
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
fn titlebar_plus_navigates_to_home_preserving_open_tabs(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-home-nav", "Nav Board")];
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("home-card-dut-home-nav", cx);
        assert!(window.find("tab-dut-home-nav").visible());
        assert!(window.find("terminal-viewport").visible());
        assert!(window.try_find("home-create-conn").is_none());

        // Clicking '+' returns to Home while keeping the open DUT tab alive.
        window.click("tb-plus", cx);
        assert!(window.find("home-create-conn").visible());
        assert!(window.try_find("conn-close-create").is_none());
        assert!(window.find("tab-dut-home-nav").visible());

        // Repeated clicks on '+' keep Home visible and allow creating connections repeatedly.
        window.click("tb-plus", cx);
        assert!(window.find("tb-plus").visible());
        assert!(window.find("home-create-conn").visible());

        window.click("home-create-conn", cx);
        assert!(window.find("conn-close-create").visible());

        window.click("tb-plus", cx);
        assert!(window.try_find("conn-close-create").is_none());
        assert!(window.find("home-create-conn").visible());

        window.click("home-create-conn", cx);
        assert!(window.find("conn-close-create").visible());
    })
    .expect("navigate to home repeatedly via titlebar plus while preserving tabs");

    assert_eq!(
        harness
            .workbench
            .read_with(cx, |wb, _| wb.open_tabs.clone()),
        vec!["dut-home-nav".to_owned()]
    );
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
                        agent_span: None,
                    })
                    .collect(),
                cursor_row: Some(39),
                cursor_char: Some(0),
                cursor_style: None,
                application_cursor: false,
                bracketed_paste: false,
                garbled: GarbledStats::default(),
                baud_override: None,
                terminal_context: None,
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
                    agent_span: None,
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
                    agent_span: None,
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
fn opening_session_on_active_tab_clears_cached_term_grid(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![
            sample_dut("dut-a", "Board Alpha"),
            sample_dut("dut-b", "Board Beta"),
        ];
        wb.open_dut_tab("dut-a", false);
        wb.term_grid = Some((173, 42));
        wb.smooth_scroll_main.target_y = -48.0;
        wb.smooth_scroll_main.active = true;
        // Reopening a background tab must preserve the active tab's cached grid and scroll state.
        wb.apply_opened_session("dut-b", 10);
        assert_eq!(wb.term_grid, Some((173, 42)));
        assert_eq!(wb.smooth_scroll_main.target_y, -48.0);
        assert!(wb.smooth_scroll_main.active);
        // Reopening the active tab must clear term_grid and reset scroll so the next render resizes the new VT.
        wb.apply_opened_session("dut-a", 20);
        assert_eq!(wb.term_grid, None);
        assert_eq!(wb.smooth_scroll_main.target_y, 0.0);
        assert!(!wb.smooth_scroll_main.active);
        assert_eq!(wb.terminals.get("dut-a").expect("dut-a buffer").min_seq, 20);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render viewport after session reopen");
}

#[gpui_kit::test]
fn osc_context_bar_visibility_follows_terminal_context(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        let mut buf = TerminalBuffer::new();
        buf.seq = 1;
        buf.snapshot = Some(Arc::new(ScreenSnapshot {
            rows: vec![ScreenRow {
                text: "root@rk3588:~# ".to_owned(),
                fg: None,
                bg: None,
                wrapped: false,
                agent_span: None,
            }],
            terminal_context: None,
            ..ScreenSnapshot::default()
        }));
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("terminal-osc-context-bar").is_none(),
            "OSC context bar must stay hidden when terminal_context is None"
        );
    })
    .expect("render without OSC context");

    harness.workbench.update(cx, |wb, cx| {
        if let Some(buf) = wb.terminals.get_mut("dut-a") {
            buf.snapshot = Some(Arc::new(ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "root@debian13:~# ".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                    agent_span: None,
                }],
                terminal_context: Some(Box::new(
                    duthub_core::ipc::TerminalContextSnapshot::default(),
                )),
                ..ScreenSnapshot::default()
            }));
        }
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("terminal-osc-context-bar").is_none(),
            "OSC context bar must stay hidden when terminal_context has no fields"
        );
    })
    .expect("render with empty OSC context");

    harness.workbench.update(cx, |wb, cx| {
        if let Some(buf) = wb.terminals.get_mut("dut-a") {
            buf.snapshot = Some(Arc::new(ScreenSnapshot {
                rows: vec![ScreenRow {
                    text: "root@debian13:~# ".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                    agent_span: None,
                }],
                terminal_context: Some(Box::new(duthub_core::ipc::TerminalContextSnapshot {
                    kind: Some("shell".into()),
                    user: Some("root".into()),
                    hostname: Some("debian13".into()),
                    cwd: Some("/etc".into()),
                    depth: 1,
                    ..duthub_core::ipc::TerminalContextSnapshot::default()
                })),
                ..ScreenSnapshot::default()
            }));
        }
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.find("terminal-osc-context-bar").visible(),
            "OSC context bar must appear when terminal_context has breadcrumb chips"
        );
    })
    .expect("render with populated OSC context");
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
                    agent_span: None,
                },
                ScreenRow {
                    text: "ready: login prompt".to_owned(),
                    fg: None,
                    bg: None,
                    wrapped: false,
                    agent_span: None,
                },
            ],
            cursor_row: Some(1),
            cursor_char: Some(0),
            cursor_style: None,
            application_cursor: false,
            bracketed_paste: false,
            garbled: GarbledStats::default(),
            baud_override: None,
            terminal_context: None,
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
                .expect("navigate to home via titlebar plus");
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
        assert!(window.find("opt-save-serial-logs").visible());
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
                scope: duthub_core::agent_access::EndpointScope::dut("dut-a"),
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
                    agent_span: None,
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
                    agent_span: None,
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
        dut.flash.preset_id = Some("preset-upgrade_tool".to_owned());
        dut.flash.executable = "upgrade_tool".to_owned();
        wb.duts = vec![dut.clone()];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.flash_tools = vec![duthub_core::model::FlashToolPreset {
            id: "preset-upgrade_tool".to_owned(),
            name: "upgrade_tool".to_owned(),
            driver: duthub_core::model::FlashDriverKind::RockchipUpgradeTool,
            executable: "upgrade_tool".to_owned(),
        }];
        wb.conn.open = true;
        wb.conn.editing_dut = Some(dut);
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("flash-list-btn").is_some());
        assert!(window.try_find("flash-test-btn").is_some());
        assert!(window.try_find("flash-reboot-btn").is_none());
    })
    .expect("verify flash panel follows Settings preset without reboot button");

    harness.workbench.update(cx, |wb, cx| {
        wb.settings.flash_tools.clear();
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("flash-list-btn").is_none());
        assert!(window.try_find("flash-test-btn").is_none());
        assert!(window.try_find("flash-reboot-btn").is_none());
    })
    .expect("verify flash panel hides buttons when preset is absent from Settings");

    // Empty executable hides action buttons even when a preset matches by ID.
    harness.workbench.update(cx, |wb, cx| {
        wb.settings.flash_tools = vec![duthub_core::model::FlashToolPreset {
            id: "preset-upgrade_tool".to_owned(),
            name: "upgrade_tool".to_owned(),
            driver: duthub_core::model::FlashDriverKind::RockchipUpgradeTool,
            executable: "   ".to_owned(),
        }];
        wb.conn.flash_output = "stale output from dut-a".to_owned();
        wb.duts.push(sample_dut("dut-b", "Board Beta"));
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("flash-list-btn").is_none());
        assert!(window.try_find("flash-test-btn").is_none());
    })
    .expect("verify flash panel hides buttons when executable is blank");

    // Switching DUT in Connection Management clears stale flash_output.
    harness.workbench.update(cx, |wb, cx| {
        wb.select_connection(1, cx);
        assert_eq!(wb.conn.flash_output, "");
    });
}

#[gpui_kit::test]
fn settings_flash_tools_master_detail_renders(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    let mut bound_dut = sample_dut("dut-a", "Board Alpha");
    bound_dut.flash.preset_id = Some("preset-upgrade_tool".to_owned());
    harness.workbench.update(cx, |wb, cx| {
        wb.duts_file.duts = vec![bound_dut.clone()];
        wb.settings.flash_tools =
            vec![duthub_core::model::FlashToolPreset::builtin_rockchip_upgrade_tool()];
        wb.open_settings_page(SettingsPage::Flash);
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("flash-preset-row-0").is_some());
        assert!(window.try_find("flash-preset-add").is_some());
        assert!(window.try_find("flash-preset-driver-btn").is_some());
        assert!(window.try_find("flash-preset-probe-btn").is_some());
        assert!(window.try_find("flash-preset-list-btn").is_some());
        assert!(window.try_find("flash-preset-save").is_some());
        assert!(window.try_find("flash-preset-revert").is_some());
        assert!(window.try_find("flash-preset-delete").is_some());
    })
    .expect("verify Settings -> Flashing Tool Master-Detail controls render");

    // Dirty draft edit, empty-name validation, stale-draft ID guard, and failed-save preservation.
    harness.workbench.update(cx, |wb, cx| {
        wb.conn_input_set(crate::inputs::In::FlashPresetName, "custom_rk".to_owned());
        assert_eq!(
            wb.settings_ui
                .flash_preset_draft
                .as_ref()
                .map(|d| d.name.as_str()),
            Some("custom_rk")
        );
        // Empty name fails validation without dropping draft.
        wb.conn_input_set(crate::inputs::In::FlashPresetName, "  ".to_owned());
        wb.save_active_flash_preset();
        assert!(wb.settings_ui.flash_preset_draft.is_some());
        assert_eq!(
            wb.status_toast.as_deref(),
            Some(crate::i18n::label("flashToolIncomplete"))
        );
        // Stale draft with mismatched ID is replaced cleanly on edit.
        wb.settings_ui.flash_preset_draft = Some(duthub_core::model::FlashToolPreset {
            id: "stale-id".to_owned(),
            name: "stale".to_owned(),
            driver: duthub_core::model::FlashDriverKind::RockchipUpgradeTool,
            executable: "stale".to_owned(),
        });
        wb.conn_input_set(crate::inputs::In::FlashPresetExe, "rk_new".to_owned());
        let draft = wb.settings_ui.flash_preset_draft.as_ref().unwrap();
        assert_eq!(draft.id, "preset-upgrade_tool");
        assert_eq!(draft.executable, "rk_new");
        // Failed persistence in offline test mode keeps the draft intact.
        wb.save_active_flash_preset();
        assert!(wb.settings_ui.flash_preset_draft.is_some());
        assert!(
            wb.status_toast
                .as_deref()
                .is_some_and(|msg| msg.contains("Save settings failed")),
            "unexpected toast: {:?}",
            wb.status_toast
        );
        cx.notify();
    });

    // Deleting a preset still bound by a DUT is blocked (no confirm dialog opens, toast pushed).
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("flash-preset-delete", cx);
        assert!(
            !window.has_active_dialog(cx),
            "DUT-bound preset deletion must be blocked before opening confirm dialog"
        );
    })
    .expect("click delete on DUT-bound preset");
    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(wb.settings.flash_tools.len(), 1);
    });

    // Reverting clears the draft cleanly.
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("flash-preset-revert", cx);
        window.render_frame(cx);
    })
    .expect("click revert on flash preset");
    harness.workbench.read_with(cx, |wb, _| {
        assert!(wb.settings_ui.flash_preset_draft.is_none());
    });

    // Deleting an unbound preset opens the confirm dialog.
    harness.workbench.update(cx, |wb, cx| {
        wb.duts_file.duts.clear();
        cx.notify();
    });
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("flash-preset-delete", cx);
        assert!(
            window.has_active_dialog(cx),
            "unbound preset deletion should open confirmation dialog"
        );
        window.close_dialog(cx);
    })
    .expect("click delete on unbound preset");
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

fn step_drag_frames(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App, frames: usize) {
    for _ in 0..frames {
        window.simulate_next_frame(cx);
        window.render_frame(cx);
    }
}

fn numbered_rows(range: std::ops::Range<usize>) -> Vec<ScreenRow> {
    range
        .map(|i| ScreenRow {
            text: format!("line-{i:03}: sample serial log output payload"),
            fg: None,
            bg: None,
            wrapped: false,
            agent_span: None,
        })
        .collect()
}

#[gpui_kit::test]
fn terminal_drag_selection_auto_scrolls_up_beyond_viewport_and_window_and_copies_all_rows(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.serial.copy_on_select = false;
        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: numbered_rows(0..200),
                cursor_row: Some(199),
                cursor_char: Some(0),
                ..ScreenSnapshot::default()
            },
        );
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    let (start_pos, initial_offset_y, mid_x) = cx
        .update_window(harness.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let wb = harness.workbench.read(cx);
            let (bounds, offset) = {
                let s = wb.terminal_scroll.0.borrow();
                (s.base_handle.bounds(), s.base_handle.offset())
            };
            assert!(bounds.size.height > px(0.));
            let start = Point::new(bounds.origin.x + px(140.), bounds.bottom() - px(30.));
            (start, f32::from(offset.y), bounds.origin.x + px(140.))
        })
        .expect("measure settled terminal viewport");

    let initial_top_row = cx
        .update_window(harness.window.into(), |_, window, cx| {
            window.pointer_down(start_pos, gpui_kit::MouseButton::Left, cx);
            // Drag well above the window top keeping mid-line X (Rex live-X alignment).
            window.pointer_move(
                Point::new(mid_x, px(-40.)),
                Some(gpui_kit::MouseButton::Left),
                cx,
            );
            let wb = harness.workbench.read(cx);
            let sel = wb.terminals["dut-a"].selection.expect("active selection");
            assert!(sel.dragging);
            let (start, _) = sel.normalized();
            assert!(
                start.col > 0,
                "Rex alignment keeps live X column while dragging above viewport"
            );
            let top_row_before = start.row;
            step_drag_frames(window, cx, 20);
            top_row_before
        })
        .expect("drag above window top and step frames");

    harness.workbench.read_with(cx, |wb, _| {
        let off_y = f32::from(wb.terminal_scroll.0.borrow().base_handle.offset().y);
        assert!(
            off_y > initial_offset_y + 100.0,
            "expected upward auto-scroll: initial={initial_offset_y}, after={off_y}"
        );
        let sel = wb.terminals["dut-a"].selection.expect("active selection");
        let (start, end) = sel.normalized();
        assert!(
            start.row + 5 < initial_top_row,
            "expected selection to extend well above initial screen: before={initial_top_row}, now={}",
            start.row
        );
        assert!(end.row > start.row + 15);
        assert!(wb.selection_drag_scroll.is_some());
    });

    // Move left of text margin while still above window top: column snaps to 0 per Rex.
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_move(
            Point::new(px(2.), px(-40.)),
            Some(gpui_kit::MouseButton::Left),
            cx,
        );
        window.pointer_up(
            Point::new(px(2.), px(-40.)),
            gpui_kit::MouseButton::Left,
            cx,
        );
    })
    .expect("move to left margin and release");

    harness.workbench.update(cx, |wb, cx| {
        assert!(wb.selection_drag_scroll.is_none());
        let sel = wb.terminals["dut-a"].selection.expect("finished selection");
        assert!(!sel.dragging);
        let (start, _) = sel.normalized();
        assert_eq!(start.col, 0);
        assert!(wb.copy_terminal_selection("dut-a", false, cx));
        let copied = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied multi-screen text");
        let lines: Vec<&str> = copied.lines().collect();
        assert!(
            lines.len() > 20,
            "expected multi-screen copy, got {} lines",
            lines.len()
        );
        assert!(lines[0].starts_with(&format!("line-{:03}:", start.row)));
    });
}

#[gpui_kit::test]
fn terminal_drag_selection_auto_scrolls_down_and_preserves_selection_against_live_output(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.serial.copy_on_select = false;
        wb.settings.terminal.scroll_on_output = true;
        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: numbered_rows(0..200),
                cursor_row: Some(199),
                cursor_char: Some(0),
                ..ScreenSnapshot::default()
            },
        );
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    let (start_pos, below_pos, inside_pos) = cx
        .update_window(harness.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let scroll = harness
                .workbench
                .read(cx)
                .terminal_scroll
                .0
                .borrow()
                .base_handle
                .clone();
            scroll.set_offset(Point::default());
            window.render_frame(cx);
            let bounds = scroll.bounds();
            let start = Point::new(bounds.origin.x + px(40.), bounds.origin.y + px(15.));
            let below = Point::new(bounds.origin.x + px(220.), bounds.bottom() + px(120.));
            let inside = Point::new(bounds.origin.x + px(220.), bounds.origin.y + px(100.));
            (start, below, inside)
        })
        .expect("position terminal at top");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_down(start_pos, gpui_kit::MouseButton::Left, cx);
        window.pointer_move(below_pos, Some(gpui_kit::MouseButton::Left), cx);
        step_drag_frames(window, cx, 20);
    })
    .expect("drag below viewport bottom");

    harness.workbench.read_with(cx, |wb, _| {
        let off_y = f32::from(wb.terminal_scroll.0.borrow().base_handle.offset().y);
        assert!(
            off_y < -100.0,
            "expected downward auto-scroll, got offset_y={off_y}"
        );
        assert!(wb.selection_drag_scroll.is_some());
    });

    // Moving back inside viewport stops auto-scroll immediately while keeping drag active.
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_move(inside_pos, Some(gpui_kit::MouseButton::Left), cx);
    })
    .expect("return pointer inside viewport");

    harness.workbench.read_with(cx, |wb, _| {
        assert!(wb.selection_drag_scroll.is_none());
        assert!(
            wb.terminals["dut-a"]
                .selection
                .is_some_and(|sel| sel.dragging)
        );
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_up(inside_pos, gpui_kit::MouseButton::Left, cx);
    })
    .expect("release selection");

    let expected_span = harness.workbench.read_with(cx, |wb, _| {
        wb.terminals["dut-a"].selection.unwrap().normalized()
    });

    // Live serial output arriving after release must preserve frozen tail and selection.
    harness.workbench.update(cx, |wb, cx| {
        let buf = wb.terminals.get_mut("dut-a").unwrap();
        buf.update_snapshot(
            2,
            ScreenSnapshot {
                rows: numbered_rows(50..250),
                cursor_row: Some(199),
                cursor_char: Some(0),
                ..ScreenSnapshot::default()
            },
        );
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render after live output");

    harness.workbench.update(cx, |wb, cx| {
        let sel = wb.terminals["dut-a"]
            .selection
            .expect("selection must survive live output until copied or dismissed");
        assert_eq!(sel.normalized(), expected_span);
        assert!(wb.copy_terminal_selection("dut-a", true, cx));
        assert!(wb.terminals["dut-a"].selection.is_none());
    });
}

#[gpui_kit::test]
fn terminal_drag_selection_resumes_across_prepended_history_and_shift_click_extends(
    cx: &mut TestAppContext,
) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.serial.copy_on_select = false;
        let mut buf = TerminalBuffer::new();
        buf.update_snapshot(
            1,
            ScreenSnapshot {
                rows: numbered_rows(100..200),
                cursor_row: Some(99),
                cursor_char: Some(0),
                ..ScreenSnapshot::default()
            },
        );
        wb.terminals.insert("dut-a".to_owned(), buf);
        wb.open_dut_tab("dut-a", false);
        cx.notify();
    });

    let (start_pos, above_pos, row_height) = cx
        .update_window(harness.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let scroll = harness
                .workbench
                .read(cx)
                .terminal_scroll
                .0
                .borrow()
                .base_handle
                .clone();
            scroll.set_offset(Point::default());
            window.render_frame(cx);
            let bounds = scroll.bounds();
            let (_, font_size, _) = harness.workbench.read(cx).terminal_font_metrics(window);
            let row_h = crate::terminal_view::terminal_row_height(font_size, window);
            (
                Point::new(bounds.origin.x + px(40.), bounds.origin.y + px(80.)),
                Point::new(bounds.origin.x + px(40.), px(-40.)),
                row_h,
            )
        })
        .expect("position terminal at top of frozen tail");

    // Drag upward at row 0 so SelectionDragScroll reaches the top and pauses.
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_down(start_pos, gpui_kit::MouseButton::Left, cx);
        window.pointer_move(above_pos, Some(gpui_kit::MouseButton::Left), cx);
        step_drag_frames(window, cx, 10);
    })
    .expect("pause drag scroll at top of tail");

    let (offset_before, sel_before) = harness.workbench.read_with(cx, |wb, _| {
        let state = wb
            .selection_drag_scroll
            .as_ref()
            .expect("drag scroll state");
        assert!(!state.scheduled, "expected loop paused at top boundary");
        (
            f32::from(wb.terminal_scroll.0.borrow().base_handle.offset().y),
            wb.terminals["dut-a"].selection.unwrap().normalized(),
        )
    });

    // Prepend older rows 0..100 while dragging.
    harness.workbench.update(cx, |wb, cx| {
        let added = wb.apply_terminal_history_page(
            "dut-a",
            ScreenSnapshot {
                rows: numbered_rows(0..120),
                ..ScreenSnapshot::default()
            },
            0,
            0,
            row_height,
        );
        assert_eq!(added, 100);
        let offset_after = f32::from(wb.terminal_scroll.0.borrow().base_handle.offset().y);
        assert!(
            offset_after < offset_before - 1000.0,
            "expected zero-jump negative offset compensation: before={offset_before}, after={offset_after}"
        );
        let sel_after = wb.terminals["dut-a"].selection.unwrap().normalized();
        assert_eq!(sel_after.0.row, sel_before.0.row + 100);
        assert_eq!(sel_after.1.row, sel_before.1.row + 100);
        cx.notify();
    });

    // Next render resumes SelectionDragScroll upward into rows 0..100.
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        step_drag_frames(window, cx, 15);
        window.pointer_up(above_pos, gpui_kit::MouseButton::Left, cx);
    })
    .expect("resume drag scroll into prepended history");

    harness.workbench.update(cx, |wb, cx| {
        let sel = wb.terminals["dut-a"].selection.unwrap();
        let (start, end) = sel.normalized();
        assert!(
            start.row < 100,
            "expected selection to cross into prepended history rows, got start={}",
            start.row
        );
        assert!(
            end.row >= 100,
            "expected selection to retain tail anchor row, got end={}",
            end.row
        );
        assert!(wb.copy_terminal_selection("dut-a", true, cx));
    });

    // Shift+Click extends from a remembered anchor across scrolled screens.
    cx.update_window(harness.window.into(), |_, window, cx| {
        let scroll = harness
            .workbench
            .read(cx)
            .terminal_scroll
            .0
            .borrow()
            .base_handle
            .clone();
        scroll.set_offset(Point::default());
        window.render_frame(cx);
        let bounds = scroll.bounds();
        let anchor_pos = Point::new(bounds.origin.x + px(40.), bounds.origin.y + px(12.));
        window.pointer_down(anchor_pos, gpui_kit::MouseButton::Left, cx);
        window.pointer_up(anchor_pos, gpui_kit::MouseButton::Left, cx);

        scroll.set_offset(Point::new(px(0.), px(-900.)));
        window.render_frame(cx);

        window.change_modifiers(
            gpui_kit::Modifiers {
                shift: true,
                ..gpui_kit::Modifiers::default()
            },
            cx,
        );
        let target_pos = Point::new(bounds.origin.x + px(220.), bounds.origin.y + px(120.));
        window.pointer_down(target_pos, gpui_kit::MouseButton::Left, cx);
        window.pointer_up(target_pos, gpui_kit::MouseButton::Left, cx);
    })
    .expect("shift-click across scrolled screens");

    harness.workbench.update(cx, |wb, cx| {
        let sel = wb.terminals["dut-a"]
            .selection
            .expect("shift-click selection");
        let (start, end) = sel.normalized();
        assert_eq!(start.row, 0);
        assert!(
            end.row > 30,
            "expected Shift+Click to span multiple screens, got end={}",
            end.row
        );
        assert!(wb.copy_terminal_selection("dut-a", true, cx));
    });
}

#[gpui_kit::test]
fn side_shell_drag_selection_auto_scrolls_and_copies_across_screens(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.serial.copy_on_select = false;
        wb.open_dut_tab("dut-a", false);
        wb.side_panel.visible = Some(crate::side_panel::ToolPanel::UsbShell);
        wb.side_panel.shell_open = true;
        wb.side_panel.dut_id = Some("dut-a".to_owned());
        wb.side_panel.shell_focus = Some(cx.focus_handle());
        wb.apply_usb_shell_screen(
            ScreenSnapshot {
                rows: numbered_rows(0..120),
                cursor_row: Some(119),
                cursor_char: Some(0),
                ..ScreenSnapshot::default()
            },
            false,
        );
        cx.notify();
    });

    let (start_pos, above_pos, initial_off_y) = cx
        .update_window(harness.window.into(), |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            let wb = harness.workbench.read(cx);
            let bounds = wb.side_panel.shell_scroll.bounds();
            assert!(bounds.size.height > px(0.));
            let off_y = f32::from(wb.side_panel.shell_scroll.offset().y);
            let start = Point::new(bounds.origin.x + px(40.), bounds.bottom() - px(30.));
            let above = Point::new(bounds.origin.x + px(40.), px(-30.));
            (start, above, off_y)
        })
        .expect("measure side shell viewport");

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.pointer_down(start_pos, gpui_kit::MouseButton::Left, cx);
        window.pointer_move(above_pos, Some(gpui_kit::MouseButton::Left), cx);
        step_drag_frames(window, cx, 20);
        window.pointer_up(above_pos, gpui_kit::MouseButton::Left, cx);
    })
    .expect("drag above side shell viewport");

    harness.workbench.update(cx, |wb, cx| {
        assert!(wb.selection_drag_scroll.is_none());
        let after_off_y = f32::from(wb.side_panel.shell_scroll.offset().y);
        assert!(
            after_off_y > initial_off_y + 100.0,
            "expected side shell upward auto-scroll: before={initial_off_y}, after={after_off_y}"
        );
        let sel = wb.side_panel.shell_selection.expect("side shell selection");
        let (start, end) = sel.normalized();
        assert!(end.row > start.row + 15);
        assert!(!wb.copy_terminal_selection("dut-a", false, cx));
        let text = sel
            .extract_text(120, |r| {
                wb.side_panel
                    .shell_screen
                    .as_ref()
                    .and_then(|s| s.rows.get(r))
                    .map(|row| std::borrow::Cow::Borrowed(row.text.as_str()))
            })
            .expect("extracted multi-screen shell text");
        assert!(text.lines().count() > 15);
    });
}

fn sample_domain_dto(
    id: &str,
    name: &str,
    parent_id: Option<&str>,
    path: &str,
    is_root: bool,
    is_isolated: bool,
) -> duthub_proto::dto::DomainDetailDto {
    duthub_proto::dto::DomainDetailDto {
        id: id.to_owned(),
        name: name.to_owned(),
        parent_id: parent_id.map(str::to_owned),
        path: path.to_owned(),
        depth: usize::from(parent_id.is_some()),
        description: String::new(),
        is_root,
        is_isolated,
        allowed_actions: None,
        effective_actions: if is_isolated {
            Vec::new()
        } else {
            vec!["read".to_owned(), "flash".to_owned()]
        },
        direct_dut_ids: Vec::new(),
        effective_dut_ids: Vec::new(),
        child_domain_ids: Vec::new(),
        mcp: duthub_proto::dto::DomainMcpStatusDto {
            enabled: !is_isolated,
            loopback_only: true,
            port: if is_root { 8797 } else { 8810 },
            credential_id: None,
            listener_id: None,
            running: false,
            url: (!is_isolated).then(|| format!("http://127.0.0.1:8810/{id}/mcp")),
            error: None,
        },
    }
}

#[gpui_kit::test]
fn workspace_menu_exposes_domains_entry_and_opens_domains_page(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        window.click("tb-menu", cx);
        window.render_frame(cx);
        let menu_item = window.find("menu-domains");
        assert!(menu_item.visible());
        window.click("menu-domains", cx);
        window.render_frame(cx);
    })
    .expect("click menu-domains");

    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(wb.settings_overlay, Some(SettingsPage::Domains));
    });
}

#[gpui_kit::test]
fn connection_mcp_panel_shows_domain_join_when_toggle_on_and_off(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);

    harness.workbench.update(cx, |wb, cx| {
        let mut dut = sample_dut("dut-a", "Board Alpha");
        dut.domain_id = Some(duthub_core::domain::ISOLATED_DOMAIN_ID.to_owned());
        wb.duts = vec![dut];
        wb.duts_file.disabled_mcp_duts.insert("dut-a".to_owned());
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings_ui.domains_loaded = true;
        wb.settings_ui.domains_cache = vec![
            sample_domain_dto("root", "Global Domain", None, "/", true, false),
            sample_domain_dto("isolated", "Isolated", None, "/isolated", false, true),
        ];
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
        // Domain join controls stay visible even when single-DUT dedicated MCP toggle is OFF.
        assert!(window.find("dut-domain-select-btn").visible());
        assert!(window.find("dut-domain-quick-create").visible());
        assert!(window.find("dut-domain-manage").visible());
        assert!(window.find("dut-domain-isolated-hint").visible());
        assert!(window.try_find("dut-agent-isolated-hint").is_some());
        assert!(window.try_find("toggle-agent-session-details").is_none());
        assert!(window.try_find("dut-mcp-loopback-toggle").is_none());

        // Quick-create expands inline input + confirm/cancel buttons.
        window.click("dut-domain-quick-create", cx);
        window.render_frame(cx);
        assert!(window.find("dut-quick-domain-name").visible());
        assert!(window.find("dut-domain-quick-confirm").visible());
        assert!(window.find("dut-domain-quick-cancel").visible());
    })
    .expect("verify mcp_panel when toggle OFF");

    // Re-enable dedicated MCP toggle and dynamically add a new custom domain.
    harness.workbench.update(cx, |wb, cx| {
        wb.duts_file.disabled_mcp_duts.clear();
        wb.settings_ui.domains_cache.push(sample_domain_dto(
            "dom-lab-a",
            "Lab A",
            Some("root"),
            "/Lab A",
            false,
            false,
        ));
        if let Some(d) = wb.duts.first_mut() {
            d.domain_id = Some("dom-lab-a".to_owned());
        }
        wb.conn.editing_dut = None;
        wb.conn.quick_domain_creating = false;
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dut-domain-select-btn").visible());
        assert!(window.try_find("dut-domain-isolated-hint").is_none());
        assert!(window.find("dut-mcp-loopback-toggle").visible());
        window.click("dut-domain-select-btn", cx);
        window.render_frame(cx);
        assert!(window.find("dut-domain-select-opt-0").visible());
        assert!(window.find("dut-domain-select-opt-1").visible());
        assert!(window.find("dut-domain-select-opt-2").visible());
    })
    .expect("verify mcp_panel when toggle ON with dynamic domain");
}

#[gpui_kit::test]
fn select_domain_resets_drafts_and_clears_images_for_isolated(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, cx| {
        let mut custom =
            sample_domain_dto("dom-1", "Lab One", Some("root"), "/Lab One", false, false);
        custom.allowed_actions = Some(vec!["read".to_owned()]);
        wb.settings_ui.domains_cache = vec![
            sample_domain_dto("root", "Global Domain", None, "/", true, false),
            custom,
            sample_domain_dto("isolated", "Isolated", None, "/isolated", false, true),
        ];
        wb.form
            .drafts
            .insert(crate::inputs::In::DomainName, "stale-name".to_owned());
        wb.form.drafts.insert(
            crate::inputs::In::DomainDescription,
            "stale-desc".to_owned(),
        );
        wb.form
            .drafts
            .insert(crate::inputs::In::DomainMcpPort, "9999".to_owned());

        wb.select_domain("dom-1", cx);
        assert_eq!(wb.settings_ui.selected_domain_id.as_deref(), Some("dom-1"));
        assert_eq!(wb.settings_ui.domain_draft_parent.as_deref(), Some("root"));
        assert_eq!(
            wb.settings_ui.domain_draft_actions,
            Some(vec!["read".to_owned()])
        );
        assert!(!wb.form.drafts.contains_key(&crate::inputs::In::DomainName));
        assert!(
            !wb.form
                .drafts
                .contains_key(&crate::inputs::In::DomainDescription)
        );
        assert!(
            !wb.form
                .drafts
                .contains_key(&crate::inputs::In::DomainMcpPort)
        );

        wb.settings_ui
            .domain_images_cache
            .push(duthub_proto::dto::DomainImageDto {
                id: "domain:dom-1/image/fw.img".to_owned(),
                filename: "fw.img".to_owned(),
                domain_id: "dom-1".to_owned(),
                domain_name: "Lab One".to_owned(),
                bytes: 128,
                sha256: None,
                mtime_unix_ms: None,
                inherited: false,
            });
        wb.settings_ui.domain_images_for = Some("dom-1".to_owned());
        wb.select_domain(duthub_core::domain::ISOLATED_DOMAIN_ID, cx);
        assert_eq!(
            wb.settings_ui.domain_images_cache,
            [] as [duthub_proto::dto::DomainImageDto; 0]
        );
        assert!(wb.settings_ui.domain_images_for.is_none());
        assert!(wb.settings_ui.domain_images_loading.is_none());
    });
}

#[gpui_kit::test]
fn target_switch_resets_domain_caches_and_quick_create_state(cx: &mut TestAppContext) {
    let harness = open_test_workbench(cx);
    harness.workbench.update(cx, |wb, _| {
        wb.settings_ui.domains_loaded = true;
        wb.settings_ui.domains_loading = true;
        let prev_gen = wb.settings_ui.domains_refresh_gen;
        wb.settings_ui
            .domains_cache
            .push(sample_domain_dto("root", "Global", None, "/", true, false));
        wb.conn.quick_domain_creating = true;

        wb.settings_ui.reset_for_target_switch();
        wb.conn.reset_for_target_switch();

        assert!(!wb.settings_ui.domains_loaded);
        assert!(!wb.settings_ui.domains_loading);
        assert_eq!(
            wb.settings_ui.domains_cache,
            [] as [duthub_proto::dto::DomainDetailDto; 0]
        );
        assert_eq!(wb.settings_ui.domains_refresh_gen, prev_gen.wrapping_add(1));
        assert!(!wb.conn.quick_domain_creating);
    });
}

#[gpui_kit::test]
fn connection_mcp_ip_popup_defaults_to_lan_switches_targets_without_dirty_and_respects_loopback(
    cx: &mut TestAppContext,
) {
    use crate::pages::mcp_endpoint::{McpDisplayTarget, resolve_effective_target};
    use duthub_core::net::{HostNetworkInterface, NetworkKind};
    use duthub_proto::dto::McpStatusDto;

    let harness = open_test_workbench(cx);
    let interfaces = vec![
        HostNetworkInterface {
            ip: "192.168.1.105".into(),
            name: "WLAN".into(),
            description: String::new(),
            kind: NetworkKind::Lan,
            provider: None,
        },
        HostNetworkInterface {
            ip: "100.92.14.8".into(),
            name: "Tailscale".into(),
            description: String::new(),
            kind: NetworkKind::Overlay,
            provider: Some("Tailscale".into()),
        },
    ];

    harness.workbench.update(cx, |wb, cx| {
        wb.duts = vec![sample_dut("dut-a", "Board Alpha")];
        wb.selected_dut_id = Some("dut-a".to_owned());
        wb.settings.agent_access.lan_access = true;
        wb.mcp_status = Some(McpStatusDto {
            enabled: true,
            lan_access: true,
            main_port: 8797,
            advertised_host: Some("192.168.1.105".into()),
            lan_ip: Some("192.168.1.105".into()),
            network_interfaces: interfaces.clone(),
            stdio_command: Some("D:\\duthub.exe".into()),
            stdio_config_dir: None,
            listeners: Vec::new(),
        });
        wb.conn.dut_mcp_export_cache.insert(
            "dut-a".to_owned(),
            duthub_proto::dto::ExportedClientConfigDto {
                server_name: "duthub-dut-a".to_owned(),
                url: "http://192.168.1.105:8797/mcp".to_owned(),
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

    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(
            resolve_effective_target(None, true, false, None, &interfaces),
            McpDisplayTarget::NetworkIp("192.168.1.105".into())
        );
        assert!(!wb.conn.dirty);
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("dut-mcp-ip-picker-btn").visible());
        window.click("dut-mcp-ip-picker-btn", cx);
        window.render_frame(cx);
        assert!(window.find("dut-mcp-ip-picker-list").visible());
        assert!(window.find("dut-mcp-ip-picker-opt-stdio").visible());
        assert!(window.find("dut-mcp-ip-picker-opt-loopback").visible());
        assert!(window.find("dut-mcp-ip-picker-opt-ip-0").visible());
        assert!(window.find("dut-mcp-ip-picker-opt-ip-1").visible());

        window.click("dut-mcp-ip-picker-opt-stdio", cx);
        window.render_frame(cx);
        window.click("dut-mcp-config-toggle", cx);
        window.render_frame(cx);
        assert!(window.find("dut-mcp-config").visible());
    })
    .expect("open popup and select stdio");

    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(
            wb.conn.dut_mcp_targets.get("dut-a"),
            Some(&McpDisplayTarget::Stdio)
        );
        assert!(
            !wb.conn.dirty,
            "switching display target must not dirty form"
        );
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("dut-mcp-ip-picker-btn", cx);
        window.render_frame(cx);
        window.click("dut-mcp-ip-picker-opt-ip-1", cx);
        window.render_frame(cx);
    })
    .expect("select overlay IP");

    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(
            wb.conn.dut_mcp_targets.get("dut-a"),
            Some(&McpDisplayTarget::NetworkIp("100.92.14.8".into()))
        );
        assert!(!wb.conn.dirty);
    });

    harness.workbench.update(cx, |wb, cx| {
        wb.conn.mcp_loopback_draft = Some(("dut-a".into(), true));
        assert_eq!(
            resolve_effective_target(
                wb.conn.dut_mcp_targets.get("dut-a"),
                false,
                false,
                None,
                &interfaces,
            ),
            McpDisplayTarget::Stdio
        );
        cx.notify();
    });

    cx.update_window(harness.window.into(), |_, window, cx| {
        window.click("dut-mcp-ip-picker-btn", cx);
        window.render_frame(cx);
        // Clicking disabled network row in loopback-only mode must not change selection.
        window.click("dut-mcp-ip-picker-opt-ip-0", cx);
        window.render_frame(cx);
    })
    .expect("click disabled LAN row in loopback-only mode");

    harness.workbench.read_with(cx, |wb, _| {
        assert_eq!(
            wb.conn.dut_mcp_targets.get("dut-a"),
            Some(&McpDisplayTarget::NetworkIp("100.92.14.8".into())),
            "disabled network row must ignore clicks while loopback-only is active"
        );
    });
}
