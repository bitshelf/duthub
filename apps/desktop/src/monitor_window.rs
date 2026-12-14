//! 30 fps daemon-backed HDMI/Camera frame pump and borderless `WS_EX_TOPMOST` float window.
//!
//! `FramePump` pulls compressed JPEG frames from `CoreHandle::media_frame` at ~33 ms (~30 fps)
//! on a background executor task, decodes off-thread into BGRA `RenderImage`s, drops replaced
//! textures via `App::drop_image` (preventing multi-window sprite atlas leaks), and mirrors new
//! frames into [`FloatMonitor`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Context, Div, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Render, RenderImage, Rgba, SharedString, Stateful, StatefulInteractiveElement,
    Styled, StyledImage, WeakEntity, Window, WindowControlArea, WindowKind, WindowOptions, div,
    img, open_window, px, size,
};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder as _};

use crate::capture_ui::{MonitorAction, MonitorEvent, MonitorPlacement, next};
use crate::core_handle::CoreHandle;
use crate::i18n;
use crate::icons::icon;
use crate::side_panel::ToolPanel;
use crate::theme::Palette;
use crate::tray::set_window_topmost;
use crate::workbench::Workbench;

/// Interval between background frame polls (~30 fps).
const FRAME_POLL_INTERVAL: Duration = Duration::from_millis(33);
/// First-frame grace before the UI reports "no signal"; matches the daemon's
/// own 10 s window before it labels an opened device as having no signal.
const FIRST_FRAME_GRACE: Duration = Duration::from_secs(10);
/// A live 30 fps sampler that stops delivering for this long is reported as
/// stalled.
const FRAME_STALL_AFTER: Duration = Duration::from_secs(3);
/// A successful poll within this window keeps a stall notice meaningful; a slow
/// RPC is not a device stall.
const POLL_HEALTHY_WINDOW: Duration = Duration::from_secs(2);

/// Why the monitor view has no live picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorNoticeKind {
    /// The start request or the frame RPC failed.
    Fatal,
    /// No frame arrived within the first-frame grace.
    NoSignal,
    /// Frames stopped after at least one decoded frame.
    Stalled,
}

/// User-facing monitor state that survives a stream release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorNotice {
    pub kind: MonitorNoticeKind,
    pub detail: Option<String>,
    /// Stream the notice belongs to, used by the retry action.
    pub key: Option<(String, String)>,
}

impl MonitorNotice {
    /// Localized message for the docked panel and the float window.
    #[must_use]
    pub fn text(&self) -> String {
        match self.kind {
            MonitorNoticeKind::Fatal => i18n::message(
                "monitorPreviewError",
                &[("error", self.detail.as_deref().unwrap_or_default())],
            ),
            MonitorNoticeKind::NoSignal => i18n::label("monitorNoSignal").to_owned(),
            MonitorNoticeKind::Stalled => i18n::label("monitorStalled").to_owned(),
        }
    }

    /// Whether the notice replaces the picture instead of annotating it.
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        matches!(self.kind, MonitorNoticeKind::Fatal)
    }
}

/// Decode an encoded JPEG or PNG frame buffer into a BGRA GPUI [`RenderImage`] safely.
pub fn decode_render_image(
    bytes: &[u8],
    format: image::ImageFormat,
    max_dim: Option<u32>,
) -> Result<Arc<RenderImage>, String> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(80 * 1024 * 1024);
    reader.limits(limits);
    let decoded = reader.decode().map_err(|err| err.to_string())?;
    let mut pixels = match max_dim {
        Some(limit) => decoded.thumbnail(limit, limit).into_rgba8(),
        None => decoded.into_rgba8(),
    };
    // GPUI RenderImage expects BGRA pixel order on desktop GPUs.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(smallvec::smallvec![
        image::Frame::new(pixels)
    ])))
}

/// Decode a base64 JPEG payload returned by `media.frame` into [`RenderImage`].
pub fn decode_jpeg_base64(jpeg_base64: &str) -> Result<Arc<RenderImage>, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(jpeg_base64)
        .map_err(|err| err.to_string())?;
    decode_render_image(&raw, image::ImageFormat::Jpeg, None)
}

