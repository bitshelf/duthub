//! HDMI monitor float window and the shared frame pump
//! (`docs/design/CAPTURE_STREAM_BACKENDS.md` §6.3/§6.4).
//!
//! `FramePump` is the **only** consumer of `InlinePreview::poll`. It lives on
//! `Workbench` and is driven by a 100ms `cx.spawn` timer, so the preview keeps
//! producing frames while the main window is minimized or another side panel
//! is visible. The side panel and the float window both render
//! `FramePump::frame()` clones.
//!
//! Every frame swap and every clear drops the replaced image with
//! `App::drop_image` (all windows), never with `Window::drop_image` alone:
//! once a float window exists it has its own sprite atlas, so a window-local
//! drop would leak the texture in the other window.
//!
//! The float window is a normal window (`WindowKind::Normal`, `focus: false`)
//! because `PopUp` is always-on-top and borderless and `Floating` has no
//! Windows-specific behavior (§6.4). The system titlebar is hidden
//! (`appears_transparent`), and `title` still feeds the taskbar and Alt-Tab.
//! The video fills the client area; the four icon controls float over its
//! top-right corner and are revealed while the pointer is inside the window
//! (`group_hover`). Buttons are hand-drawn divs (pit #2: kit buttons inside
//! floating layers render as blank blocks). The pin toggles the Win32 topmost
//! bit at runtime (`duthub_desktop::tray::set_window_topmost`), so the window
//! stays above the terminal without switching to `WindowKind::PopUp`.
//!
//! Dragging is split into two transparent bands: a top band that stops short
//! of the control pill and a body band inset from the left/right/bottom frame.
//! The controls therefore never sit under a `WindowControlArea::Drag` hitbox,
//! so they need no `.occlude()` — occlusion would also block the ancestor
//! group hitbox and hide the controls as soon as they are hovered. The 8px
//! body inset keeps the native resize borders reachable; the top frame edge is
//! handled by gpui-pre's own `HTTOP*` hit test.

use std::sync::Arc;

use gpui_kit::{
    AnyWindowHandle, Context, Div, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    Render, RenderImage, Stateful, StatefulInteractiveElement, Styled, StyledImage, WeakEntity,
    Window, WindowControlArea, div, img, px, rgba,
};

use crate::media::{InlinePreview, Source};
use crate::theme::Palette;
use crate::workspace::Workbench;
use duthub_desktop::capture_ui::MonitorPlacement;

/// The single owner of the monitor preview and its decoded frame (§6.3).
pub(crate) struct FramePump {
    preview: Option<InlinePreview>,
    frame: Option<Arc<RenderImage>>,
    last_error: Option<String>,
    key: Option<(String, Source)>,
    /// Mirrors [`MonitorPlacement`] so `release_monitor` can refuse while the
    /// preview is owned by the float window.
    placement: MonitorPlacement,
    /// Float view that mirrors frames; weak so a user close cannot keep the
    /// entity alive after its window is gone.
    float: Option<WeakEntity<FloatMonitor>>,
    /// Set by `tick` when the preview reported a failure; the Workbench
    /// resolves the detail (`media.capture_error`) and drives `PreviewFailed`.
    failed: bool,
}

impl FramePump {
    pub(crate) fn new() -> Self {
        Self {
            preview: None,
            frame: None,
            last_error: None,
            key: None,
            placement: MonitorPlacement::Docked,
            float: None,
            failed: false,
        }
    }

    /// Take ownership of a freshly opened preview; the previous frame is
    /// dropped from every window atlas (`window` = the current one when the
    /// caller is inside a window update).
    pub(crate) fn attach(
        &mut self,
        cx: &mut Context<Workbench>,
        window: Option<&mut Window>,
        key: (String, Source),
        preview: InlinePreview,
    ) {
        self.drop_frame(cx, window);
        self.preview = Some(preview);
        self.key = Some(key);
        self.last_error = None;
        self.failed = false;
    }

