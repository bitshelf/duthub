//! Right-hand docked tool panel (USB Shell PTY + Android screencap preview,
//! 30 fps HDMI/Camera live Monitor w/ float/fullscreen/screenshot/record/external controls,
//! and Agent Inspector w/ Windows MXC OS Sandbox badge) + legacy bottom-right strip
//! (including Shield Manual Control Lock).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use duthub_core::ipc::{ScreenRow, ScreenSnapshot};
use duthub_core::model::DutConfig;
use duthub_proto::dto::MediaStreamStatusDto;
use gpui_kit::base::Selectable;
use gpui_kit::component::Disableable;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::{
    AnyElement, Context, DispatchPhase, Div, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, ObjectFit, ParentElement, Pixels, Point,
    RenderImage, Rgba, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, StyledImage,
    Window, canvas, div, img, px,
};

use crate::capture_ui::{MonitorAction, MonitorEvent, MonitorPlacement, next};
use crate::components::{BtnVariant, btn, copy_text, icon_btn, panel_head, pill, subtle};
use crate::highlight::{RowMatches, active_agent_highlight};
use crate::i18n;
use crate::monitor_window::{MonitorNotice, MonitorNoticeKind, decode_render_image};
use crate::pages::agent_panel::format_sandbox_status;
use crate::terminal_panel::{SIDE_SHELL_PADDING_PX, WheelScrollTarget};
use crate::terminal_selection::{
    DragEdge, RowHit, SelectionGranularity, TerminalSelection, TextPoint, classify_drag_edge,
    edge_clamped_row, hit_test_row,
};
use crate::terminal_view::{
    COPY_FLASH_DURATION, CopyFlash, CopyFlashVisual, SelectionVisual, arrow_escape_prefix,
    prepare_paste_bytes, render_snapshot_row_item, resolve_cursor_visual,
    resolve_logical_line_highlight, resolve_selection_colors, serial_backspace_byte,
    terminal_col_for_x, terminal_row_height,
};
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

const SHELL_MAX_VISIBLE_ROWS: usize = 300;

/// Active panel tab in the right split-pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPanel {
    UsbShell,
    Monitor,
    Agent,
}

/// Client state for the docked right tool panel.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent USB shell, ADB screencap, and focus flags for the right side panel"
)]
pub struct SidePanelState {
    pub visible: Option<ToolPanel>,
    pub pane_width: Pixels,
    pub dut_id: Option<String>,
    pub source: Option<String>,
    pub shell_open: bool,
    pub shell_screen: Option<ScreenSnapshot>,
    pub shell_stopped: bool,
    pub shell_error: Option<String>,
    pub shell_focus: Option<FocusHandle>,
    pub shell_focus_pending: bool,
    pub shell_scroll: ScrollHandle,
    pub shell_grid: Option<(u16, u16)>,
    pub shell_selection: Option<TerminalSelection>,
    pub shell_selection_anchor: Option<TextPoint>,
    pub shell_copy_flash: Option<CopyFlash>,
    pub shell_follow_tail: bool,
    pub last_shell_poll: Option<Instant>,
    pub adb_preview_active: bool,
    pub adb_frame: Option<Arc<RenderImage>>,
    pub adb_preview_error: Option<String>,
    pub adb_inflight: bool,
    pub last_adb_poll: Option<Instant>,
    pub recording_sources: BTreeMap<(String, String), Option<String>>,
    pub screenshot_inflight: bool,
    pub record_inflight: bool,
    pub external_preview_inflight: bool,
}

impl std::fmt::Debug for SidePanelState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SidePanelState")
            .field("visible", &self.visible)
            .field("pane_width", &self.pane_width)
            .field("dut_id", &self.dut_id)
            .field("source", &self.source)
            .field("shell_open", &self.shell_open)
            .field("adb_preview_active", &self.adb_preview_active)
            .finish_non_exhaustive()
    }
}

impl Default for SidePanelState {
    fn default() -> Self {
        Self {
            visible: None,
            pane_width: px(340.),
            dut_id: None,
            source: None,
            shell_open: false,
            shell_screen: None,
            shell_stopped: false,
            shell_error: None,
            shell_focus: None,
            shell_focus_pending: false,
            shell_scroll: ScrollHandle::new(),
            shell_grid: None,
            shell_selection: None,
            shell_selection_anchor: None,
            shell_copy_flash: None,
            shell_follow_tail: true,
            last_shell_poll: None,
            adb_preview_active: false,
            adb_frame: None,
            adb_preview_error: None,
            adb_inflight: false,
            last_adb_poll: None,
            recording_sources: BTreeMap::new(),
            screenshot_inflight: false,
            record_inflight: false,
            external_preview_inflight: false,
        }
    }
}

impl SidePanelState {
    /// Hide the docked Monitor pane when the preview moves into the float
    /// window so the terminal reclaims the width. Other tool panels stay.
    pub(crate) fn hide_monitor_for_float(&mut self) {
        if self.visible == Some(ToolPanel::Monitor) {
            self.visible = None;
        }
    }

    /// Whether `(dut_id, source)` is currently marked as actively recording.
    #[must_use]
    pub fn is_recording(&self, dut_id: &str, source: &str) -> bool {
        self.recording_sources
            .iter()
            .any(|((d, s), _)| d == dut_id && s == source)
    }

    /// Whether any capture source has an active manual recording.
    #[must_use]
    pub fn is_any_recording(&self) -> bool {
        !self.recording_sources.is_empty()
    }

    /// Reconcile local per-source recording state against daemon `media.status`.
    pub fn sync_recording_statuses(&mut self, streams: &[MediaStreamStatusDto]) {
        let active: BTreeSet<(String, String)> = streams
            .iter()
            .filter(|s| s.recording && !s.ended)
            .map(|s| (s.dut_id.clone(), s.source.clone()))
            .collect();
        self.recording_sources.retain(|k, _| active.contains(k));
        for key in active {
            self.recording_sources.entry(key).or_insert(None);
        }
    }

    /// Clear transient media recording and in-flight flags on target switch.
    pub fn clear_transient_media_state(&mut self) {
        self.recording_sources.clear();
        self.screenshot_inflight = false;
        self.record_inflight = false;
        self.external_preview_inflight = false;
    }

    /// Reset server-scoped state when switching daemon targets.
    pub fn reset_for_target_switch(&mut self, cx: &mut Context<Workbench>) {
        if let Some(frame) = self.adb_frame.take() {
            cx.drop_image(frame, None);
        }
        self.visible = None;
        self.dut_id = None;
        self.source = None;
        self.shell_open = false;
        self.shell_screen = None;
        self.shell_stopped = false;
        self.shell_error = None;
        self.shell_grid = None;
        self.shell_selection = None;
        self.shell_selection_anchor = None;
        self.shell_copy_flash = None;
        self.shell_follow_tail = true;
        self.last_shell_poll = None;
        self.adb_preview_active = false;
        self.adb_preview_error = None;
        self.adb_inflight = false;
        self.clear_transient_media_state();
    }
}

pub(crate) fn bound_sources(dut: &DutConfig) -> Vec<(String, String)> {
    if !dut.media.is_enabled() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if dut.media.hdmi.has_video() {
        let name = if dut.media.hdmi.name.trim().is_empty() {
            "HDMI".to_owned()
        } else {
            dut.media.hdmi.name.trim().to_owned()
        };
        out.push(("hdmi".to_owned(), name));
    }
    if dut.media.camera.has_video() {
        let name = if dut.media.camera.name.trim().is_empty() {
            "Camera".to_owned()
        } else {
            dut.media.camera.name.trim().to_owned()
        };
        out.push(("camera".to_owned(), name));
    }
    for (idx, dev) in dut.media.devices.iter().enumerate() {
        if !dev.input.has_video() {
            continue;
        }
        let name = if dev.input.name.trim().is_empty() {
            format!("Capture {}", idx + 1)
        } else {
            dev.input.name.trim().to_owned()
        };
        out.push((format!("capture-{}", dev.id), name));
    }
    out
}

impl Workbench {
    #[must_use]
    pub fn is_monitor_panel_visible(&self) -> bool {
        self.side_panel.visible == Some(ToolPanel::Monitor)
    }

    pub(crate) fn active_pane_dut(&self) -> Option<&DutConfig> {
        let id = self
            .active_tab_dut
            .as_deref()
            .or(self.selected_dut_id.as_deref())?;
        self.duts.iter().find(|d| d.id == id)
    }