/// Encode a top-down BGRA8 pixel buffer into a fast RGB8 PNG payload.
pub(crate) fn encode_bgra_to_fast_png(
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("screenshot dimensions must be non-zero".to_owned());
    }
    let pixel_count = usize::try_from(width)
        .map_err(|_| "screenshot width exceeds usize::MAX".to_owned())?
        .checked_mul(
            usize::try_from(height)
                .map_err(|_| "screenshot height exceeds usize::MAX".to_owned())?,
        )
        .ok_or_else(|| "screenshot pixel count overflows usize".to_owned())?;
    let bgra_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| "screenshot byte size overflows usize".to_owned())?;
    if bgra.len() != bgra_len {
        return Err(format!(
            "screenshot buffer length {} does not match {width}x{height} ({bgra_len} bytes)",
            bgra.len()
        ));
    }
    let rgb_len = pixel_count
        .checked_mul(3)
        .ok_or_else(|| "screenshot RGB byte size overflows usize".to_owned())?;
    let mut rgb = Vec::with_capacity(rgb_len);
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut png = Vec::with_capacity(rgb_len / 4);
    let encoder = PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(&rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|err| format!("failed to encode screenshot PNG: {err}"))?;
    Ok(png)
}

/// Single owner of active capture preview state and decoded frame textures across windows.
pub struct FramePump {
    frame: Option<Arc<RenderImage>>,
    notice: Option<MonitorNotice>,
    key: Option<(String, String)>,
    after_seq: u64,
    generation: u64,
    placement: MonitorPlacement,
    float: Option<WeakEntity<FloatMonitor>>,
    pump_running: bool,
    screenshot_copy_inflight: bool,
    attached_at: Option<Instant>,
    last_frame_at: Option<Instant>,
    last_poll_ok_at: Option<Instant>,
}

impl std::fmt::Debug for FramePump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FramePump")
            .field("key", &self.key)
            .field("after_seq", &self.after_seq)
            .field("placement", &self.placement)
            .field("has_frame", &self.frame.is_some())
            .field("has_notice", &self.notice.is_some())
            .field("pump_running", &self.pump_running)
            .field("screenshot_copy_inflight", &self.screenshot_copy_inflight)
            .finish_non_exhaustive()
    }
}

impl Default for FramePump {
    fn default() -> Self {
        Self {
            frame: None,
            notice: None,
            key: None,
            after_seq: 0,
            generation: 0,
            placement: MonitorPlacement::Docked,
            float: None,
            pump_running: false,
            screenshot_copy_inflight: false,
            attached_at: None,
            last_frame_at: None,
            last_poll_ok_at: None,
        }
    }
}

impl FramePump {
    /// Start tracking `(dut_id, source)` and clear any stale texture.
    pub fn attach(
        &mut self,
        cx: &mut Context<Workbench>,
        window: Option<&mut Window>,
        dut_id: String,
        source: String,
    ) -> u64 {
        self.drop_frame(cx, window);
        self.key = Some((dut_id, source));
        self.after_seq = 0;
        self.notice = None;
        self.attached_at = Some(Instant::now());
        self.last_frame_at = None;
        self.last_poll_ok_at = None;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    #[must_use]
    pub fn frame(&self) -> Option<Arc<RenderImage>> {
        self.frame.clone()
    }

    /// Explicit notice, or a timeout-derived one for the current stream.
    #[must_use]
    pub fn notice(&self, now: Instant) -> Option<MonitorNotice> {
        if let Some(notice) = &self.notice {
            return Some(notice.clone());
        }
        let attached = self.attached_at?;
        if let Some(last_frame) = self.last_frame_at {
            let since_frame = now.saturating_duration_since(last_frame);
            let poll_healthy = self
                .last_poll_ok_at
                .is_some_and(|last| now.saturating_duration_since(last) <= POLL_HEALTHY_WINDOW);
            if since_frame >= FRAME_STALL_AFTER && poll_healthy {
                return Some(MonitorNotice {
                    kind: MonitorNoticeKind::Stalled,
                    detail: None,
                    key: self.key.clone(),
                });
            }
        } else if now.saturating_duration_since(attached) >= FIRST_FRAME_GRACE {
            return Some(MonitorNotice {
                kind: MonitorNoticeKind::NoSignal,
                detail: None,
                key: self.key.clone(),
            });
        }
        None
    }

    pub fn set_notice(&mut self, notice: Option<MonitorNotice>) {
        self.notice = notice;
    }

    pub fn mark_poll_ok(&mut self) {
        self.last_poll_ok_at = Some(Instant::now());
    }

    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether `generation` still owns the stream for `key`.
    #[must_use]
    pub fn is_current(&self, generation: u64, key: &(String, String)) -> bool {
        self.generation == generation && self.key.as_ref() == Some(key)
    }

    #[must_use]
    pub fn float_handle(&self) -> Option<WeakEntity<FloatMonitor>> {
        self.float.clone()
    }

    #[must_use]
    pub fn key(&self) -> Option<&(String, String)> {
        self.key.as_ref()
    }

    #[must_use]
    pub const fn placement(&self) -> MonitorPlacement {
        self.placement
    }

    pub const fn set_placement(&mut self, placement: MonitorPlacement) {
        self.placement = placement;
    }

    pub fn set_float(&mut self, float: Option<WeakEntity<FloatMonitor>>) {
        self.float = float;
    }

    /// Clear stream ownership and drop any decoded image across all windows.
    ///
    /// A pending notice survives: the error that caused the release must stay
    /// visible until the next attach or the user dismisses it.
    pub fn clear(&mut self, cx: &mut Context<Workbench>, window: Option<&mut Window>) {
        self.key = None;
        self.after_seq = 0;
        self.attached_at = None;
        self.last_frame_at = None;
        self.last_poll_ok_at = None;
        self.generation = self.generation.wrapping_add(1);
        self.pump_running = false;
        self.drop_frame(cx, window);
    }

    fn apply_frame(&mut self, cx: &mut Context<Workbench>, seq: u64, frame: Arc<RenderImage>) {
        let now = Instant::now();
        self.after_seq = seq;
        self.notice = None;
        self.last_frame_at = Some(now);
        self.last_poll_ok_at = Some(now);
        if let Some(old) = self.frame.replace(frame.clone()) {
            cx.drop_image(old, None);
        }
        if let Some(float) = &self.float {
            let _ = float.update(cx, |view, cx| {
                view.set_frame(frame);
                cx.notify();
            });
        }
    }

    fn drop_frame(&mut self, cx: &mut Context<Workbench>, window: Option<&mut Window>) {
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, window);
        }
    }
}