    /// Poll once and mirror the new frame into the float window.
    ///
    /// Called only by the 100ms pump timer — never from a render path — so the
    /// preview cannot be consumed twice and keeps running while the main
    /// window is minimized.
    pub(crate) fn tick(&mut self, cx: &mut Context<Workbench>) -> bool {
        let Some(preview) = self.preview.as_mut() else {
            return false;
        };
        // Nothing new since the last tick: skip the lock/take round trip.
        if !preview.has_update() {
            return false;
        }
        let (next, error) = preview.poll();
        let mut changed = false;
        if let Some(frame) = next {
            if let Some(old) = self.frame.replace(frame.clone()) {
                cx.drop_image(old, None);
            }
            self.push_to_float(cx, frame);
            changed = true;
        }
        if let Some(error) = error {
            self.last_error = Some(error);
            self.failed = true;
            changed = true;
        }
        changed
    }

    fn push_to_float(&self, cx: &mut Context<Workbench>, frame: Arc<RenderImage>) {
        let Some(float) = &self.float else {
            return;
        };
        let _ = float.update(cx, |view, cx| {
            view.set_frame(frame);
            cx.notify();
        });
    }

    pub(crate) fn frame(&self) -> Option<Arc<RenderImage>> {
        self.frame.clone()
    }

    pub(crate) fn error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub(crate) fn set_error(&mut self, error: Option<String>) {
        self.last_error = error;
    }

    /// Raw preview error once per failure; the caller translates it.
    pub(crate) fn take_failure(&mut self) -> Option<String> {
        if !self.failed {
            return None;
        }
        self.failed = false;
        Some(self.last_error.clone().unwrap_or_default())
    }

    pub(crate) fn key(&self) -> Option<&(String, Source)> {
        self.key.as_ref()
    }

    pub(crate) fn placement(&self) -> MonitorPlacement {
        self.placement
    }

    pub(crate) fn set_placement(&mut self, placement: MonitorPlacement) {
        self.placement = placement;
    }

    pub(crate) fn set_float(&mut self, float: Option<WeakEntity<FloatMonitor>>) {
        self.float = float;
    }

    /// Release the preview and its frame. The caller decides whether the
    /// `Monitor` lease is released (`placement == Floating` forbids it) and
    /// passes the current window when it is inside a window update.
    pub(crate) fn clear(&mut self, cx: &mut Context<Workbench>, window: Option<&mut Window>) {
        self.preview = None;
        self.key = None;
        self.last_error = None;
        self.failed = false;
        self.drop_frame(cx, window);
    }

    /// App-level drop (all windows + the current one when given): a window-local
    /// `Window::drop_image` would leak the texture in the float window's atlas.
    fn drop_frame(&mut self, cx: &mut Context<Workbench>, window: Option<&mut Window>) {
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, window);
        }
    }
}

/// Handle plus view of the one float window that may exist (§6.4).
pub(crate) struct FloatWindow {
    pub handle: AnyWindowHandle,
}

/// Content of the HDMI float window: icon toolbar + frame area.
pub(crate) struct FloatMonitor {
    frame: Option<Arc<RenderImage>>,
    p: &'static Palette,
    /// Current Win32 topmost state; mirrors `Workbench::monitor_topmost`.
    topmost: bool,
    /// Redock / fullscreen / close are routed back to the `Workbench`; weak so
    /// the window can outlive a panic-free teardown.
    workbench: WeakEntity<Workbench>,
}

impl FloatMonitor {
    pub(crate) fn new(
        frame: Option<Arc<RenderImage>>,
        p: &'static Palette,
        topmost: bool,
        workbench: WeakEntity<Workbench>,
    ) -> Self {
        Self {
            frame,
            p,
            topmost,
            workbench,
        }
    }

    fn set_frame(&mut self, frame: Arc<RenderImage>) {
        self.frame = Some(frame);
    }

    /// Toggle the Win32 topmost bit and remember the choice for the next float
    /// window in this run. A failed native call leaves both the window and the
    /// button state unchanged.
    fn toggle_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.topmost;
        if let Err(error) = duthub_desktop::tray::set_window_topmost(window, next) {
            eprintln!("[capture] failed to toggle HDMI float window topmost: {error}");
            return;
        }
        self.topmost = next;
        if let Some(workbench) = self.workbench.upgrade() {
            workbench.update(cx, |workbench, _| workbench.monitor_topmost = next);
        }
        cx.notify();
    }

    /// Redock the preview in the right side panel and focus the main window.
    /// window and close this one. The Workbench clears its float bookkeeping
    /// first so the close observer treats it as a programmatic close.
    fn redock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(workbench) = self.workbench.upgrade() {
            workbench.update(cx, super::workspace::Workbench::prepare_redock);
        }
        window.remove_window();
    }

    /// The toolbar X behaves exactly like the platform close button: the
    /// window goes away and `on_window_closed` drives `UserClosedWindow`.
    fn close(window: &mut Window) {
        window.remove_window();
    }
}