    pub(crate) fn open_monitor_panel_for_active(&mut self, cx: &mut Context<Self>) {
        self.side_panel.visible = Some(ToolPanel::Monitor);
        if let Some((dut_id, src)) = self.frame_pump.key().cloned() {
            self.side_panel.dut_id = Some(dut_id);
            self.side_panel.source = Some(src);
        } else if let Some(dut) = self.active_pane_dut().cloned()
            && let Some((src, _)) = bound_sources(&dut).into_iter().next()
        {
            self.start_monitor_source(&dut.id, &src, None, cx);
        }
    }

    pub(crate) fn open_tool_panel(
        &mut self,
        panel: ToolPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dut) = self.active_pane_dut().cloned() else {
            self.status_toast = Some("Select or open a DUT first".to_owned());
            return;
        };

        if panel == ToolPanel::Monitor {
            if self.frame_pump.placement() == MonitorPlacement::Floating
                && self.focus_float_window(cx)
            {
                return;
            }
            if let Some((src, _)) = bound_sources(&dut).into_iter().next() {
                self.close_tool_panel_with(Some(window), cx, MonitorEvent::PanelSwitched);
                self.side_panel.visible = Some(ToolPanel::Monitor);
                self.start_monitor_source(&dut.id, &src, Some(window), cx);
            } else {
                self.status_toast = Some("No capture video source bound on this DUT".to_owned());
            }
            cx.notify();
            return;
        }