/// Handle to the single borderless HDMI/Camera float window.
#[derive(Debug)]
pub struct FloatWindow {
    pub handle: AnyWindowHandle,
}

/// Content view rendered inside the borderless `WS_EX_TOPMOST` monitor window.
pub struct FloatMonitor {
    frame: Option<Arc<RenderImage>>,
    notice: Option<MonitorNotice>,
    feedback: Option<(String, bool)>,
    feedback_seq: u64,
    p: &'static Palette,
    topmost: bool,
    workbench: WeakEntity<Workbench>,
}

impl std::fmt::Debug for FloatMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FloatMonitor")
            .field("topmost", &self.topmost)
            .field("has_frame", &self.frame.is_some())
            .field("has_notice", &self.notice.is_some())
            .field("has_feedback", &self.feedback.is_some())
            .finish_non_exhaustive()
    }
}

impl FloatMonitor {
    #[must_use]
    pub fn new(
        frame: Option<Arc<RenderImage>>,
        notice: Option<MonitorNotice>,
        p: &'static Palette,
        topmost: bool,
        workbench: WeakEntity<Workbench>,
    ) -> Self {
        Self {
            frame,
            notice,
            feedback: None,
            feedback_seq: 0,
            p,
            topmost,
            workbench,
        }
    }

    fn set_frame(&mut self, frame: Arc<RenderImage>) {
        self.frame = Some(frame);
    }

    /// Update the status line; returns whether it changed.
    fn set_notice(&mut self, notice: Option<MonitorNotice>) -> bool {
        if self.notice == notice {
            return false;
        }
        self.notice = notice;
        true
    }

    /// Update the palette pushed from `Workbench`; returns whether it changed.
    fn set_palette(&mut self, p: &'static Palette) -> bool {
        if std::ptr::eq(self.p, p) {
            return false;
        }
        self.p = p;
        true
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn palette(&self) -> &'static Palette {
        self.p
    }