/// Inset of the drag bands from the left/right/bottom resize borders.
const DRAG_EDGE: f32 = 8.;
/// Control pill geometry. The top drag band reserves this area so no native
/// drag hitbox ever sits under a button.
const CONTROL_MARGIN: f32 = 10.;
const CONTROL_PAD: f32 = 3.;
const CONTROL_BUTTON: f32 = 26.;
const CONTROL_GAP: f32 = 2.;
/// Pin, redock, fullscreen and close.
const CONTROL_COUNT: f32 = 4.;

/// Hand-drawn icon button for the float controls (pit #2: kit buttons inside
/// floating layers render as blank blocks). The buttons sit outside every
/// drag band, so they are clickable without `.occlude()`; the fixed white
/// foreground stays readable on the translucent pill over bright video. The
/// pin uses the teal accent while the window is topmost.
fn float_icon_button(id: &'static str, icon_name: &'static str, active: bool) -> Stateful<Div> {
    let icon_color = if active {
        rgba(0x56_CB_B9)
    } else {
        rgba(0xFF_FF_FF)
    };
    let active_bg = if active {
        rgba(0x56_CB_B9_26)
    } else {
        rgba(0x00_00_00_00)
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
        .hover(|style| style.bg(rgba(0xFF_FF_FF_2E)))
        .child(
            crate::icons::icon(icon_name)
                .size(px(15.))
                .text_color(icon_color),
        )
}

impl Render for FloatMonitor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.p;
        // The toggle icon mirrors the platform state after every fullscreen
        // switch (`cx.notify` below re-renders it).
        let fullscreen_icon = if window.is_fullscreen() {
            "shrink"
        } else {
            "maximize-2"
        };
        // The pill footprint is reserved by the top drag band below, so the
        // buttons need no occlusion and the root group keeps receiving hover.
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
            .bg(rgba(0x00_00_00_99))
            .opacity(0.0)
            .group_hover("float-monitor", |style| style.opacity(1.0))
            .child(
                float_icon_button("float-topmost", "pin", self.topmost)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_topmost(window, cx))),
            )
            .child(
                float_icon_button("float-redock", "panel-right", false)
                    .on_click(cx.listener(|this, _, window, cx| this.redock(window, cx))),
            )
            .child(
                float_icon_button("float-fullscreen", fullscreen_icon, false).on_click(
                    cx.listener(|_, _, window, cx| {
                        window.toggle_fullscreen();
                        cx.notify();
                    }),
                ),
            )
            .child(
                float_icon_button("float-close", "x", false)
                    .on_click(cx.listener(|_this, _, window, _cx| Self::close(window))),
            );
        let content = if let Some(frame) = &self.frame {
            img(frame.clone())
                .absolute()
                .inset_0()
                .size_full()
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(p.muted)
                .child(crate::i18n::label("waitingForVideo"))
                .into_any_element()
        };
        // Top band: drag above the body band but never under the control pill.
        let drag_top = div()
            .absolute()
            .top_0()
            .left(px(DRAG_EDGE))
            .right(px(top_band_right))
            .h(px(top_band_height))
            .window_control_area(WindowControlArea::Drag);
        // Body band: drag the video, leaving the native resize borders free.
        let drag_body = div()
            .absolute()
            .top(px(top_band_height))
            .left(px(DRAG_EDGE))
            .right(px(DRAG_EDGE))
            .bottom(px(DRAG_EDGE))
            .window_control_area(WindowControlArea::Drag);
        div()
            .relative()
            .size_full()
            .bg(p.term)
            .group("float-monitor")
            .child(content)
            .child(drag_top)
            .child(drag_body)
            .child(controls)
    }
}