        self.close_tool_panel_with(Some(window), cx, MonitorEvent::PanelSwitched);
        self.side_panel.visible = Some(panel);
        self.side_panel.dut_id = Some(dut.id.clone());
        match panel {
            ToolPanel::UsbShell => self.start_usb_shell_for(&dut.id, window, cx),
            ToolPanel::Agent => {
                self.refresh_agent();
                let _ = self.cached_sandbox_status(cx);
            }
            ToolPanel::Monitor => unreachable!(),
        }
        cx.notify();
    }

    pub(crate) fn close_tool_panel(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.close_tool_panel_with(window, cx, MonitorEvent::SidePanelClosed);
    }

    fn close_tool_panel_with(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
        event: MonitorEvent,
    ) {
        if self.side_panel.shell_open
            && let Some(dut_id) = self.side_panel.dut_id.take()
            && (self.core.target().is_remote || !self.quitting)
        {
            let _ = self.core.usb_shell_close(&dut_id);
        }
        if let Some(frame) = self.side_panel.adb_frame.take() {
            cx.drop_image(frame, window);
        }
        self.side_panel.visible = None;
        self.side_panel.shell_open = false;
        self.side_panel.shell_screen = None;
        self.side_panel.shell_error = None;
        self.side_panel.shell_grid = None;
        self.side_panel.shell_selection = None;
        self.side_panel.shell_selection_anchor = None;
        self.side_panel.shell_copy_flash = None;
        self.side_panel.shell_follow_tail = true;
        self.side_panel.last_shell_poll = None;
        self.side_panel.adb_preview_active = false;
        self.side_panel.adb_preview_error = None;

        let (placement, action) = next(self.frame_pump.placement(), event);
        self.frame_pump.set_placement(placement);
        if action.contains(MonitorAction::StopPreview) {
            self.release_monitor(None, cx);
        }
    }

    fn shell_grid_for(&self, window: &Window) -> (u16, u16) {
        let (_family, font_size, cell_width) = self.terminal_font_metrics(window);
        let row_height = terminal_row_height(font_size, window);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to [20, 200] and [8, 200] before casting to u16"
        )]
        let cols = ((f32::from(self.side_panel.pane_width) - 28.0) / f32::from(cell_width))
            .clamp(20.0, 200.0) as u16;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to [8, 200] before casting to u16"
        )]
        let rows = ((f32::from(window.viewport_size().height) - 180.0) / f32::from(row_height))
            .clamp(8.0, 200.0) as u16;
        (cols, rows)
    }

    fn start_usb_shell_for(&mut self, dut_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.side_panel.shell_error = None;
        self.side_panel.shell_stopped = false;
        self.side_panel.shell_selection = None;
        self.side_panel.shell_selection_anchor = None;
        self.side_panel.shell_copy_flash = None;
        self.side_panel.shell_follow_tail = true;
        self.side_panel.shell_grid = None;
        self.side_panel.last_shell_poll = None;
        self.side_panel.adb_preview_active = false;
        self.side_panel
            .shell_focus
            .get_or_insert_with(|| cx.focus_handle());
        self.side_panel.shell_focus_pending = true;
        let (cols, rows) = self.shell_grid_for(window);
        match self.core.usb_shell_open(dut_id, rows, cols) {
            Ok(()) => {
                self.side_panel.shell_open = true;
                self.side_panel.shell_grid = Some((cols, rows));
                self.poll_usb_shell_screen(dut_id);
            }
            Err(err) => {
                self.side_panel.shell_open = false;
                self.side_panel.shell_error = Some(err.to_string());
            }
        }
    }

    pub(crate) fn apply_usb_shell_screen(&mut self, screen: ScreenSnapshot, stopped: bool) {
        let near_bottom = {
            let max_y = self.side_panel.shell_scroll.max_offset().y;
            let off_y = self.side_panel.shell_scroll.offset().y;
            max_y <= px(0.) || max_y + off_y <= px(1.)
        };
        let has_selection = self
            .side_panel
            .shell_selection
            .is_some_and(|sel| sel.dragging || !sel.is_empty());
        let follow = !has_selection
            && (self.side_panel.shell_follow_tail
                || (near_bottom && self.settings.terminal.scroll_on_output));
        self.side_panel.shell_screen = Some(screen);
        self.side_panel.shell_stopped = stopped;
        if stopped {
            self.side_panel.shell_open = false;
        }
        if follow {
            self.side_panel.shell_follow_tail = false;
            self.side_panel.shell_scroll.scroll_to_bottom();
        }
    }

    pub(crate) fn poll_usb_shell_screen(&mut self, dut_id: &str) {
        if !self.is_live() || !self.side_panel.shell_open {
            return;
        }
        self.side_panel.last_shell_poll = Some(Instant::now());
        if let Ok(Some((screen, stopped))) = self.core.usb_shell_screen(dut_id) {
            self.apply_usb_shell_screen(screen, stopped);
        }
    }

    pub(crate) fn tick_side_panel_tasks(&mut self, cx: &mut Context<Self>) {
        if self.side_panel.visible != Some(ToolPanel::UsbShell) {
            return;
        }
        let Some(dut_id) = self.side_panel.dut_id.clone() else {
            return;
        };
        if self.side_panel.shell_open && !self.side_panel.adb_preview_active {
            let sync_due = self.side_panel.shell_screen.is_none()
                || self
                    .side_panel
                    .last_shell_poll
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
            if sync_due {
                self.poll_usb_shell_screen(&dut_id);
            }
        }
        if self.side_panel.adb_preview_active && !self.side_panel.adb_inflight {
            let due = self
                .side_panel
                .last_adb_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
            if due {
                self.side_panel.adb_inflight = true;
                self.side_panel.last_adb_poll = Some(Instant::now());
                let core = self.core.clone();
                let target_dut = dut_id;
                cx.spawn(async move |weak, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let b64 = core.adb_screencap(&target_dut).map_err(|e| e.to_string())?;
                            let raw = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .map_err(|e| e.to_string())?;
                            decode_render_image(&raw, image::ImageFormat::Png, Some(1280))
                        })
                        .await;
                    let _ = weak.update(cx, |this, cx| {
                        this.side_panel.adb_inflight = false;
                        match result {
                            Ok(img) => {
                                this.side_panel.adb_preview_error = None;
                                if let Some(old) = this.side_panel.adb_frame.replace(img) {
                                    cx.drop_image(old, None);
                                }
                            }
                            Err(err) => {
                                this.side_panel.adb_preview_error =
                                    Some(i18n::message("adbPreviewFailed", &[("error", &err)]));
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub(crate) fn start_monitor_source(
        &mut self,
        dut_id: &str,
        source: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_live() {
            self.frame_pump.clear(cx, None);
            self.frame_pump.set_notice(Some(MonitorNotice {
                kind: MonitorNoticeKind::Fatal,
                detail: Some(i18n::label("monitorNotConnected").to_owned()),
                key: Some((dut_id.to_owned(), source.to_owned())),
            }));
            cx.notify();
            return;
        }
        if self.frame_pump.placement() == MonitorPlacement::Floating {
            return;
        }
        if let Some((prev_dut, prev_src)) = self.frame_pump.key().cloned()
            && (prev_dut != dut_id || prev_src != source)
        {
            let _ = self
                .core
                .spawn_media_stop(&prev_dut, Some(&prev_src), false);
        }
        self.side_panel.dut_id = Some(dut_id.to_owned());
        self.side_panel.source = Some(source.to_owned());
        let generation = self
            .frame_pump
            .attach(cx, window, dut_id.to_owned(), source.to_owned());
        self.frame_pump.set_placement(MonitorPlacement::Docked);

        let key = (dut_id.to_owned(), source.to_owned());
        if self.prewarm.is_warm(&key) {
            // The monitor now owns the lease the pre-warm opened.
            self.prewarm.warm = None;
        }
        let target_id = self.core.target().id.clone();
        let target_epoch = self.core.generation();
        self.sync_media_recording_state(cx);
        let task = match self.core.spawn_media_start(dut_id, Some(source)) {
            Ok(task) => task,
            Err(err) => {
                self.fail_monitor_start(&key, err.to_string(), cx);
                return;
            }
        };
        let core = self.core.clone();
        cx.spawn(async move |weak, cx| {
            let result = match task.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(err.to_string()),
                Err(err) => Err(format!("media.start task failed: {err}")),
            };
            let stale = weak
                .update(cx, |this, cx| {
                    if this.quitting
                        || !this.is_live()
                        || this.core.generation() != target_epoch
                        || this.core.target().id != target_id
                    {
                        // Target changed: dropping the old transport lets the
                        // daemon release the lease; never stop the new target.
                        return None;
                    }
                    if this.frame_pump.is_current(generation, &key) {
                        match result {
                            Ok(()) => {
                                this.spawn_frame_pump_if_needed(cx);
                                cx.notify();
                            }
                            Err(err) => {
                                let failed = this.frame_pump.key().cloned().unwrap_or(key);
                                this.fail_monitor_start(&failed, err, cx);
                            }
                        }
                        None
                    } else if this.frame_pump.key() == Some(&key) {
                        // A newer attempt owns the same stream; leave it alone.
                        None
                    } else {
                        // The panel closed or switched sources while the start
                        // was in flight: release the lease we may have created.
                        Some(key.clone())
                    }
                })
                .ok()
                .flatten();
            if let Some((dut_id, source)) = stale {
                let _ = core.spawn_media_stop(&dut_id, Some(&source), false);
            }
        })
        .detach();
    }

    /// Surface a failed start and release any lease the daemon may have created
    /// before the sampler failed.
    fn fail_monitor_start(&mut self, key: &(String, String), err: String, cx: &mut Context<Self>) {
        let _ = self.core.spawn_media_stop(&key.0, Some(&key.1), false);
        self.frame_pump.clear(cx, None);
        self.frame_pump.set_notice(Some(MonitorNotice {
            kind: MonitorNoticeKind::Fatal,
            detail: Some(err),
            key: Some(key.clone()),
        }));
        cx.notify();
    }

    fn is_same_live_target(&self, target_epoch: u64, target_id: &str) -> bool {
        !self.quitting
            && self.is_live()
            && self.core.generation() == target_epoch
            && self.core.target().id == target_id
    }

    pub(crate) fn sync_media_recording_state(&mut self, cx: &mut Context<Self>) {
        if !self.is_live() {
            return;
        }
        let target_id = self.core.target().id.clone();
        let target_epoch = self.core.generation();
        let Ok(task) = self.core.spawn_media_status() else {
            return;
        };
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(streams)) = task.await else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                if !this.is_same_live_target(target_epoch, &target_id) {
                    return;
                }
                this.side_panel.sync_recording_statuses(&streams);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_monitor_screenshot(
        &mut self,
        dut_id: &str,
        source: &str,
        cx: &mut Context<Self>,
    ) {
        self.copy_monitor_screenshot(Some((dut_id, source)), cx);
    }

    pub(crate) fn toggle_monitor_recording(
        &mut self,
        dut_id: &str,
        source: &str,
        cx: &mut Context<Self>,
    ) {
        if self.side_panel.record_inflight || !self.is_live() {
            return;
        }
        let stopping = self.side_panel.is_recording(dut_id, source);
        self.side_panel.record_inflight = true;
        let target_id = self.core.target().id.clone();
        let target_epoch = self.core.generation();
        let key = (dut_id.to_owned(), source.to_owned());
        if stopping {
            let task = match self.core.spawn_media_record_stop(dut_id, Some(source)) {
                Ok(task) => task,
                Err(err) => {
                    self.side_panel.record_inflight = false;
                    self.status_toast = Some(err.to_string());
                    cx.notify();
                    return;
                }
            };
            cx.notify();
            cx.spawn(async move |weak, cx| {
                let result = match task.await {
                    Ok(res) => res,
                    Err(err) => Err(anyhow::anyhow!("media.recordStop task failed: {err}")),
                };
                let _ = weak.update(cx, |this, cx| {
                    if !this.is_same_live_target(target_epoch, &target_id) {
                        return;
                    }
                    this.side_panel.record_inflight = false;
                    match result {
                        Ok(()) => {
                            let saved = this.side_panel.recording_sources.remove(&key).flatten();
                            this.status_toast = Some(saved.map_or_else(
                                || i18n::label("captureRecordingStopped").to_owned(),
                                |path| i18n::message("captureRecordingSaved", &[("path", &path)]),
                            ));
                        }
                        Err(err) => {
                            this.status_toast = Some(err.to_string());
                            this.sync_media_recording_state(cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        } else {
            let task = match self.core.spawn_media_record_start(dut_id, Some(source)) {
                Ok(task) => task,
                Err(err) => {
                    self.side_panel.record_inflight = false;
                    self.status_toast = Some(err.to_string());
                    cx.notify();
                    return;
                }
            };
            cx.notify();
            cx.spawn(async move |weak, cx| {
                let result = match task.await {
                    Ok(res) => res,
                    Err(err) => Err(anyhow::anyhow!("media.recordStart task failed: {err}")),
                };
                let _ = weak.update(cx, |this, cx| {
                    if !this.is_same_live_target(target_epoch, &target_id) {
                        return;
                    }
                    this.side_panel.record_inflight = false;
                    match result {
                        Ok(path) => {
                            this.side_panel
                                .recording_sources
                                .insert(key, Some(path.clone()));
                            this.status_toast =
                                Some(i18n::message("captureRecordingStarted", &[("path", &path)]));
                        }
                        Err(err) => {
                            this.status_toast = Some(err.to_string());
                            this.sync_media_recording_state(cx);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    pub(crate) fn open_monitor_external_preview(
        &mut self,
        dut_id: &str,
        source: &str,
        cx: &mut Context<Self>,
    ) {
        if self.side_panel.external_preview_inflight || !self.is_live() {
            return;
        }
        self.side_panel.external_preview_inflight = true;
        let target_id = self.core.target().id.clone();
        let target_epoch = self.core.generation();
        let task = match self.core.spawn_media_preview_external(dut_id, Some(source)) {
            Ok(task) => task,
            Err(err) => {
                self.side_panel.external_preview_inflight = false;
                self.status_toast = Some(err.to_string());
                cx.notify();
                return;
            }
        };
        cx.notify();
        cx.spawn(async move |weak, cx| {
            let result = match task.await {
                Ok(res) => res,
                Err(err) => Err(anyhow::anyhow!("media.previewExternal task failed: {err}")),
            };
            let _ = weak.update(cx, |this, cx| {
                if !this.is_same_live_target(target_epoch, &target_id) {
                    return;
                }
                this.side_panel.external_preview_inflight = false;
                match result {
                    Ok(url) => {
                        this.status_toast =
                            Some(i18n::message("captureExternalOpened", &[("url", &url)]));
                    }
                    Err(err) => this.status_toast = Some(err.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Bottom-right legacy tool strip (`usb`, `eye`, `spark`, `shield` Manual Control Lock).
    pub fn render_side_strip(&self, p: &'static Palette, cx: &mut Context<Self>) -> Div {
        let dut = self.active_pane_dut();
        let has_usb = dut.is_some_and(|d| !d.adb.serial.trim().is_empty() || d.adb.auto_detect());
        let usb_tool = dut.map_or("adb", |d| d.adb.tool.as_str());
        let has_monitor = dut.is_some_and(|d| !bound_sources(d).is_empty());
        let manual_locked = self.manual_control;

        let items = [
            (
                ToolPanel::UsbShell,
                "side-shell",
                if usb_tool == "hdc" { "terminal" } else { "usb" },
                if usb_tool == "hdc" {
                    "HDC Shell"
                } else {
                    "ADB Shell"
                },
                has_usb,
            ),
            (
                ToolPanel::Monitor,
                "side-monitor",
                "eye",
                i18n::label("deviceMonitor"),
                has_monitor,
            ),
            (
                ToolPanel::Agent,
                "side-agent",
                "spark",
                i18n::label("agent"),
                dut.is_some(),
            ),
        ];

        let mut strip = div().flex().items_center().gap(px(5.)).flex_none();
        for (panel, id, ico, tooltip_text, enabled) in items {
            if !enabled {
                continue;
            }
            let active = self.side_panel.visible == Some(panel);
            strip = strip.child(
                icon_btn(id, ico, p)
                    .tooltip(tooltip_text)
                    .selected(active)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if active {
                            this.close_tool_panel(Some(window), cx);
                        } else {
                            this.open_tool_panel(panel, window, cx);
                        }
                        cx.notify();
                    })),
            );
        }

        strip.child(
            icon_btn("manual-control", "shield", p)
                .tooltip(i18n::label("manualControlShort"))
                .selected(manual_locked)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let next = !manual_locked;
                    match this.core.lease_set_manual_control(next) {
                        Ok(()) => {
                            this.manual_control = next;
                            this.status_toast = Some(
                                i18n::label(if next {
                                    "manualControlEnabledAgentWritesAre"
                                } else {
                                    "manualControlReleased"
                                })
                                .to_owned(),
                            );
                            if let Some(id) = this.active_pane_dut().map(|d| d.id.clone()) {
                                this.refresh_connection_runtime_info(&id, cx);
                            }
                        }
                        Err(err) => {
                            this.status_toast = Some(err.to_string());
                        }
                    }
                    cx.notify();
                })),
        )
    }

    /// Render the active right split-pane body (`USB Shell` / `Monitor` / `Agent Inspector`).
    pub fn render_side_content(
        &mut self,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(panel) = self.side_panel.visible else {
            return div().into_any_element();
        };
        let dut = self.active_pane_dut().cloned();
        let title = match panel {
            ToolPanel::UsbShell => {
                if dut.as_ref().is_some_and(|d| d.adb.tool == "hdc") {
                    "HDC Shell"
                } else {
                    "ADB Shell"
                }
            }
            ToolPanel::Monitor => i18n::label("deviceMonitor"),
            ToolPanel::Agent => i18n::label("agentSessionTitle"),
        };

        let mut head_actions = div().flex().items_center().gap(px(2.));
        if panel == ToolPanel::Monitor && self.frame_pump.key().is_some() {
            head_actions = head_actions
                .child(
                    icon_btn("monitor-float", "copy", p)
                        .tooltip(i18n::label("monitorFloat"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.frame_pump.placement() != MonitorPlacement::Floating
                                || !this.focus_float_window(cx)
                            {
                                this.handle_monitor_event(MonitorEvent::OpenFloat, cx);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    icon_btn("monitor-fullscreen", "maximize-2", p)
                        .tooltip(i18n::label("monitorFullscreen"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_monitor_fullscreen(cx);
                            cx.notify();
                        })),
                );
        }
        head_actions = head_actions.child(
            icon_btn("close-side-tool", "x", p)
                .tooltip(i18n::label("close"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_tool_panel(Some(window), cx);
                    cx.notify();
                })),
        );

        let ico = match panel {
            ToolPanel::UsbShell => "terminal",
            ToolPanel::Monitor => "eye",
            ToolPanel::Agent => "spark",
        };
        let mut body = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(p.surface)
            .child(panel_head(ico, title, p).child(head_actions));

        if let Some(d) = dut.as_ref() {
            body = body.child(
                div()
                    .px(px(14.))
                    .pb(px(6.))
                    .text_sm()
                    .text_color(p.muted)
                    .child(SharedString::from(d.name.clone())),
            );
            body = match panel {
                ToolPanel::UsbShell => body.child(self.render_side_usb_shell(d, p, window, cx)),
                ToolPanel::Monitor => body.child(self.render_side_monitor(d, p, cx)),
                ToolPanel::Agent => body.child(self.render_side_agent(d, p, cx)),
            };
        }

        body.into_any_element()
    }

    fn render_side_usb_shell(
        &mut self,
        dut: &DutConfig,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.side_panel.shell_focus_pending && !self.side_panel.adb_preview_active {
            self.side_panel.shell_focus_pending = false;
            if let Some(focus) = &self.side_panel.shell_focus {
                window.focus(focus, cx);
            }
        }
        let preview = self.side_panel.adb_preview_active;
        let tabs = div()
            .flex()
            .px(px(12.))
            .py(px(6.))
            .gap(px(6.))
            .child(
                btn(
                    "adb-shell-tab",
                    "Shell",
                    if preview {
                        BtnVariant::Tiny
                    } else {
                        BtnVariant::TinyPrimary
                    },
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.side_panel.adb_preview_active = false;
                    this.side_panel.shell_focus_pending = true;
                    cx.notify();
                })),
            )
            .child(
                btn(
                    "adb-preview-tab",
                    i18n::label("adbPreview"),
                    if preview {
                        BtnVariant::TinyPrimary
                    } else {
                        BtnVariant::Tiny
                    },
                    p,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.side_panel.adb_preview_active = true;
                    this.side_panel.last_adb_poll = None;
                    cx.notify();
                })),
            );

        let mut wrap = div().flex().flex_col().flex_1().min_h_0().child(tabs);
        if preview {
            let mut viewport = div()
                .relative()
                .flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .bg(p.term);
            if let Some(frame) = &self.side_panel.adb_frame {
                viewport = viewport.child(
                    img(frame.clone())
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                );
            } else {
                viewport = viewport.child(subtle(
                    self.side_panel
                        .adb_preview_error
                        .as_deref()
                        .unwrap_or_else(|| i18n::label("waitingForVideo")),
                    p,
                ));
            }
            return wrap.child(viewport).into_any_element();
        }

        let (font_family, font_size, _cell_width) = self.terminal_font_metrics(window);
        let row_height = terminal_row_height(font_size, window);
        let (cols, rows) = self.shell_grid_for(window);
        if self.side_panel.shell_open
            && self.is_live()
            && self.side_panel.shell_grid != Some((cols, rows))
            && self.core.usb_shell_resize(&dut.id, rows, cols).is_ok()
        {
            self.side_panel.shell_grid = Some((cols, rows));
        }

        let focus = self
            .side_panel
            .shell_focus
            .get_or_insert_with(|| cx.focus_handle())
            .clone();
        if self.side_panel.shell_focus_pending {
            self.side_panel.shell_focus_pending = false;
            window.focus(&focus, cx);
        }
        let focus_left = focus.clone();
        let focus_middle = focus.clone();
        let focus_right = focus.clone();
        let dut_left = dut.id.clone();
        let dut_middle = dut.id.clone();
        let dut_right = dut.id.clone();
        let dut_key = dut.id.clone();
        let dut_tab = dut.id.clone();
        let dut_back_tab = dut.id.clone();
        let bs_byte = serial_backspace_byte(self.settings.serial.backspace);
        let selection = self.side_panel.shell_selection;
        let copy_flash = self.side_panel.shell_copy_flash;
        let selection_colors = resolve_selection_colors(&self.settings.serial, p, self.theme_mode);
        let device_cursor_style = self
            .side_panel
            .shell_screen
            .as_ref()
            .and_then(|s| s.cursor_style);
        let cursor_visual = resolve_cursor_visual(
            &self.settings.serial,
            device_cursor_style,
            self.system_blink_ms,
            self.is_cursor_typing_solid(),
        );
        let dut_scroll = dut.id.clone();
        let weak_shell = cx.entity().downgrade();

        let mut term = div()
            .id("side-shell-terminal")
            .flex_1()
            .min_h_0()
            .bg(p.term)
            .text_color(p.term_fg)
            .font_family(font_family)
            .text_size(font_size)
            .line_height(row_height)
            .p(px(12.))
            .cursor_text()
            .overflow_y_scroll()
            .track_scroll(&self.side_panel.shell_scroll)
            .track_focus(&focus)
            .key_context(crate::terminal_panel::TERMINAL_KEY_CONTEXT)
            .on_action(
                cx.listener(move |this, _: &crate::terminal_panel::TerminalTab, _, cx| {
                    this.send_usb_shell_bytes(&dut_tab, b"\t", cx);
                    cx.notify();
                }),
            )
            .on_action(cx.listener(
                move |this, _: &crate::terminal_panel::TerminalBackTab, _, cx| {
                    this.send_usb_shell_bytes(&dut_back_tab, b"\x1b[Z", cx);
                    cx.notify();
                },
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, win, cx| {
                    if this.cancel_sticky_autoscroll() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    win.focus(&focus_left, cx);
                    this.begin_shell_selection(ev, win);
                    let _ = &dut_left;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, ev: &MouseDownEvent, win, cx| {
                    win.focus(&focus_middle, cx);
                    this.handle_viewport_middle_down(
                        WheelScrollTarget::SideShell,
                        &dut_middle,
                        ev.position,
                        row_height,
                        win,
                        cx,
                    );
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _: &MouseDownEvent, win, cx| {
                    if this.cancel_sticky_autoscroll() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    win.focus(&focus_right, cx);
                    if this.settings.serial.paste_on_right_click {
                        this.stop_selection_drag_scroll(WheelScrollTarget::SideShell);
                        this.side_panel.shell_selection = None;
                        this.side_panel.shell_selection_anchor = None;
                        this.paste_shell(&dut_right, cx);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                let k = &event.keystroke;
                let key = k.key.as_str();
                let ctrl = k.modifiers.control;
                let shift = k.modifiers.shift;
                let alt = k.modifiers.alt;

                if ctrl && (key == "=" || key == "+") {
                    this.adjust_font_size(0.5);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if ctrl && key == "-" {
                    this.adjust_font_size(-0.5);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if ctrl && key == "0" {
                    this.reset_font_size();
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                let copy_shortcut = (ctrl && shift && key.eq_ignore_ascii_case("c"))
                    || (k.modifiers.platform && !ctrl && !alt && key.eq_ignore_ascii_case("c"))
                    || (ctrl && !shift && !alt && key == "insert");
                let has_selection = this
                    .side_panel
                    .shell_selection
                    .is_some_and(|sel| !sel.is_empty());
                let smart_ctrl_c = ctrl
                    && !shift
                    && !alt
                    && !k.modifiers.platform
                    && key.eq_ignore_ascii_case("c")
                    && has_selection;
                if copy_shortcut || smart_ctrl_c {
                    let _ = this.copy_shell_selection(smart_ctrl_c, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                let paste_shortcut = (ctrl && key.eq_ignore_ascii_case("v"))
                    || (k.modifiers.platform && !ctrl && !alt && key.eq_ignore_ascii_case("v"))
                    || (shift && !ctrl && !alt && key == "insert");
                if paste_shortcut {
                    this.stop_selection_drag_scroll(WheelScrollTarget::SideShell);
                    this.side_panel.shell_selection = None;
                    this.side_panel.shell_selection_anchor = None;
                    this.paste_shell(&dut_key, cx);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }

                if let Some(bytes) =
                    usb_shell_key_bytes(k, this.side_panel.shell_screen.as_ref(), bs_byte)
                {
                    this.send_usb_shell_bytes(&dut_key, &bytes, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }));

        if let Some(screen) = &self.side_panel.shell_screen {
            let agent_highlight = active_agent_highlight(&self.compiled_highlight_rules);
            let shell_cols = self
                .side_panel
                .shell_grid
                .map(|(cols, _)| usize::from(cols));
            let start = screen.rows.len().saturating_sub(SHELL_MAX_VISIBLE_ROWS);
            for (vis_idx, row) in screen.rows[start..].iter().enumerate() {
                let abs_row = start + vis_idx;
                let logical = resolve_logical_line_highlight(
                    screen.rows.len(),
                    abs_row,
                    |i| screen.rows.get(i),
                    agent_highlight,
                    shell_cols,
                );
                let cursor_char = screen
                    .cursor_row
                    .and_then(|r| usize::try_from(r).ok())
                    .filter(|&r| r == abs_row)
                    .and(screen.cursor_char);
                let sel_range =
                    selection.and_then(|sel| sel.row_range(vis_idx, row.text.chars().count()));
                let flash_range = copy_flash.and_then(|flash| {
                    flash
                        .selection
                        .row_range(vis_idx, row.text.chars().count())
                        .map(|r| (r, flash.generation))
                });
                let (effective_range, flash_visual) = match (sel_range, flash_range) {
                    (Some(sel_r), Some((_, generation))) => (
                        Some(sel_r),
                        Some(CopyFlashVisual {
                            generation,
                            keep_selection: true,
                        }),
                    ),
                    (None, Some((flash_r, generation))) => (
                        Some(flash_r),
                        Some(CopyFlashVisual {
                            generation,
                            keep_selection: false,
                        }),
                    ),
                    (sel_r, None) => (sel_r, None),
                };
                let selection_visual = SelectionVisual {
                    colors: selection_colors,
                    flash: flash_visual,
                };
                term = term.child(render_snapshot_row_item(
                    vis_idx,
                    row,
                    logical.as_ref(),
                    cursor_char,
                    &self.compiled_highlight_rules,
                    effective_range,
                    selection_visual,
                    cursor_visual,
                    RowMatches::default(),
                    row_height,
                    font_size,
                    p,
                ));
            }
        } else if let Some(err) = &self.side_panel.shell_error {
            term = term.child(div().text_sm().text_color(p.red).child(err.clone()));
        } else {
            term = term.child(subtle(i18n::label("detectingDevices"), p));
        }

        wrap = wrap.child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(term)
                .child(
                    canvas(
                        |bounds, _, _| bounds,
                        move |bounds, _, window, _| {
                            let weak_inner = weak_shell.clone();
                            let dut_inner = dut_scroll.clone();
                            window.on_mouse_event(
                                move |event: &gpui_kit::ScrollEvent, phase, window, cx| {
                                    if phase != DispatchPhase::Capture
                                        || !bounds.contains(&event.position)
                                    {
                                        return;
                                    }
                                    let handled = weak_inner
                                        .update(cx, |this, cx| {
                                            this.handle_viewport_scroll(
                                                WheelScrollTarget::SideShell,
                                                &dut_inner,
                                                event,
                                                row_height,
                                                window,
                                                cx,
                                            )
                                        })
                                        .unwrap_or(false);
                                    if handled {
                                        cx.stop_propagation();
                                    }
                                },
                            );
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.side_panel.shell_scroll)
                            .id("side-shell-scrollbar")
                            .mode(ScrollbarMode::Always),
                    ),
                ),
        );
        if !self.side_panel.shell_open || self.side_panel.shell_stopped {
            let restart_dut = dut.id.clone();
            wrap = wrap.child(
                div().p(px(10.)).child(
                    btn(
                        "restart-shell",
                        i18n::label("reconnect"),
                        BtnVariant::Normal,
                        p,
                    )
                    .on_click(cx.listener(move |this, _, win, cx| {
                        this.start_usb_shell_for(&restart_dut, win, cx);
                        cx.notify();
                    })),
                ),
            );
        }
        wrap.into_any_element()
    }

    fn render_side_monitor(
        &self,
        dut: &DutConfig,
        p: &'static Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sources = bound_sources(dut);
        let active_src = self
            .side_panel
            .source
            .as_deref()
            .or_else(|| sources.first().map(|(k, _)| k.as_str()));
        let mut source_tabs = div().flex().flex_wrap().items_center().gap(px(6.));
        for (src_key, label) in &sources {
            let is_current = active_src == Some(src_key.as_str());
            let did = dut.id.clone();
            let sk = src_key.clone();
            source_tabs = source_tabs.child(
                btn(
                    src_key.clone(),
                    label.clone(),
                    if is_current {
                        BtnVariant::TinyPrimary
                    } else {
                        BtnVariant::Tiny
                    },
                    p,
                )
                .on_click(cx.listener(move |this, _, win, cx| {
                    this.start_monitor_source(&did, &sk, Some(win), cx);
                    cx.notify();
                })),
            );
        }

        let floating =
            self.frame_pump.placement() == MonitorPlacement::Floating && self.float_window_live(cx);
        let frame = self.frame_pump.frame();
        let notice = self.frame_pump.notice(Instant::now());
        let has_live_frame = frame.is_some();
        let has_fatal_notice = notice.as_ref().is_some_and(MonitorNotice::is_fatal);

        let shot_dut = dut.id.clone();
        let shot_src = active_src.map(str::to_owned);
        let rec_dut = dut.id.clone();
        let rec_src = active_src.map(str::to_owned);
        let ext_dut = dut.id.clone();
        let ext_src = active_src.map(str::to_owned);
        let recording = active_src.is_some_and(|src| self.side_panel.is_recording(&dut.id, src));
        let shot_disabled =
            active_src.is_none() || self.side_panel.screenshot_inflight || !has_live_frame;
        let rec_disabled = active_src.is_none()
            || self.side_panel.record_inflight
            || (!recording && has_fatal_notice);
        let ext_disabled = active_src.is_none() || self.side_panel.external_preview_inflight;

        let mut shot_btn = btn(
            "mon-screenshot",
            i18n::label("captureScreenshot"),
            BtnVariant::Tiny,
            p,
        )
        .loading(self.side_panel.screenshot_inflight)
        .disabled(shot_disabled);
        if !has_live_frame {
            shot_btn = shot_btn.tooltip(notice.as_ref().map_or_else(
                || i18n::label("waitingForVideo").to_owned(),
                MonitorNotice::text,
            ));
        }
        if let Some(src) = shot_src {
            shot_btn = shot_btn.on_click(cx.listener(move |this, _, _, cx| {
                this.trigger_monitor_screenshot(&shot_dut, &src, cx);
            }));
        }

        let mut rec_btn = btn(
            "mon-record",
            i18n::label(if recording {
                "stopRecording"
            } else {
                "recordVideo"
            }),
            if recording {
                BtnVariant::TinyPrimary
            } else {
                BtnVariant::Tiny
            },
            p,
        )
        .loading(self.side_panel.record_inflight)
        .disabled(rec_disabled);
        if let Some(src) = rec_src {
            rec_btn = rec_btn.on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_monitor_recording(&rec_dut, &src, cx);
            }));
        }

        let mut ext_btn = icon_btn("mon-external", "external-link", p)
            .tooltip(i18n::label("captureExternalPreview"))
            .disabled(ext_disabled);
        if let Some(src) = ext_src {
            ext_btn = ext_btn.on_click(cx.listener(move |this, _, _, cx| {
                this.open_monitor_external_preview(&ext_dut, &src, cx);
            }));
        }

        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(shot_btn)
            .child(rec_btn)
            .child(ext_btn);

        let mut viewport = div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded(px(8.))
            .bg(p.term);

        match (floating, notice, frame) {
            (true, _, _) => {
                viewport = viewport.child(subtle(i18n::label("monitorFloating"), p));
            }
            (false, Some(notice), frame) => {
                let status_color = if notice.is_fatal() { p.red } else { p.warn };
                let mut status = div().flex().items_center().gap(px(8.)).child(
                    div()
                        .min_w_0()
                        .text_sm()
                        .text_color(status_color)
                        .whitespace_normal()
                        .child(notice.text()),
                );
                if let Some((dut_id, source)) = notice.key.clone() {
                    status = status.child(
                        btn("monitor-retry", i18n::label("retry"), BtnVariant::Tiny, p).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.start_monitor_source(&dut_id, &source, Some(window), cx);
                            }),
                        ),
                    );
                }
                if let Some(frame) = frame {
                    viewport = viewport
                        .child(
                            img(frame)
                                .absolute()
                                .inset_0()
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        )
                        .child(
                            div()
                                .absolute()
                                .left(px(8.))
                                .right(px(8.))
                                .bottom(px(8.))
                                .p(px(8.))
                                .rounded(px(6.))
                                .bg(Rgba {
                                    a: 0.88,
                                    ..p.surface
                                })
                                .border_1()
                                .border_color(p.border)
                                .child(status),
                        );
                } else {
                    viewport = viewport.child(div().w_full().min_w_0().p(px(12.)).child(status));
                }
            }
            (false, None, Some(frame)) => {
                viewport = viewport.child(
                    img(frame)
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                );
            }
            (false, None, None) => {
                viewport = viewport.child(subtle(i18n::label("waitingForVideo"), p));
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.))
            .p(px(12.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .child(source_tabs)
                    .child(actions),
            )
            .child(viewport)
            .into_any_element()
    }

    fn render_side_agent(
        &mut self,
        dut: &DutConfig,
        p: &'static Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active_domain_id = self
            .active_agent_domain_id
            .clone()
            .or_else(|| dut.domain_id.clone())
            .unwrap_or_else(|| duthub_core::domain::ROOT_DOMAIN_ID.to_owned());
        let summary = self
            .agent_sessions
            .iter()
            .find(|s| s.domain_id == active_domain_id)
            .cloned();
        let status = summary.as_ref().map_or("stopped", |s| s.status.as_str());
        let running = status != "stopped";
        let start_id = active_domain_id.clone();
        let stop_id = active_domain_id.clone();

        let mut domain_switcher = div().flex().flex_wrap().items_center().gap(px(4.));
        if self.settings_ui.domains_cache.is_empty() {
            domain_switcher = domain_switcher.child(pill(i18n::label("rootDomainName"), p));
        } else {
            for dom in self
                .settings_ui
                .domains_cache
                .iter()
                .filter(|d| !d.is_isolated)
            {
                let id = dom.id.clone();
                let selected = id == active_domain_id;
                let label = if dom.is_root {
                    i18n::label("rootDomainName").to_owned()
                } else {
                    dom.name.clone()
                };
                domain_switcher = domain_switcher.child(
                    div()
                        .id(SharedString::from(format!("side-agent-dom-{}", dom.id)))
                        .px(px(7.))
                        .py(px(2.))
                        .rounded(px(99.))
                        .border_1()
                        .border_color(if selected { p.accent } else { p.line })
                        .bg(if selected { p.raised } else { p.bg })
                        .text_size(px(11.))
                        .text_color(if selected { p.text } else { p.muted })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.active_agent_domain_id = Some(id.clone());
                            this.refresh_agent();
                            cx.notify();
                        }))
                        .child(label),
                );
            }
        }

        let mut col = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(10.))
            .p(px(12.))
            .child(domain_switcher);

        if active_domain_id == duthub_core::domain::ISOLATED_DOMAIN_ID {
            col = col.child(subtle(i18n::label("dutAgentIsolatedHint"), p));
            return col.into_any_element();
        }

        col = col.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(pill(status, p))
                .child(
                    btn(
                        "side-agent-toggle",
                        i18n::label(if running {
                            "agentSessionStop"
                        } else {
                            "agentSessionStart"
                        }),
                        if running {
                            BtnVariant::Tiny
                        } else {
                            BtnVariant::TinyPrimary
                        },
                        p,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if running {
                            if let Err(err) = this.core.agent_session_stop(&stop_id) {
                                this.status_toast = Some(i18n::message(
                                    "domainOpFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        } else if let Err(err) = this.core.agent_session_start(&start_id) {
                            this.status_toast = Some(err.to_string());
                        }
                        this.refresh_agent();
                        cx.notify();
                    })),
                ),
        );

        if let Some(sandbox) = self.cached_sandbox_status(cx) {
            let tier = sandbox.tier.as_deref().unwrap_or(sandbox.backend.as_str());
            col = col.child(
                div()
                    .p(px(8.))
                    .rounded(px(6.))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(pill(&format!("OS Sandbox: {tier}"), p))
                    .child(subtle(&format_sandbox_status(&sandbox), p)),
            );
        }

        let mut list = div()
            .id("side-agent-transcript")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(8.))
            .rounded(px(6.))
            .bg(p.term)
            .border_1()
            .border_color(p.line)
            .flex()
            .flex_col()
            .gap(px(4.));

        if self.agent_transcript.is_empty() {
            list = list.child(subtle("No transcript messages yet.", p));
        } else {
            for entry in &self.agent_transcript {
                list = list.child(
                    div()
                        .text_size(px(11.5))
                        .font_family(MONO_FONT)
                        .text_color(p.term_fg)
                        .child(SharedString::from(format!(
                            "[{}] {}",
                            entry.kind, entry.text
                        ))),
                );
            }
        }
        col = col.child(list);

        col.into_any_element()
    }

    fn shell_visible_rows(&self) -> &[ScreenRow] {
        let Some(screen) = &self.side_panel.shell_screen else {
            return &[];
        };
        let start = screen.rows.len().saturating_sub(SHELL_MAX_VISIBLE_ROWS);
        &screen.rows[start..]
    }

    fn hit_test_shell_point_with_edge(
        &self,
        position: Point<Pixels>,
        edge: DragEdge,
        closest: bool,
        window: &Window,
    ) -> Option<TextPoint> {
        let rows = self.shell_visible_rows();
        if rows.is_empty() {
            return None;
        }
        let bounds = self.side_panel.shell_scroll.bounds();
        if bounds.size.height <= px(0.) {
            return None;
        }
        let offset = self.side_panel.shell_scroll.offset();
        let (font_family, font_size, _) = self.terminal_font_metrics(window);
        let row_height = terminal_row_height(font_size, window);
        let padding = px(SIDE_SHELL_PADDING_PX);
        let inner_height = (f32::from(bounds.size.height) - SIDE_SHELL_PADDING_PX * 2.0).max(0.0);
        // Match Rex out-of-bounds alignment: clamp row vertically to the visible edge
        // while keeping the pointer's live horizontal X coordinate mapped to a column.
        let row = match edge {
            DragEdge::Above(_) | DragEdge::Below(_) => edge_clamped_row(
                edge,
                f32::from(offset.y),
                inner_height,
                f32::from(row_height),
                rows.len(),
            )?,
            DragEdge::Inside => {
                let rel_y = f32::from(position.y - bounds.origin.y - padding) - f32::from(offset.y);
                match hit_test_row(rel_y, f32::from(row_height), rows.len())? {
                    RowHit::Above => 0,
                    RowHit::Below => rows.len() - 1,
                    RowHit::Row(row) => row,
                }
            }
        };
        let rel_x = position.x - bounds.origin.x - padding - offset.x;
        let col = terminal_col_for_x(
            &rows[row].text,
            rel_x,
            &font_family,
            font_size,
            closest,
            window,
        );
        Some(TextPoint { row, col })
    }

    fn hit_test_shell_point(
        &self,
        position: Point<Pixels>,
        closest: bool,
        window: &Window,
    ) -> Option<TextPoint> {
        self.hit_test_shell_point_with_edge(position, DragEdge::Inside, closest, window)
    }

    pub(crate) fn apply_shell_selection_drag_point(
        &mut self,
        position: Point<Pixels>,
        edge: DragEdge,
        window: &Window,
    ) -> bool {
        let Some(granularity) = self
            .side_panel
            .shell_selection
            .filter(|selection| selection.dragging)
            .map(|selection| selection.granularity)
        else {
            return false;
        };
        let closest = granularity == SelectionGranularity::Char;
        let Some(point) = self.hit_test_shell_point_with_edge(position, edge, closest, window)
        else {
            return false;
        };
        let row_text = self
            .shell_visible_rows()
            .get(point.row)
            .map_or_default(|row| row.text.clone());
        self.side_panel
            .shell_selection
            .as_mut()
            .is_some_and(|selection| selection.update(point, &row_text))
    }

    fn begin_shell_selection(&mut self, ev: &MouseDownEvent, window: &Window) {
        self.stop_selection_drag_scroll(WheelScrollTarget::SideShell);
        self.smooth_scroll_shell.active = false;
        let closest = ev.click_count <= 1;
        let Some(point) = self.hit_test_shell_point(ev.position, closest, window) else {
            self.side_panel.shell_selection = None;
            self.side_panel.shell_selection_anchor = None;
            return;
        };
        let row_text = self
            .shell_visible_rows()
            .get(point.row)
            .map_or_default(|row| row.text.clone());
        if ev.modifiers.shift && ev.click_count <= 1 {
            if let Some(sel) = self.side_panel.shell_selection.as_mut() {
                sel.dragging = true;
                let _ = sel.update(point, &row_text);
            } else if let Some(anchor) = self.side_panel.shell_selection_anchor {
                let mut sel = TerminalSelection::start_char(anchor);
                let _ = sel.update(point, &row_text);
                self.side_panel.shell_selection = Some(sel);
            } else {
                self.side_panel.shell_selection = Some(TerminalSelection::start_char(point));
                self.side_panel.shell_selection_anchor = Some(point);
            }
        } else {
            self.side_panel.shell_selection = Some(match ev.click_count {
                0 | 1 => TerminalSelection::start_char(point),
                2 => TerminalSelection::start_word(point.row, point.col, &row_text),
                _ => TerminalSelection::start_line(point.row, &row_text),
            });
            self.side_panel.shell_selection_anchor = Some(point);
        }
        self.side_panel.shell_copy_flash = None;
    }

    pub(crate) fn update_shell_selection(
        &mut self,
        position: Point<Pixels>,
        left_pressed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .side_panel
            .shell_selection
            .is_some_and(|selection| selection.dragging)
        {
            return;
        }
        if !left_pressed {
            self.finish_shell_selection(cx);
            return;
        }
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        let edge = self
            .selection_viewport_y_bounds(WheelScrollTarget::SideShell)
            .map_or(DragEdge::Inside, |(top, bottom)| {
                classify_drag_edge(f32::from(position.y), f32::from(top), f32::from(bottom))
            });
        if self.apply_shell_selection_drag_point(position, edge, window) {
            cx.notify();
        }
        self.sync_selection_drag_scroll(
            WheelScrollTarget::SideShell,
            &dut_id,
            position,
            edge,
            window,
            cx,
        );
    }

    pub(crate) fn finish_shell_selection(&mut self, cx: &mut Context<Self>) {
        self.stop_selection_drag_scroll(WheelScrollTarget::SideShell);
        let mut finished_non_empty = false;
        if let Some(selection) = self.side_panel.shell_selection.as_mut()
            && selection.dragging
        {
            selection.dragging = false;
            if selection.is_empty() {
                self.side_panel.shell_selection = None;
            } else {
                finished_non_empty = true;
            }
            if finished_non_empty && self.settings.serial.copy_on_select {
                let _ = self.copy_shell_selection(false, cx);
            }
            cx.notify();
        }
    }

    fn copy_shell_selection(&mut self, clear_after: bool, cx: &mut Context<Self>) -> bool {
        let Some(selection) = self
            .side_panel
            .shell_selection
            .filter(|selection| !selection.is_empty())
        else {
            return false;
        };
        let rows = self.shell_visible_rows();
        let Some(text) = selection.extract_text(rows.len(), |row| {
            rows.get(row).map(|item| Cow::Borrowed(item.text.as_str()))
        }) else {
            return false;
        };
        copy_text(cx, &text);
        if clear_after {
            self.side_panel.shell_selection = None;
        }
        if self.settings.serial.play_animation_on_copy {
            self.copy_flash_gen = self.copy_flash_gen.wrapping_add(1);
            let generation = self.copy_flash_gen;
            self.side_panel.shell_copy_flash = Some(CopyFlash {
                selection,
                generation,
            });
            cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(COPY_FLASH_DURATION + std::time::Duration::from_millis(40))
                    .await;
                // Ignore if the workbench entity was dropped before the timer fired.
                let _ = weak.update(cx, |this, cx| {
                    if this
                        .side_panel
                        .shell_copy_flash
                        .is_some_and(|flash| flash.generation == generation)
                    {
                        this.side_panel.shell_copy_flash = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        true
    }

    pub(crate) fn paste_shell(&mut self, dut_id: &str, cx: &mut Context<Self>) {
        if !self.is_live() || !self.side_panel.shell_open {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let bracketed_paste = self
            .side_panel
            .shell_screen
            .as_ref()
            .is_some_and(|screen| screen.bracketed_paste);
        let Some(bytes) = prepare_paste_bytes(
            &text,
            bracketed_paste,
            self.settings.serial.trim_trailing_whitespace_on_paste,
        ) else {
            return;
        };
        if self.settings.terminal.jump_to_latest {
            self.smooth_scroll_shell.active = false;
            self.side_panel.shell_scroll.scroll_to_bottom();
        }
        let _ = self.core.usb_shell_write(dut_id, &bytes);
        self.poll_usb_shell_screen(dut_id);
    }
    fn send_usb_shell_bytes(&mut self, dut_id: &str, bytes: &[u8], cx: &mut Context<Self>) {
        self.note_terminal_key_input(cx);
        self.stop_selection_drag_scroll(WheelScrollTarget::SideShell);
        self.side_panel.shell_selection = None;
        self.side_panel.shell_selection_anchor = None;
        self.side_panel.shell_copy_flash = None;
        if self.settings.terminal.jump_to_latest {
            self.smooth_scroll_shell.active = false;
            self.side_panel.shell_scroll.scroll_to_bottom();
        }
        let _ = self.core.usb_shell_write(dut_id, bytes);
        self.poll_usb_shell_screen(dut_id);
    }
}

/// Map a GPUI [`Keystroke`] to the byte sequence expected by an interactive PTY shell.
#[must_use]
pub fn usb_shell_key_bytes(
    k: &Keystroke,
    screen: Option<&ScreenSnapshot>,
    bs_byte: u8,
) -> Option<Vec<u8>> {
    if k.modifiers.alt || k.modifiers.platform {
        return None;
    }
    let key = k.key.as_str();
    if k.modifiers.control {
        if let [b] = key.as_bytes() {
            let lower = b.to_ascii_lowercase();
            if lower.is_ascii_lowercase() {
                return Some(vec![lower - b'a' + 1]);
            }
        }
        return match key {
            "space" | "@" => Some(vec![0x00]),
            "[" => Some(vec![0x1b]),
            "\\" => Some(vec![0x1c]),
            "]" => Some(vec![0x1d]),
            "^" => Some(vec![0x1e]),
            "_" => Some(vec![0x1f]),
            _ => None,
        };
    }
    let app_cursor = screen.is_some_and(|s| s.application_cursor);
    let arrow = arrow_escape_prefix(app_cursor);
    match key {
        "enter" => Some(vec![b'\r']),
        "backspace" => Some(vec![bs_byte]),
        "tab" => Some(if k.modifiers.shift {
            b"\x1b[Z".to_vec()
        } else {
            vec![b'\t']
        }),
        "escape" => Some(vec![0x1b]),
        "delete" => Some(b"\x1b[3~".to_vec()),
        "pageup" => Some(b"\x1b[5~".to_vec()),
        "pagedown" => Some(b"\x1b[6~".to_vec()),
        "up" => Some(vec![0x1b, arrow, b'A']),
        "down" => Some(vec![0x1b, arrow, b'B']),
        "right" => Some(vec![0x1b, arrow, b'C']),
        "left" => Some(vec![0x1b, arrow, b'D']),
        "home" => Some(vec![0x1b, arrow, b'H']),
        "end" => Some(vec![0x1b, arrow, b'F']),
        _ => k
            .key_char
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec())
            .or_else(|| (key == "space").then(|| b" ".to_vec())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Modifiers;

    fn key(name: &str, key_char: Option<&str>, control: bool) -> Keystroke {
        Keystroke {
            modifiers: Modifiers {
                control,
                ..Modifiers::default()
            },
            key: name.to_owned(),
            key_char: key_char.map(str::to_owned),
        }
    }

    #[test]
    fn usb_shell_key_bytes_handles_pty_enter_ctrl_c_arrows_and_text() {
        assert_eq!(
            usb_shell_key_bytes(&key("enter", None, false), None, 0x7f),
            Some(vec![b'\r'])
        );
        assert_eq!(
            usb_shell_key_bytes(&key("c", Some("c"), true), None, 0x7f),
            Some(vec![0x03])
        );
        assert_eq!(
            usb_shell_key_bytes(&key("a", Some("a"), false), None, 0x7f),
            Some(b"a".to_vec())
        );
        assert_eq!(
            usb_shell_key_bytes(&key("space", None, false), None, 0x7f),
            Some(b" ".to_vec())
        );
        let app_screen = ScreenSnapshot {
            application_cursor: true,
            ..ScreenSnapshot::default()
        };
        assert_eq!(
            usb_shell_key_bytes(&key("up", None, false), Some(&app_screen), 0x7f),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            usb_shell_key_bytes(&key("delete", None, false), None, 0x7f),
            Some(b"\x1b[3~".to_vec())
        );
    }

    #[test]
    fn bound_sources_includes_dynamic_devices_and_respects_enabled_flag() {
        use duthub_core::model::{
            AdbConfig, CaptureDevice, CaptureInput, DutA2aConfig, DutMediaConfig, FlashConfig,
            HidConfig, McpConfig, OpenOcdConfig, RelayConfig, SerialConfig,
        };

        let mut dut = DutConfig {
            id: "dut-media".into(),
            name: "Media DUT".into(),
            domain_id: None,
            serial: SerialConfig {
                host: "local".into(),
                port: "COM1".into(),
                baud: 115_200,
                format: "8N1".into(),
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
            media: DutMediaConfig {
                enabled: Some(true),
                devices: vec![CaptureDevice {
                    id: 42,
                    input: CaptureInput {
                        video: "HDMI Capture".into(),
                        ..CaptureInput::default()
                    },
                }],
                ..DutMediaConfig::default()
            },
            heartbeat: duthub_core::heartbeat::HeartbeatConfig::default(),
            openocd: OpenOcdConfig::default(),
            hid: HidConfig::default(),
        };

        assert_eq!(
            bound_sources(&dut),
            vec![("capture-42".to_owned(), "Capture 1".to_owned())]
        );

        dut.media.enabled = Some(false);
        assert_eq!(bound_sources(&dut), [] as [(String, String); 0]);
    }

    #[test]
    fn hiding_monitor_for_float_only_hides_the_monitor_panel() {
        let mut state = SidePanelState {
            visible: Some(ToolPanel::Monitor),
            ..SidePanelState::default()
        };
        state.hide_monitor_for_float();
        assert_eq!(state.visible, None);

        state.visible = Some(ToolPanel::Agent);
        state.hide_monitor_for_float();
        assert_eq!(state.visible, Some(ToolPanel::Agent));
    }

    #[test]
    fn recording_sources_tracks_per_source_and_syncs_from_daemon_statuses() {
        let mut state = SidePanelState::default();
        state.recording_sources.insert(
            ("dut-a".to_owned(), "hdmi".to_owned()),
            Some("a.ts".to_owned()),
        );
        state.recording_sources.insert(
            ("dut-b".to_owned(), "camera".to_owned()),
            Some("b.ts".to_owned()),
        );
        assert!(state.is_recording("dut-a", "hdmi"));
        assert!(!state.is_recording("dut-a", "camera"));
        assert!(state.is_any_recording());

        let statuses = vec![
            MediaStreamStatusDto {
                dut_id: "dut-a".to_owned(),
                source: "hdmi".to_owned(),
                url: "http://127.0.0.1:1/live.ts".to_owned(),
                ready: true,
                ended: false,
                recording: true,
                status: "capturing".to_owned(),
            },
            MediaStreamStatusDto {
                dut_id: "dut-b".to_owned(),
                source: "camera".to_owned(),
                url: "http://127.0.0.1:2/live.ts".to_owned(),
                ready: false,
                ended: true,
                recording: true,
                status: "ended".to_owned(),
            },
            MediaStreamStatusDto {
                dut_id: "dut-c".to_owned(),
                source: "hdmi".to_owned(),
                url: "http://127.0.0.1:3/live.ts".to_owned(),
                ready: true,
                ended: false,
                recording: true,
                status: "capturing".to_owned(),
            },
        ];
        state.sync_recording_statuses(&statuses);
        assert_eq!(
            state
                .recording_sources
                .get(&("dut-a".to_owned(), "hdmi".to_owned())),
            Some(&Some("a.ts".to_owned())),
            "active recording preserves local path"
        );
        assert!(!state.is_recording("dut-b", "camera"));
        assert!(state.is_recording("dut-c", "hdmi"));
    }

    #[test]
    fn reset_for_target_switch_clears_recording_and_inflight_flags() {
        let mut state = SidePanelState {
            screenshot_inflight: true,
            record_inflight: true,
            external_preview_inflight: true,
            ..SidePanelState::default()
        };
        state
            .recording_sources
            .insert(("dut-a".to_owned(), "hdmi".to_owned()), None);
        assert!(state.is_any_recording());
        state.clear_transient_media_state();
        assert!(!state.is_any_recording());
        assert!(!state.screenshot_inflight);
        assert!(!state.record_inflight);
        assert!(!state.external_preview_inflight);
    }
}