    fn show_feedback(&mut self, text: String, is_error: bool, cx: &mut Context<Self>) {
        self.feedback_seq = self.feedback_seq.wrapping_add(1);
        let seq = self.feedback_seq;
        self.feedback = Some((text, is_error));
        cx.notify();
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = weak.update(cx, |this, cx| {
                if this.feedback_seq == seq {
                    this.feedback = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn capture_screenshot(&self, cx: &mut Context<Self>) {
        if let Some(wb) = self.workbench.upgrade() {
            wb.update(cx, |this, cx| {
                this.copy_monitor_screenshot(None, cx);
                cx.notify();
            });
        }
    }

    fn toggle_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_top = !self.topmost;
        if let Err(err) = set_window_topmost(window, next_top) {
            tracing::warn!(%err, "failed to toggle HDMI float window topmost");
            return;
        }
        self.topmost = next_top;
        if let Some(wb) = self.workbench.upgrade() {
            wb.update(cx, |this, _| this.monitor_topmost = next_top);
        }
        cx.notify();
    }

    fn redock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(wb) = self.workbench.upgrade() {
            wb.update(cx, Workbench::prepare_redock);
        }
        window.remove_window();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // `remove_window` does not emit `on_window_should_close`, so notify the
        // workbench explicitly before destroying the window. Otherwise monitor
        // placement stays `Floating` and the stale handle blocks reopening.
        if let Some(wb) = self.workbench.upgrade() {
            wb.update(cx, Workbench::on_float_window_closed);
        }
        window.remove_window();
    }
}

const DRAG_EDGE: f32 = 8.;
const CONTROL_MARGIN: f32 = 10.;
const CONTROL_PAD: f32 = 3.;
const CONTROL_BUTTON: f32 = 26.;
const CONTROL_GAP: f32 = 2.;
const CONTROL_COUNT: f32 = 5.;

fn float_icon_button(
    id: &'static str,
    icon_name: &'static str,
    active: bool,
    p: &Palette,
) -> Stateful<Div> {
    let icon_color = if active { p.accent } else { p.text };
    let active_bg = if active {
        p.accent_weak
    } else {
        Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        }
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .w(px(CONTROL_BUTTON))
        .h(px(CONTROL_BUTTON))
        .rounded(px(6.))
        .bg(active_bg)
        .cursor_pointer()
        .hover(|style| style.bg(p.hover))
        .child(icon(icon_name).size(px(15.)).text_color(icon_color))
}

impl Render for FloatMonitor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Never read `self.workbench` during `render`: `App::open_window` draws the
        // initial frame synchronously while `Workbench` is still leased by the click
        // handler that opened the float window. Theme changes are pushed via
        // `Workbench::sync_float_palette`.
        let p = self.p;
        let hud_bg = Rgba {
            a: 0.88,
            ..p.surface
        };
        let fullscreen_icon = if window.is_fullscreen() {
            "shrink"
        } else {
            "maximize-2"
        };
        let pill_width =
            CONTROL_PAD * 2. + CONTROL_BUTTON * CONTROL_COUNT + CONTROL_GAP * (CONTROL_COUNT - 1.);
        let pill_height = CONTROL_PAD * 2. + CONTROL_BUTTON;
        let top_band_height = CONTROL_MARGIN + pill_height + DRAG_EDGE;
        let top_band_right = CONTROL_MARGIN + pill_width + DRAG_EDGE;

        let controls = div()
            .absolute()
            .top(px(CONTROL_MARGIN))
            .right(px(CONTROL_MARGIN))
            .flex()
            .items_center()
            .gap(px(CONTROL_GAP))
            .p(px(CONTROL_PAD))
            .rounded(px(8.))
            .bg(hud_bg)
            .border_1()
            .border_color(p.border)
            .opacity(0.0)
            .group_hover("float-monitor", |style| style.opacity(1.0))
            .child(
                float_icon_button("float-screenshot", "camera", false, p)
                    .on_click(cx.listener(|this, _, _, cx| this.capture_screenshot(cx))),
            )
            .child(
                float_icon_button("float-topmost", "pin", self.topmost, p)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_topmost(window, cx))),
            )
            .child(
                float_icon_button("float-redock", "panel-right", false, p)
                    .on_click(cx.listener(|this, _, window, cx| this.redock(window, cx))),
            )
            .child(
                float_icon_button("float-fullscreen", fullscreen_icon, false, p).on_click(
                    cx.listener(|_, _, window, cx| {
                        window.toggle_fullscreen();
                        cx.notify();
                    }),
                ),
            )
            .child(
                float_icon_button("float-close", "x", false, p)
                    .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
            );

        let notice = self.notice.as_ref();
        let content = if let Some(frame) = &self.frame {
            img(frame.clone())
                .absolute()
                .inset_0()
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            let (text, color) = notice.map_or_else(
                || (i18n::label("waitingForVideo").to_owned(), p.muted),
                |notice| {
                    (
                        notice.text(),
                        if notice.is_fatal() { p.red } else { p.warn },
                    )
                },
            );
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        let status = notice.filter(|_| self.frame.is_some()).map(|notice| {
            div()
                .absolute()
                .left(px(DRAG_EDGE))
                .right(px(DRAG_EDGE))
                .bottom(px(DRAG_EDGE))
                .p(px(6.))
                .rounded(px(4.))
                .bg(hud_bg)
                .border_1()
                .border_color(p.border)
                .text_size(px(11.))
                .text_color(if notice.is_fatal() { p.red } else { p.warn })
                .child(notice.text())
        });

        let drag_top = div()
            .absolute()
            .top_0()
            .left(px(DRAG_EDGE))
            .right(px(top_band_right))
            .h(px(top_band_height))
            .window_control_area(WindowControlArea::Drag);
        let drag_body = div()
            .absolute()
            .top(px(top_band_height))
            .left(px(DRAG_EDGE))
            .right(px(DRAG_EDGE))
            .bottom(px(DRAG_EDGE))
            .window_control_area(WindowControlArea::Drag);

        let feedback_pill = self.feedback.as_ref().map(|(text, is_error)| {
            div()
                .absolute()
                .top(px(CONTROL_MARGIN))
                .left(px(CONTROL_MARGIN))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(6.))
                .bg(hud_bg)
                .border_1()
                .border_color(p.border)
                .text_size(px(11.))
                .text_color(if *is_error { p.red } else { p.text })
                .child(SharedString::from(text.clone()))
        });

        let mut root = div()
            .relative()
            .size_full()
            .bg(p.term)
            .group("float-monitor")
            .child(content)
            .child(drag_top)
            .child(drag_body)
            .child(controls);
        if let Some(pill) = feedback_pill {
            root = root.child(pill);
        }
        if let Some(status) = status {
            root = root.child(status);
        }
        root
    }
}

