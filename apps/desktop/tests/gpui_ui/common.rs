//! Shared headless GPUI test fixture for `Workbench` UI integration tests.
#![expect(
    dead_code,
    reason = "fixture helpers are shared selectively across gpui_ui modules"
)]

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use duthub_core::alerts::AlertItem;
use duthub_desktop::core_handle::CoreHandle;
use duthub_desktop::theme::{self, ThemeMode};
use duthub_desktop::workbench::Workbench;
use duthub_remote::{HostsFile, save_hosts};
use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds, WindowHandle,
    WindowOptions, px, size,
};
use tempfile::TempDir;

#[derive(Default)]
pub struct FixtureOptions {
    pub initial_alerts: Vec<AlertItem>,
    pub remote_hosts: Option<HostsFile>,
}

pub struct WorkbenchHarness {
    _temp_dir: TempDir,
    pub window: WindowHandle<Root>,
    pub workbench: Entity<Workbench>,
    pub frames: Arc<AtomicUsize>,
}

pub fn open_workbench(cx: &mut TestAppContext, opts: FixtureOptions) -> WorkbenchHarness {
    let temp_dir = TempDir::new().expect("create temp test dir");
    let workdir = temp_dir.path().to_path_buf();
    let cfg_dir = workdir.join(".duthub");
    std::fs::create_dir_all(&cfg_dir).expect("create .duthub dir");

    if let Some(hosts) = opts.remote_hosts {
        save_hosts(&cfg_dir, &hosts).expect("seed hosts.json");
    }

    let core = CoreHandle::new_with_mode(cfg_dir, workdir.clone(), Some(workdir), false)
        .expect("create offline CoreHandle");
    let frames = Arc::new(AtomicUsize::new(0));
    let initial_alerts = opts.initial_alerts;

    let (window, workbench) = cx.update(|cx| {
        gpui_kit::init(cx);
        theme::apply_brand(cx, ThemeMode::default());

        let bounds = Bounds {
            origin: Point::default(),
            size: size(px(1200.), px(760.)),
        };
        let frames_for_view = Arc::clone(&frames);
        let (handle, view) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            cx,
            move |_window, cx| {
                cx.new(|cx| Workbench::new(cx, core, initial_alerts, frames_for_view, true))
            },
        )
        .expect("open headless workbench window");
        (handle.downcast::<Root>().expect("base Root"), view)
    });

    cx.update_window(window.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .expect("render initial workbench frame");

    WorkbenchHarness {
        _temp_dir: temp_dir,
        window,
        workbench,
        frames,
    }
}