impl Workbench {
    pub(crate) fn spawn_frame_pump_if_needed(&mut self, cx: &mut Context<Self>) {
        if self.frame_pump.pump_running || self.frame_pump.key().is_none() {
            return;
        }
        self.frame_pump.pump_running = true;
        let core: Arc<CoreHandle> = self.core.clone();
        cx.spawn(async move |weak, cx| {
            loop {
                cx.background_executor().timer(FRAME_POLL_INTERVAL).await;
                let request = weak
                    .update(cx, |this, _| {
                        this.frame_pump.key().cloned().map(|(d, s)| {
                            (d, s, this.frame_pump.after_seq, this.frame_pump.generation)
                        })
                    })
                    .ok()
                    .flatten();
                let Some((dut_id, source, after_seq, generation)) = request else {
                    let _ = weak.update(cx, |this, _| {
                        this.frame_pump.pump_running = false;
                    });
                    break;
                };
                let c = core.clone();
                let fetched = cx
                    .background_executor()
                    .spawn(async move {
                        let dto = c
                            .media_frame(&dut_id, Some(&source), after_seq)
                            .map_err(|e| e.to_string())?;
                        if !dto.changed || dto.jpeg_base64.is_empty() {
                            return Ok::<_, String>(None);
                        }
                        let image = decode_jpeg_base64(&dto.jpeg_base64)?;
                        Ok(Some((dto.seq, image)))
                    })
                    .await;

                let keep_going = weak
                    .update(cx, |this, cx| {
                        if this.frame_pump.generation != generation
                            || this.frame_pump.key().is_none()
                        {
                            this.frame_pump.pump_running = false;
                            // A newer attach may be waiting for a pump; hand off
                            // instead of leaving the stream unpolled.
                            this.spawn_frame_pump_if_needed(cx);
                            return false;
                        }
                        match fetched {
                            Ok(Some((seq, image))) => {
                                this.frame_pump.apply_frame(cx, seq, image);
                                cx.notify();
                            }
                            Ok(None) => {
                                this.frame_pump.mark_poll_ok();
                            }
                            Err(err) => {
                                let key = this.frame_pump.key().cloned();
                                this.frame_pump.set_notice(Some(MonitorNotice {
                                    kind: MonitorNoticeKind::Fatal,
                                    detail: Some(err),
                                    key,
                                }));
                                this.handle_monitor_event(MonitorEvent::PreviewFailed, cx);
                                this.frame_pump.pump_running = false;
                                return false;
                            }
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn handle_monitor_event(&mut self, event: MonitorEvent, cx: &mut Context<Self>) {
        if matches!(event, MonitorEvent::PreviewFailed) {
            // This event closes the float window; show the notice in the docked
            // panel instead of leaving the user with no visible feedback.
            self.side_panel.visible = Some(ToolPanel::Monitor);
            if let Some((dut_id, source)) = self.frame_pump.key().cloned() {
                self.side_panel.dut_id = Some(dut_id);
                self.side_panel.source = Some(source);
            }
        }
        let (placement, action) = next(self.frame_pump.placement(), event);
        self.frame_pump.set_placement(placement);
        for step in action.steps() {
            match *step {
                MonitorAction::OpenFloatWindow => self.open_float_window(cx),
                MonitorAction::CloseFloatWindow => self.close_float_window(cx),
                MonitorAction::FocusMainWindow => self.focus_main_window(cx),
                MonitorAction::StopPreview => self.release_monitor(None, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    pub(crate) fn release_monitor(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.frame_pump.placement() == MonitorPlacement::Floating {
            if !self.quitting && self.float_window_live(cx) {
                return;
            }
            // Self-heal a stale `Floating` placement whose window is already gone
            // so the capture stream can be released instead of leaking.
            self.float_window = None;
            self.frame_pump.set_float(None);
            self.frame_pump.set_placement(MonitorPlacement::Docked);
        }
        if let Some((dut_id, source)) = self.frame_pump.key().cloned() {
            let _ = self.core.spawn_media_stop(&dut_id, Some(&source), false);
            if self.prewarm.is_warm(&(dut_id, source)) {
                self.prewarm.warm = None;
            }
        }
        self.frame_pump.clear(cx, window);
    }

    /// Whether the tracked float window still exists in the application.
    pub(crate) fn float_window_live(&self, cx: &App) -> bool {
        self.float_window.as_ref().is_some_and(|float| {
            cx.windows()
                .iter()
                .any(|window| window.window_id() == float.handle.window_id())
        })
    }

    /// Push the current monitor notice into the float window; the float only
    /// repaints on frame updates otherwise.
    pub(crate) fn sync_float_notice(&mut self, cx: &mut Context<Self>) {
        if !self.float_window_live(cx) {
            return;
        }
        let Some(float) = self.frame_pump.float_handle() else {
            return;
        };
        let notice = self.frame_pump.notice(Instant::now());
        let _ = float.update(cx, |view, cx| {
            if view.set_notice(notice) {
                cx.notify();
            }
        });
    }

    /// Push the active theme palette into the float window without reading
    /// `Workbench` re-entrantly from `FloatMonitor::render`.
    pub(crate) fn sync_float_palette(&self, cx: &mut Context<Self>) {
        if !self.float_window_live(cx) {
            return;
        }
        let Some(float) = self.frame_pump.float_handle() else {
            return;
        };
        let p = self.palette();
        let _ = float.update(cx, |view, cx| {
            if view.set_palette(p) {
                cx.notify();
            }
        });
    }

    pub(crate) fn open_float_window(&mut self, cx: &mut Context<Self>) {
        if self.float_window_live(cx) {
            return;
        }
        if self.float_window.take().is_some() {
            self.frame_pump.set_float(None);
        }
        let frame = self.frame_pump.frame();
        let notice = self.frame_pump.notice(Instant::now());
        let title = self.float_title();
        let workbench = cx.weak_entity();
        let p = self.palette();
        let topmost = self.monitor_topmost;
        let options = WindowOptions {
            window_bounds: Some(gpui_kit::WindowBounds::centered(
                None,
                size(px(960.), px(540.)),
                cx,
            )),
            titlebar: Some(gpui_kit::TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: true,
                ..Default::default()
            }),
            focus: false,
            show: true,
            kind: WindowKind::Normal,
            is_resizable: true,
            ..Default::default()
        };
        self.float_open_task = None;
        let opening = open_window(options, cx, move |_window, cx| {
            cx.new(|_cx| FloatMonitor::new(frame, notice, p, topmost, workbench.clone()))
        });
        self.float_open_task = Some(cx.spawn(async move |this, cx| {
            let opened = opening.await;
            let orphan_handle = opened.as_ref().ok().map(|(handle, _)| *handle);
            let applied = this.update(cx, |wb, cx| {
                wb.float_open_task = None;
                match opened {
                    Ok((handle, view)) => {
                        if wb.frame_pump.placement() != MonitorPlacement::Floating {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                            return;
                        }
                        if let Err(err) = handle
                            .update(cx, |_, window, _| {
                                set_window_topmost(window, wb.monitor_topmost)
                            })
                            .and_then(|applied| applied.map_err(anyhow::Error::msg))
                        {
                            tracing::warn!(%err, "failed to apply HDMI float window topmost");
                        }
                        let weak_wb = cx.weak_entity();
                        let _ = handle.update(cx, |_, window, cx| {
                            window.on_window_should_close(cx, move |_, cx| {
                                let _ = weak_wb.update(cx, Workbench::on_float_window_closed);
                                true
                            });
                        });
                        wb.frame_pump.set_float(Some(view.downgrade()));
                        wb.float_window = Some(FloatWindow { handle });
                        wb.side_panel.hide_monitor_for_float();
                        cx.notify();
                    }
                    Err(err) => {
                        wb.frame_pump.set_placement(MonitorPlacement::Docked);
                        wb.status_toast = Some(format!("Failed to open float window: {err}"));
                        cx.notify();
                    }
                }
            });
            if applied.is_err()
                && let Some(handle) = orphan_handle
            {
                cx.update(|cx| {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                });
            }
        }));
    }

    pub(crate) fn close_float_window(&mut self, cx: &mut Context<Self>) {
        self.float_open_task = None;
        if let Some(float) = self.float_window.take() {
            self.frame_pump.set_float(None);
            let _ = float
                .handle
                .update(cx, |_, window, _| window.remove_window());
        }
        if self.frame_pump.placement() == MonitorPlacement::Floating {
            self.frame_pump.set_placement(MonitorPlacement::Docked);
        }
    }

    pub(crate) fn focus_main_window(&mut self, cx: &mut Context<Self>) {
        if let Some(main) = self.main_window {
            let _ = main.update(cx, |_, window, _| window.activate_window());
        }
    }

    pub(crate) fn focus_float_window(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.float_window_live(cx) {
            self.float_window = None;
            self.frame_pump.set_float(None);
            if self.frame_pump.placement() == MonitorPlacement::Floating {
                self.frame_pump.set_placement(MonitorPlacement::Docked);
            }
            return false;
        }
        if let Some(float) = self.float_window.as_ref() {
            let _ = float
                .handle
                .update(cx, |_, window, _| window.activate_window());
        }
        true
    }

    pub(crate) fn open_monitor_fullscreen(&mut self, cx: &mut Context<Self>) {
        if self.frame_pump.placement() != MonitorPlacement::Floating || !self.focus_float_window(cx)
        {
            self.handle_monitor_event(MonitorEvent::OpenFloat, cx);
        }
        if let Some(float) = self.float_window.as_ref() {
            let _ = float.handle.update(cx, |_, window, _| {
                window.activate_window();
                if !window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                window.refresh();
            });
        }
    }

    pub(crate) fn prepare_redock(&mut self, cx: &mut Context<Self>) {
        let (placement, action) = next(self.frame_pump.placement(), MonitorEvent::Redock);
        self.frame_pump.set_placement(placement);
        if action.contains(MonitorAction::CloseFloatWindow) {
            self.frame_pump.set_float(None);
            self.float_window = None;
        }
        if action.contains(MonitorAction::FocusMainWindow) {
            self.focus_main_window(cx);
        }
        self.open_monitor_panel_for_active(cx);
        cx.notify();
    }

    pub(crate) fn on_float_window_closed(&mut self, cx: &mut Context<Self>) {
        self.float_window = None;
        self.frame_pump.set_float(None);
        let (placement, action) = next(self.frame_pump.placement(), MonitorEvent::UserClosedWindow);
        self.frame_pump.set_placement(placement);
        if action.contains(MonitorAction::ShowDockedPlaceholder) && !self.is_monitor_panel_visible()
        {
            self.release_monitor(None, cx);
        }
        cx.notify();
    }

    pub(crate) fn copy_monitor_screenshot(
        &mut self,
        expected_key: Option<(&str, &str)>,
        cx: &mut Context<Self>,
    ) {
        if self.frame_pump.screenshot_copy_inflight {
            return;
        }
        if let Some((dut_id, src)) = expected_key
            && self
                .frame_pump
                .key()
                .is_none_or(|(d, s)| d != dut_id || s != src)
        {
            let msg = i18n::label("captureNoSignal").to_owned();
            self.status_toast = Some(msg.clone());
            self.show_float_feedback(msg, true, cx);
            return;
        }
        let Some(frame) = self.frame_pump.frame() else {
            let msg = i18n::label("captureNoSignal").to_owned();
            self.status_toast = Some(msg.clone());
            self.show_float_feedback(msg, true, cx);
            return;
        };
        let frame_size = frame.size(0);
        let (Ok(width), Ok(height)) = (
            u32::try_from(frame_size.width.0),
            u32::try_from(frame_size.height.0),
        ) else {
            let msg = i18n::label("captureNoSignal").to_owned();
            self.status_toast = Some(msg.clone());
            self.show_float_feedback(msg, true, cx);
            return;
        };
        if width == 0 || height == 0 || frame.as_bytes(0).is_none() {
            let msg = i18n::label("captureNoSignal").to_owned();
            self.status_toast = Some(msg.clone());
            self.show_float_feedback(msg, true, cx);
            return;
        }

        self.frame_pump.screenshot_copy_inflight = true;
        self.side_panel.screenshot_inflight = true;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let bgra = frame
                        .as_bytes(0)
                        .ok_or_else(|| "screenshot frame buffer unavailable".to_owned())?;
                    #[cfg(windows)]
                    {
                        let png = match encode_bgra_to_fast_png(width, height, bgra) {
                            Ok(bytes) => Some(bytes),
                            Err(err) => {
                                tracing::warn!(
                                    %err,
                                    "failed to encode PNG for clipboard; falling back to CF_DIB"
                                );
                                None
                            }
                        };
                        duthub_platform::clipboard::write_image_bgra(
                            width,
                            height,
                            bgra,
                            png.as_deref(),
                        )
                    }
                    #[cfg(not(windows))]
                    {
                        encode_bgra_to_fast_png(width, height, bgra)
                    }
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.frame_pump.screenshot_copy_inflight = false;
                this.side_panel.screenshot_inflight = false;
                #[cfg(not(windows))]
                let result = result.map(|png_bytes| {
                    let image = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Png, png_bytes);
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&image));
                });
                match result {
                    Ok(()) => {
                        let msg = i18n::label("captureScreenshotCopied").to_owned();
                        this.status_toast = Some(msg.clone());
                        this.show_float_feedback(msg, false, cx);
                    }
                    Err(err) => {
                        let msg = i18n::message("captureScreenshotCopyFailed", &[("error", &err)]);
                        this.status_toast = Some(msg.clone());
                        this.show_float_feedback(msg, true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_float_feedback(&self, text: String, is_error: bool, cx: &mut Context<Self>) {
        if !self.float_window_live(cx) {
            return;
        }
        let Some(float) = self.frame_pump.float_handle() else {
            return;
        };
        let _ = float.update(cx, |view, cx| {
            view.show_feedback(text, is_error, cx);
        });
    }

    fn float_title(&self) -> String {
        let Some((dut_id, src)) = self.frame_pump.key() else {
            return i18n::label("deviceMonitor").to_owned();
        };
        let dut_name = self
            .duts
            .iter()
            .find(|d| &d.id == dut_id)
            .map_or(dut_id.as_str(), |d| d.name.as_str());
        format!("{dut_name} · {src}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb};

    #[test]
    fn decode_jpeg_base64_swaps_rgb_to_bgra() {
        let mut img_buf = ImageBuffer::new(2, 2);
        for p in img_buf.pixels_mut() {
            *p = Rgb([200, 10, 20]);
        }
        let mut jpeg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img_buf)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg_bytes),
                image::ImageFormat::Jpeg,
            )
            .expect("encode jpeg");
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        let decoded = decode_jpeg_base64(&b64).expect("decode base64 jpeg");
        assert_eq!((decoded.size(0).width.0, decoded.size(0).height.0), (2, 2));
    }

    #[test]
    fn encode_bgra_to_fast_png_roundtrips_swapped_rgb_channels() {
        // BGRA pixels: red (0, 0, 255, 255), green (0, 255, 0, 128),
        // blue (255, 0, 0, 0), white (255, 255, 255, 255).
        let bgra = [
            0, 0, 255, 255, 0, 255, 0, 128, // top row
            255, 0, 0, 0, 255, 255, 255, 255, // bottom row
        ];
        let png = encode_bgra_to_fast_png(2, 2, &bgra).expect("encode fast PNG");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("decode fast PNG")
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0]);
        assert_eq!(decoded.get_pixel(0, 1).0, [0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 1).0, [255, 255, 255]);
    }

    #[test]
    fn encode_bgra_to_fast_png_rejects_invalid_inputs() {
        assert!(encode_bgra_to_fast_png(0, 2, &[]).is_err());
        assert!(encode_bgra_to_fast_png(2, 0, &[]).is_err());
        assert!(encode_bgra_to_fast_png(2, 2, &[0; 12]).is_err());
        assert!(encode_bgra_to_fast_png(u32::MAX, 1, &[0; 4]).is_err());
    }

    #[test]
    fn float_monitor_set_palette_tracks_pointer_changes() {
        let dark = crate::theme::ThemeMode::CatppuccinMocha.palette();
        let light = crate::theme::ThemeMode::GitHubLight.palette();
        let mut monitor = FloatMonitor::new(None, None, dark, true, WeakEntity::new_invalid());
        assert!(!monitor.set_palette(dark));
        assert!(monitor.set_palette(light));
        assert!(!monitor.set_palette(light));
        assert!(std::ptr::eq(monitor.palette(), light));
    }
}
