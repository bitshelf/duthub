//! Serial terminal viewport, virtualized `uniform_list` rows, mouse selection,
//! scrollback history paging, `Ctrl+F` find bar, garble banner, context menu,
//! ANSI key forwarding, and bottom Quick Commands dock.

use std::borrow::Cow;
use std::sync::Arc;

use duthub_core::ipc::{GarbleLevel, GarbledStats, ScreenSnapshot, TerminalContextSnapshot};
use gpui_kit::component::Disableable;
use gpui_kit::component::button::Button;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, ClipboardItem, Context, DispatchPhase, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, TestSupportExt, Window, anchored, canvas, deferred, div,
    px, uniform_list,
};

use crate::components::copy_text;
use crate::find::refresh_find as run_find_refresh;
use crate::garble_ui::control_percent_text;
use crate::highlight::active_agent_highlight;
use crate::i18n;
use crate::icons::icon;
use crate::inputs::{FormBinding, In, text_field};
use crate::terminal_selection::{
    DragEdge, RowHit, SelectionGranularity, TerminalSelection, TextPoint, classify_drag_edge,
    drag_autoscroll_step, edge_clamped_row, hit_test_row,
};
use crate::terminal_view::{
    COPY_FLASH_DURATION, CopyFlash, CopyFlashVisual, SelectionVisual, TerminalBuffer,
    TerminalListItem, arrow_escape_prefix, prepare_paste_bytes, render_chunk_line_item,
    render_plain_line_item, render_snapshot_row_item, resolve_cursor_visual,
    resolve_selection_colors, serial_backspace_byte, serial_enter_bytes, terminal_col_for_x,
    terminal_grid_for, terminal_row_height,
};
use crate::theme::{self, Palette};
use crate::workbench::Workbench;

const LIVE_SCROLLBACK_CAP_HINT: usize = 400;
const GARBLE_BAUD_CHOICES: [u32; 4] = [9_600, 115_200, 921_600, 1_500_000];
const AUTOSCROLL_DRAG_THRESHOLD_PX: f32 = 6.0;
const AUTOSCROLL_DEADZONE_PX: f32 = 8.0;
const HISTORY_PREFETCH_ROWS: f32 = 3.0;
pub(crate) const SIDE_SHELL_PADDING_PX: f32 = 12.0;
const TYPING_SOLID_WINDOW_MS: u64 = 400;
pub(crate) const TERMINAL_KEY_CONTEXT: &str = "DuthubTerminal";

/// Target scrollable terminal viewport for smooth scroll and wheel-click autoscroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WheelScrollTarget {
    MainTerminal,
    SideShell,
}

/// Smooth-scrolling interpolation state per terminal viewport.
#[derive(Debug, Default)]
pub(crate) struct SmoothScrollState {
    pub(crate) target_y: f32,
    pub(crate) active: bool,
    pub(crate) generation: u64,
}

/// Active or pending middle-button autoscroll session.
#[derive(Debug, Clone)]
pub(crate) struct WheelAutoscroll {
    pub(crate) target: WheelScrollTarget,
    pub(crate) dut_id: String,
    pub(crate) origin: Point<Pixels>,
    pub(crate) current: Point<Pixels>,
    pub(crate) scrolling: bool,
    pub(crate) sticky: bool,
    pub(crate) generation: u64,
}

/// Active frame-paced auto-scroll session while left-dragging a text selection past viewport edges.
#[derive(Debug, Clone)]
pub(crate) struct SelectionDragScroll {
    pub(crate) target: WheelScrollTarget,
    pub(crate) dut_id: String,
    pub(crate) pointer: Point<Pixels>,
    pub(crate) last_tick: std::time::Instant,
    pub(crate) generation: u64,
    pub(crate) scheduled: bool,
}

gpui_kit::actions!(duthub_terminal, [TerminalTab, TerminalBackTab]);

#[derive(Default)]
struct TerminalKeybindingsRegistered;
impl gpui_kit::Global for TerminalKeybindingsRegistered {}

pub(crate) fn ensure_terminal_keybindings(cx: &mut gpui_kit::App) {
    if cx.has_global::<TerminalKeybindingsRegistered>() {
        return;
    }
    cx.set_global(TerminalKeybindingsRegistered);
    cx.bind_keys([
        gpui_kit::KeyBinding::new("tab", TerminalTab, Some(TERMINAL_KEY_CONTEXT)),
        gpui_kit::KeyBinding::new("shift-tab", TerminalBackTab, Some(TERMINAL_KEY_CONTEXT)),
    ]);
}

fn find_form_binding(scope: Option<String>) -> FormBinding<'static, Workbench> {
    FormBinding {
        scope,
        get_value: &|this, _| this.find.query.clone(),
        set_value: |this, _, val| {
            this.find.query = val;
        },
        on_focus: |this, _| {
            this.form.close_dropdown();
        },
        on_enter: |this, _, shift, _, _cx| {
            this.step_terminal_find(shift);
        },
        inputs_mut: |this| &mut this.form,
        inputs_ref: |this| &this.form,
        scope_for: |this, _| this.terminal_find_scope(),
    }
}

impl Workbench {
    pub(crate) fn terminal_find_scope(&self) -> Option<String> {
        let dut = self.active_tab_dut.as_deref()?;
        Some(format!("{}::{dut}", self.core.target().id))
    }

    pub(crate) fn terminal_font_metrics(&self, window: &Window) -> (SharedString, Pixels, Pixels) {
        let font_family = self.effective_font_family();
        let font_size = px(self.effective_font_size());
        let width_key = (
            font_family.to_string(),
            self.effective_font_size().to_bits(),
        );
        let cached = self.cell_width_cache.borrow().get(&width_key).copied();
        let cell_width = cached.unwrap_or_else(|| {
            let shaped = window.text_system().shape_line(
                SharedString::from("M"),
                font_size,
                &[gpui_kit::TextRun {
                    len: 1,
                    font: gpui_kit::font(font_family.to_string()),
                    color: gpui_kit::Hsla::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            );
            let measured = shaped.width.max(px(6.0));
            self.cell_width_cache
                .borrow_mut()
                .insert(width_key, measured);
            measured
        });
        (font_family, font_size, cell_width)
    }

    pub(crate) fn close_terminal_find(&mut self) {
        self.find.close();
        self.focus_pending = true;
    }

    pub(crate) fn step_terminal_find(&mut self, previous: bool) {
        if let Some(row) = self.find.step(previous) {
            self.terminal_scroll
                .scroll_to_item(row, gpui_kit::ScrollStrategy::Nearest);
        }
    }

    pub(crate) fn refresh_terminal_find(&mut self, cx: &mut Context<Self>) {
        let dut_id = self.active_tab_dut.clone();
        let mut find = std::mem::take(&mut self.find);
        let buf_ref = dut_id.as_deref().and_then(|id| self.terminals.get(id));
        run_find_refresh(
            &mut find,
            dut_id.as_deref(),
            buf_ref,
            cx,
            |this| {
                let state = this.active_tab_dut.as_deref().and_then(|id| {
                    this.terminals
                        .get(id)
                        .map(|b| (id.to_owned(), b.seq, b.list_item_count()))
                });
                (&this.find, state)
            },
            |this| &mut this.find,
            |this, row| {
                this.terminal_scroll
                    .scroll_to_item(row, gpui_kit::ScrollStrategy::Nearest);
            },
        );
        self.find = find;
    }

    fn effective_terminal_row_height(&self, item_count: usize, fallback: Pixels) -> Pixels {
        if item_count == 0 {
            return fallback;
        }
        let measured = self
            .terminal_scroll
            .0
            .borrow()
            .last_item_size
            .and_then(|size| {
                let height = f32::from(size.contents.height);
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "terminal row count fits safely in f32 when dividing uniform_list height"
                )]
                let count = item_count as f32;
                (height > 0.0 && count > 0.0).then(|| px(height / count))
            });
        measured.unwrap_or(fallback)
    }

    pub(crate) fn reset_terminal_scroll(&mut self) {
        self.smooth_scroll_main.active = false;
        self.smooth_scroll_main.target_y = 0.0;
        let base_handle = {
            let mut state = self.terminal_scroll.0.borrow_mut();
            state.deferred_scroll_to_item = None;
            state.last_item_size = None;
            state.base_handle.clone()
        };
        base_handle.set_offset(Point::default());
    }

    pub(crate) fn scroll_terminal_on_input(&mut self) {
        if !self.settings.terminal.jump_to_latest {
            return;
        }
        self.smooth_scroll_main.active = false;
        self.stop_selection_drag_scroll(WheelScrollTarget::MainTerminal);
        if let Some(dut_id) = self.active_tab_dut.as_deref()
            && let Some(buf) = self.terminals.get_mut(dut_id)
        {
            let had_scrollback = buf.scrollback.take().is_some();
            if buf.scrollback_pending.take().is_some() || had_scrollback {
                buf.selection = None;
                buf.selection_anchor = None;
                buf.copy_flash = None;
            }
            buf.scroll_to_bottom_pending = true;
        }
        self.terminal_scroll.scroll_to_bottom();
    }

    pub(crate) fn is_cursor_typing_solid(&self) -> bool {
        self.last_terminal_key_at.is_some_and(|at| {
            at.elapsed() < std::time::Duration::from_millis(TYPING_SOLID_WINDOW_MS)
        })
    }

    pub(crate) fn note_terminal_key_input(&mut self, cx: &mut Context<Self>) {
        self.last_terminal_key_at = Some(std::time::Instant::now());
        self.typing_solid_gen = self.typing_solid_gen.wrapping_add(1);
        let generation = self.typing_solid_gen;
        if self.settings.serial.cursor_blink
            || matches!(
                self.settings.serial.cursor_shader,
                duthub_core::model::CursorShader::Pulse
            )
        {
            cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(
                        TYPING_SOLID_WINDOW_MS + 20,
                    ))
                    .await;
                // Ignore if the workbench entity was dropped before the timer fired.
                let _ = weak.update(cx, |this, cx| {
                    if this.typing_solid_gen == generation {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(crate) fn cancel_scroll_sessions(&mut self) {
        self.wheel_autoscroll = None;
        self.selection_drag_scroll = None;
        self.smooth_scroll_main.active = false;
        self.smooth_scroll_shell.active = false;
        for buf in self.terminals.values_mut() {
            if let Some(sel) = buf.selection.as_mut()
                && sel.dragging
            {
                sel.dragging = false;
                if sel.is_empty() {
                    buf.selection = None;
                }
            }
        }
        if let Some(sel) = self.side_panel.shell_selection.as_mut()
            && sel.dragging
        {
            sel.dragging = false;
            if sel.is_empty() {
                self.side_panel.shell_selection = None;
            }
        }
    }

    pub(crate) fn selection_viewport_y_bounds(
        &self,
        target: WheelScrollTarget,
    ) -> Option<(Pixels, Pixels)> {
        match target {
            WheelScrollTarget::MainTerminal => {
                let bounds = self.terminal_scroll.0.borrow().base_handle.bounds();
                (bounds.size.height > px(0.)).then(|| (bounds.top(), bounds.bottom()))
            }
            WheelScrollTarget::SideShell => {
                let bounds = self.side_panel.shell_scroll.bounds();
                let top = bounds.top() + px(SIDE_SHELL_PADDING_PX);
                let bottom = bounds.bottom() - px(SIDE_SHELL_PADDING_PX);
                (bottom > top).then_some((top, bottom))
            }
        }
    }

    pub(crate) fn stop_selection_drag_scroll(&mut self, target: WheelScrollTarget) {
        if self
            .selection_drag_scroll
            .as_ref()
            .is_some_and(|state| state.target == target)
        {
            self.selection_drag_scroll = None;
        }
    }

    pub(crate) fn sync_selection_drag_scroll(
        &mut self,
        target: WheelScrollTarget,
        dut_id: &str,
        position: Point<Pixels>,
        edge: DragEdge,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if edge == DragEdge::Inside {
            self.stop_selection_drag_scroll(target);
            return;
        }
        self.smooth_scroll_mut(target).active = false;
        let now = std::time::Instant::now();
        let launch_gen = if let Some(state) = self.selection_drag_scroll.as_mut()
            && state.target == target
            && state.dut_id == dut_id
        {
            state.pointer = position;
            if state.scheduled {
                None
            } else {
                state.scheduled = true;
                state.last_tick = now;
                Some(state.generation)
            }
        } else {
            self.selection_drag_scroll_gen = self.selection_drag_scroll_gen.wrapping_add(1);
            let generation = self.selection_drag_scroll_gen;
            self.selection_drag_scroll = Some(SelectionDragScroll {
                target,
                dut_id: dut_id.to_owned(),
                pointer: position,
                last_tick: now,
                generation,
                scheduled: true,
            });
            Some(generation)
        };
        if let Some(generation) = launch_gen {
            Self::schedule_selection_drag_scroll_tick(generation, window, cx);
        }
    }

    fn refresh_dragging_selection_after_scroll(
        &mut self,
        target: WheelScrollTarget,
        dut_id: &str,
        window: &Window,
    ) -> bool {
        let Some((top, bottom)) = self.selection_viewport_y_bounds(target) else {
            return false;
        };
        let position = window.mouse_position();
        let edge = classify_drag_edge(f32::from(position.y), f32::from(top), f32::from(bottom));
        match target {
            WheelScrollTarget::MainTerminal => {
                self.apply_terminal_selection_drag_point(dut_id, position, edge, window)
            }
            WheelScrollTarget::SideShell => {
                self.apply_shell_selection_drag_point(position, edge, window)
            }
        }
    }

    fn schedule_selection_drag_scroll_tick(
        generation: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            // Ignore if the workbench entity was dropped before the next frame.
            let _ = weak.update(cx, |this, cx| {
                let Some(active) = this.selection_drag_scroll.clone() else {
                    return;
                };
                if active.generation != generation || !active.scheduled {
                    return;
                }
                let target_dragging = match active.target {
                    WheelScrollTarget::MainTerminal => {
                        this.active_tab_dut.as_deref() == Some(active.dut_id.as_str())
                            && this
                                .terminals
                                .get(&active.dut_id)
                                .and_then(|b| b.selection)
                                .is_some_and(|s| s.dragging)
                    }
                    WheelScrollTarget::SideShell => {
                        this.side_panel.shell_open
                            && this.active_tab_dut.as_deref() == Some(active.dut_id.as_str())
                            && this.side_panel.shell_selection.is_some_and(|s| s.dragging)
                    }
                };
                if this.overlay_blocks_terminal(window, cx) || !target_dragging {
                    this.selection_drag_scroll = None;
                    return;
                }
                let now = std::time::Instant::now();
                let dt_secs = active.last_tick.elapsed().as_secs_f32();
                if let Some(state) = this.selection_drag_scroll.as_mut()
                    && state.generation == generation
                {
                    state.last_tick = now;
                }
                let Some((top, bottom)) = this.selection_viewport_y_bounds(active.target) else {
                    this.selection_drag_scroll = None;
                    return;
                };
                let edge = classify_drag_edge(
                    f32::from(active.pointer.y),
                    f32::from(top),
                    f32::from(bottom),
                );
                let Some(step) = drag_autoscroll_step(
                    edge,
                    dt_secs,
                    this.settings.serial.effective_scroll_speed_multiplier(),
                ) else {
                    this.selection_drag_scroll = None;
                    return;
                };
                let handle = this.scroll_handle_for(active.target);
                let mut offset = handle.offset();
                let cur_y = f32::from(offset.y);
                let max_y = f32::from(handle.max_offset().y).max(0.0);
                let next_y = (cur_y + step).clamp(-max_y, 0.0);
                let moved = (next_y - cur_y).abs() > 0.01;
                if moved {
                    offset.y = px(next_y);
                    handle.set_offset(offset);
                }
                if active.target == WheelScrollTarget::MainTerminal && step > 0.0 {
                    let (_, font_size, _) = this.terminal_font_metrics(window);
                    let row_height = terminal_row_height(font_size, window);
                    this.scroll_terminal_history(&active.dut_id, px(step), row_height, cx);
                }
                let sel_changed = match active.target {
                    WheelScrollTarget::MainTerminal => this.apply_terminal_selection_drag_point(
                        &active.dut_id,
                        active.pointer,
                        edge,
                        window,
                    ),
                    WheelScrollTarget::SideShell => {
                        this.apply_shell_selection_drag_point(active.pointer, edge, window)
                    }
                };
                if moved || sel_changed {
                    cx.notify();
                }
                if moved {
                    Self::schedule_selection_drag_scroll_tick(generation, window, cx);
                } else if let Some(state) = this.selection_drag_scroll.as_mut()
                    && state.generation == generation
                {
                    state.scheduled = false;
                }
            });
        });
    }

    fn scroll_handle_for(&self, target: WheelScrollTarget) -> gpui_kit::ScrollHandle {
        match target {
            WheelScrollTarget::MainTerminal => self.terminal_scroll.0.borrow().base_handle.clone(),
            WheelScrollTarget::SideShell => self.side_panel.shell_scroll.clone(),
        }
    }

    fn smooth_scroll_mut(&mut self, target: WheelScrollTarget) -> &mut SmoothScrollState {
        match target {
            WheelScrollTarget::MainTerminal => &mut self.smooth_scroll_main,
            WheelScrollTarget::SideShell => &mut self.smooth_scroll_shell,
        }
    }

    fn schedule_smooth_scroll_frame(
        target: WheelScrollTarget,
        generation: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            // Ignore if the workbench entity was dropped before the next frame.
            let _ = weak.update(cx, |this, cx| {
                let handle = this.scroll_handle_for(target);
                let (active, current_gen, target_y) = {
                    let state = this.smooth_scroll_mut(target);
                    (state.active, state.generation, state.target_y)
                };
                if !active || current_gen != generation {
                    return;
                }
                if !this.settings.serial.smooth_scrolling || !target_y.is_finite() {
                    this.smooth_scroll_mut(target).active = false;
                    return;
                }
                let mut offset = handle.offset();
                let cur_y = f32::from(offset.y);
                let max_y = f32::from(handle.max_offset().y).max(0.0);
                let clamped_target = target_y.clamp(-max_y, 0.0);
                let diff = clamped_target - cur_y;
                if diff.abs() < 0.5 {
                    offset.y = px(clamped_target);
                    handle.set_offset(offset);
                    let state = this.smooth_scroll_mut(target);
                    state.active = false;
                    state.target_y = clamped_target;
                    if let Some(dut_id) = this.active_tab_dut.clone() {
                        let _ =
                            this.refresh_dragging_selection_after_scroll(target, &dut_id, window);
                    }
                    cx.notify();
                    return;
                }
                offset.y = px(cur_y + diff * 0.28);
                handle.set_offset(offset);
                this.smooth_scroll_mut(target).target_y = clamped_target;
                if let Some(dut_id) = this.active_tab_dut.clone() {
                    let _ = this.refresh_dragging_selection_after_scroll(target, &dut_id, window);
                }
                Self::schedule_smooth_scroll_frame(target, generation, window, cx);
                cx.notify();
            });
        });
    }

    pub(crate) fn handle_viewport_scroll(
        &mut self,
        target: WheelScrollTarget,
        dut_id: &str,
        event: &gpui_kit::ScrollEvent,
        row_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.overlay_blocks_terminal(window, cx) {
            return false;
        }
        if (event.modifiers.control || event.modifiers.platform)
            && self.settings.serial.ctrl_scroll_changes_font_size
        {
            let dy = f32::from(event.delta.pixel_delta(row_height).y);
            if dy > 0.0 {
                self.adjust_font_size(0.5);
            } else if dy < 0.0 {
                self.adjust_font_size(-0.5);
            }
            cx.notify();
            return true;
        }
        let raw_y = event.delta.pixel_delta(row_height).y;
        if raw_y == px(0.0) {
            return false;
        }
        if self.wheel_autoscroll.take().is_some() {
            cx.notify();
        }
        let mult = self.settings.serial.effective_scroll_speed_multiplier();
        let scaled_y = raw_y * mult;
        if target == WheelScrollTarget::MainTerminal {
            self.scroll_terminal_history(dut_id, scaled_y, row_height, cx);
        }
        let handle = self.scroll_handle_for(target);
        let mut offset = handle.offset();
        let cur_y = f32::from(offset.y);
        let max_y = f32::from(handle.max_offset().y).max(0.0);
        if self.settings.serial.smooth_scrolling && !cx.reduce_motion() && !event.delta.precise() {
            let (launch_gen, _) = {
                let state = self.smooth_scroll_mut(target);
                let base = if state.active { state.target_y } else { cur_y };
                state.target_y = (base + f32::from(scaled_y)).clamp(-max_y, 0.0);
                if state.active {
                    (None, state.target_y)
                } else {
                    state.active = true;
                    state.generation = state.generation.wrapping_add(1);
                    (Some(state.generation), state.target_y)
                }
            };
            if let Some(generation) = launch_gen {
                Self::schedule_smooth_scroll_frame(target, generation, window, cx);
            }
            let _ = self.refresh_dragging_selection_after_scroll(target, dut_id, window);
        } else {
            self.smooth_scroll_mut(target).active = false;
            offset.y = px((cur_y + f32::from(scaled_y)).clamp(-max_y, 0.0));
            handle.set_offset(offset);
            let _ = self.refresh_dragging_selection_after_scroll(target, dut_id, window);
            cx.notify();
        }
        true
    }

    fn schedule_autoscroll_tick(
        generation: u64,
        row_height: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            // Ignore if the workbench entity was dropped before the next frame.
            let _ = weak.update(cx, |this, cx| {
                let Some(active) = this.wheel_autoscroll.clone() else {
                    return;
                };
                if !active.scrolling || active.generation != generation {
                    return;
                }
                let target_active = match active.target {
                    WheelScrollTarget::MainTerminal => {
                        this.active_tab_dut.as_deref() == Some(active.dut_id.as_str())
                    }
                    WheelScrollTarget::SideShell => {
                        this.side_panel.shell_open
                            && this.active_tab_dut.as_deref() == Some(active.dut_id.as_str())
                    }
                };
                if this.overlay_blocks_terminal(window, cx)
                    || !this.settings.serial.scroll_with_wheel_click
                    || !target_active
                {
                    this.wheel_autoscroll = None;
                    cx.notify();
                    return;
                }
                let dy = f32::from(active.current.y - active.origin.y);
                let mag = dy.abs();
                if mag > AUTOSCROLL_DEADZONE_PX {
                    let mult = this.settings.serial.effective_scroll_speed_multiplier();
                    let step = -dy.signum() * ((mag - AUTOSCROLL_DEADZONE_PX) * 0.14 * mult);
                    if active.target == WheelScrollTarget::MainTerminal {
                        this.scroll_terminal_history(&active.dut_id, px(step), row_height, cx);
                    }
                    let handle = this.scroll_handle_for(active.target);
                    let mut offset = handle.offset();
                    let max_y = f32::from(handle.max_offset().y).max(0.0);
                    offset.y = px((f32::from(offset.y) + step).clamp(-max_y, 0.0));
                    handle.set_offset(offset);
                    cx.notify();
                }
                Self::schedule_autoscroll_tick(generation, row_height, window, cx);
            });
        });
    }

    pub(crate) fn handle_viewport_middle_down(
        &mut self,
        target: WheelScrollTarget,
        dut_id: &str,
        position: Point<Pixels>,
        row_height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.wheel_autoscroll.as_ref().is_some_and(|w| w.sticky) {
            self.wheel_autoscroll = None;
            return;
        }
        match (
            self.settings.serial.scroll_with_wheel_click,
            self.settings.serial.paste_on_middle_click,
        ) {
            (false, false) => {}
            (false, true) => self.paste_into_target(target, dut_id, cx),
            (true, false) => {
                self.wheel_autoscroll_gen = self.wheel_autoscroll_gen.wrapping_add(1);
                let generation = self.wheel_autoscroll_gen;
                self.smooth_scroll_mut(target).active = false;
                self.wheel_autoscroll = Some(WheelAutoscroll {
                    target,
                    dut_id: dut_id.to_owned(),
                    origin: position,
                    current: position,
                    scrolling: true,
                    sticky: true,
                    generation,
                });
                Self::schedule_autoscroll_tick(generation, row_height, window, cx);
            }
            (true, true) => {
                self.wheel_autoscroll_gen = self.wheel_autoscroll_gen.wrapping_add(1);
                let generation = self.wheel_autoscroll_gen;
                self.wheel_autoscroll = Some(WheelAutoscroll {
                    target,
                    dut_id: dut_id.to_owned(),
                    origin: position,
                    current: position,
                    scrolling: false,
                    sticky: false,
                    generation,
                });
            }
        }
    }

    pub(crate) fn update_wheel_autoscroll(
        &mut self,
        position: Point<Pixels>,
        middle_pressed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.wheel_autoscroll.as_mut() else {
            return;
        };
        if !state.sticky && !middle_pressed {
            self.finish_wheel_autoscroll_middle_up(cx);
            return;
        }
        state.current = position;
        if !state.scrolling {
            let delta = position - state.origin;
            let dist = f32::from(delta.x).hypot(f32::from(delta.y));
            if dist > AUTOSCROLL_DRAG_THRESHOLD_PX {
                let target = state.target;
                let generation = state.generation;
                state.scrolling = true;
                self.smooth_scroll_mut(target).active = false;
                let (_, font_size, _) = self.terminal_font_metrics(window);
                let row_height = terminal_row_height(font_size, window);
                Self::schedule_autoscroll_tick(generation, row_height, window, cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn finish_wheel_autoscroll_middle_up(&mut self, cx: &mut Context<Self>) {
        if self.wheel_autoscroll.as_ref().is_some_and(|w| w.sticky) {
            return;
        }
        let Some(state) = self.wheel_autoscroll.take() else {
            return;
        };
        if !state.scrolling && self.settings.serial.paste_on_middle_click {
            self.paste_into_target(state.target, &state.dut_id, cx);
        }
        cx.notify();
    }

    pub(crate) fn cancel_sticky_autoscroll(&mut self) -> bool {
        if self.wheel_autoscroll.as_ref().is_some_and(|w| w.sticky) {
            self.wheel_autoscroll = None;
            true
        } else {
            false
        }
    }

    fn paste_into_target(
        &mut self,
        target: WheelScrollTarget,
        dut_id: &str,
        cx: &mut Context<Self>,
    ) {
        match target {
            WheelScrollTarget::MainTerminal => {
                self.clear_terminal_selection(dut_id);
                self.paste_terminal(dut_id, cx);
            }
            WheelScrollTarget::SideShell => {
                self.side_panel.shell_selection = None;
                self.side_panel.shell_copy_flash = None;
                self.paste_shell(dut_id, cx);
            }
        }
    }

    pub(crate) fn has_terminal_selection(&self, dut_id: &str) -> bool {
        self.terminals
            .get(dut_id)
            .and_then(|buf| buf.selection)
            .is_some_and(|sel| !sel.is_empty())
    }

    pub(crate) fn clear_terminal_selection(&mut self, dut_id: &str) -> bool {
        self.stop_selection_drag_scroll(WheelScrollTarget::MainTerminal);
        self.terminals.get_mut(dut_id).is_some_and(|buf| {
            let cleared = buf.selection.take().is_some();
            buf.selection_anchor = None;
            buf.copy_flash = None;
            cleared
        })
    }

    fn hit_test_terminal_point_with_edge(
        &self,
        dut_id: &str,
        position: Point<Pixels>,
        edge: DragEdge,
        closest: bool,
        window: &Window,
    ) -> Option<TextPoint> {
        let buf = self.terminals.get(dut_id)?;
        let item_count = buf.list_item_count();
        if item_count == 0 {
            return None;
        }
        let (bounds, offset) = {
            let state = self.terminal_scroll.0.borrow();
            (state.base_handle.bounds(), state.base_handle.offset())
        };
        if bounds.size.height <= px(0.) {
            return None;
        }
        let (font_family, font_size, _) = self.terminal_font_metrics(window);
        let row_height =
            self.effective_terminal_row_height(item_count, terminal_row_height(font_size, window));
        // Match Rex out-of-bounds alignment: clamp row vertically to the visible edge
        // while keeping the pointer's live horizontal X coordinate mapped to a column.
        let row = match edge {
            DragEdge::Above(_) | DragEdge::Below(_) => edge_clamped_row(
                edge,
                f32::from(offset.y),
                f32::from(bounds.size.height),
                f32::from(row_height),
                item_count,
            )?,
            DragEdge::Inside => {
                let rel_y = f32::from(position.y - bounds.origin.y) - f32::from(offset.y);
                match hit_test_row(rel_y, f32::from(row_height), item_count)? {
                    RowHit::Above => 0,
                    RowHit::Below => item_count - 1,
                    RowHit::Row(row) => row,
                }
            }
        };
        let row_text = buf.list_item_text(row).unwrap_or(Cow::Borrowed(""));
        let rel_x = position.x - bounds.origin.x - offset.x;
        let col = terminal_col_for_x(
            row_text.as_ref(),
            rel_x,
            &font_family,
            font_size,
            closest,
            window,
        );
        Some(TextPoint { row, col })
    }

    fn hit_test_terminal_point(
        &self,
        dut_id: &str,
        position: Point<Pixels>,
        closest: bool,
        window: &Window,
    ) -> Option<TextPoint> {
        self.hit_test_terminal_point_with_edge(dut_id, position, DragEdge::Inside, closest, window)
    }

    fn apply_terminal_selection_drag_point(
        &mut self,
        dut_id: &str,
        position: Point<Pixels>,
        edge: DragEdge,
        window: &Window,
    ) -> bool {
        let Some(granularity) = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.selection)
            .filter(|sel| sel.dragging)
            .map(|sel| sel.granularity)
        else {
            return false;
        };
        let closest = granularity == SelectionGranularity::Char;
        let Some(point) =
            self.hit_test_terminal_point_with_edge(dut_id, position, edge, closest, window)
        else {
            return false;
        };
        let row_text = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.list_item_text(point.row))
            .map_or_default(Cow::into_owned);
        self.terminals
            .get_mut(dut_id)
            .and_then(|buf| buf.selection.as_mut())
            .is_some_and(|selection| selection.update(point, &row_text))
    }

    pub(crate) fn begin_terminal_selection(
        &mut self,
        dut_id: &str,
        ev: &MouseDownEvent,
        window: &Window,
    ) {
        self.stop_selection_drag_scroll(WheelScrollTarget::MainTerminal);
        self.smooth_scroll_main.active = false;
        if let Some(buf) = self.terminals.get_mut(dut_id) {
            buf.freeze_displayed_tail();
        }
        let closest = ev.click_count <= 1;
        let Some(point) = self.hit_test_terminal_point(dut_id, ev.position, closest, window) else {
            if let Some(buf) = self.terminals.get_mut(dut_id) {
                buf.selection = None;
                buf.selection_anchor = None;
            }
            return;
        };
        let row_text = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.list_item_text(point.row))
            .map_or_default(Cow::into_owned);
        if let Some(buf) = self.terminals.get_mut(dut_id) {
            if ev.modifiers.shift && ev.click_count <= 1 {
                if let Some(sel) = buf.selection.as_mut() {
                    sel.dragging = true;
                    let _ = sel.update(point, &row_text);
                } else if let Some(anchor) = buf.selection_anchor {
                    let mut sel = TerminalSelection::start_char(anchor);
                    let _ = sel.update(point, &row_text);
                    buf.selection = Some(sel);
                } else {
                    buf.selection = Some(TerminalSelection::start_char(point));
                    buf.selection_anchor = Some(point);
                }
            } else {
                let selection = match ev.click_count {
                    0 | 1 => TerminalSelection::start_char(point),
                    2 => TerminalSelection::start_word(point.row, point.col, &row_text),
                    _ => TerminalSelection::start_line(point.row, &row_text),
                };
                buf.selection = Some(selection);
                buf.selection_anchor = Some(point);
            }
            buf.copy_flash = None;
        }
    }

    pub(crate) fn update_terminal_selection(
        &mut self,
        position: Point<Pixels>,
        left_pressed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dut_id) = self.active_tab_dut.clone() else {
            return;
        };
        if !self
            .terminals
            .get(&dut_id)
            .and_then(|b| b.selection)
            .is_some_and(|sel| sel.dragging)
        {
            return;
        }
        if !left_pressed {
            self.finish_terminal_selection(cx);
            return;
        }
        let edge = self
            .selection_viewport_y_bounds(WheelScrollTarget::MainTerminal)
            .map_or(DragEdge::Inside, |(top, bottom)| {
                classify_drag_edge(f32::from(position.y), f32::from(top), f32::from(bottom))
            });
        if self.apply_terminal_selection_drag_point(&dut_id, position, edge, window) {
            cx.notify();
        }
        self.sync_selection_drag_scroll(
            WheelScrollTarget::MainTerminal,
            &dut_id,
            position,
            edge,
            window,
            cx,
        );
    }

    pub(crate) fn finish_terminal_selection(&mut self, cx: &mut Context<Self>) {
        self.stop_selection_drag_scroll(WheelScrollTarget::MainTerminal);
        let active_dut = self.active_tab_dut.clone();
        let mut changed = false;
        let mut active_finished = false;
        for (dut_id, buf) in &mut self.terminals {
            if let Some(sel) = buf.selection.as_mut()
                && sel.dragging
            {
                sel.dragging = false;
                if sel.is_empty() {
                    buf.selection = None;
                } else if active_dut.as_deref() == Some(dut_id.as_str()) {
                    active_finished = true;
                }
                changed = true;
            }
        }
        if changed {
            if active_finished
                && self.settings.serial.copy_on_select
                && let Some(dut_id) = active_dut
            {
                self.copy_terminal_selection(&dut_id, false, cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn copy_terminal_selection(
        &mut self,
        dut_id: &str,
        clear_after: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(buf) = self.terminals.get(dut_id) else {
            return false;
        };
        let Some(selection) = buf.selection.filter(|sel| !sel.is_empty()) else {
            return false;
        };
        let item_count = buf.list_item_count();
        let Some(text) = selection.extract_text(item_count, |row| buf.list_item_text(row)) else {
            return false;
        };
        copy_text(cx, &text);
        if clear_after && let Some(buf) = self.terminals.get_mut(dut_id) {
            buf.selection = None;
        }
        if self.settings.serial.play_animation_on_copy {
            self.copy_flash_gen = self.copy_flash_gen.wrapping_add(1);
            let generation = self.copy_flash_gen;
            if let Some(buf) = self.terminals.get_mut(dut_id) {
                buf.copy_flash = Some(CopyFlash {
                    selection,
                    generation,
                });
            }
            let target_dut = dut_id.to_owned();
            cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(COPY_FLASH_DURATION + std::time::Duration::from_millis(40))
                    .await;
                // Ignore if the workbench entity was dropped before the timer fired.
                let _ = weak.update(cx, |this, cx| {
                    if let Some(buf) = this.terminals.get_mut(&target_dut)
                        && buf
                            .copy_flash
                            .is_some_and(|flash| flash.generation == generation)
                    {
                        buf.copy_flash = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        true
    }

    pub(crate) fn paste_terminal(&mut self, dut_id: &str, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        let Some(text) = item.text() else {
            return;
        };
        if !self.is_live() || !self.is_dut_open(dut_id) {
            return;
        }
        let bracketed_paste = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .is_some_and(|s| s.bracketed_paste);
        let Some(bytes) = prepare_paste_bytes(
            &text,
            bracketed_paste,
            self.settings.serial.trim_trailing_whitespace_on_paste,
        ) else {
            return;
        };
        self.scroll_terminal_on_input();
        let _ = self.core.enqueue_session_write_bytes(dut_id, bytes);
    }

    pub(crate) fn apply_terminal_history_page(
        &mut self,
        target_dut: &str,
        screen: ScreenSnapshot,
        res_skip: usize,
        earlier: usize,
        row_height: Pixels,
    ) -> usize {
        // Measure count and row height before prepending while uniform_list still holds the old total.
        let count_before = self
            .terminals
            .get(target_dut)
            .map_or(0, TerminalBuffer::list_item_count);
        let effective_row_h = self.effective_terminal_row_height(count_before, row_height);
        let Some(buf) = self.terminals.get_mut(target_dut) else {
            return 0;
        };
        let added = buf.prepend_terminal_history(screen, res_skip, earlier);
        if added > 0 && self.active_tab_dut.as_deref() == Some(target_dut) {
            let scroll = self.terminal_scroll.0.borrow().base_handle.clone();
            let mut offset = scroll.offset();
            #[expect(
                clippy::cast_precision_loss,
                reason = "history page row counts fit accurately inside f32"
            )]
            let shift_px = effective_row_h * (added as f32);
            offset.y = (offset.y - shift_px).min(px(0.));
            scroll.set_offset(offset);
            self.smooth_scroll_main.active = false;
            self.smooth_scroll_main.target_y = f32::from(offset.y);
        }
        added
    }

    pub(crate) fn scroll_terminal_history(
        &mut self,
        dut_id: &str,
        delta: Pixels,
        row_height: Pixels,
        cx: &mut Context<Self>,
    ) {
        if !self.is_live() || !self.is_dut_open(dut_id) {
            return;
        }
        let (wheel_offset, max_y) = {
            let state = self.terminal_scroll.0.borrow();
            (
                state.base_handle.offset().y,
                state.base_handle.max_offset().y,
            )
        };
        if delta <= px(0.) || wheel_offset < -(row_height * HISTORY_PREFETCH_ROWS) {
            return;
        }
        let scrollback_cap = self
            .settings
            .serial
            .scrollback_rows
            .map_or(LIVE_SCROLLBACK_CAP_HINT, |v| v as usize)
            .min(LIVE_SCROLLBACK_CAP_HINT);
        let Some(buf) = self.terminals.get_mut(dut_id) else {
            return;
        };
        if buf.scrollback_pending.is_some() {
            return;
        }
        if max_y <= px(0.) && buf.displayed_rows_len() < scrollback_cap {
            return;
        }
        buf.freeze_displayed_tail();
        let Some(skip) = buf.next_history_skip() else {
            return;
        };
        let req_id = uuid::Uuid::new_v4();
        buf.scrollback_pending = Some(req_id);
        let core = Arc::clone(&self.core);
        let dut = dut_id.to_owned();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_executor()
                .spawn(async move { core.session_history(&dut, skip) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let target_dut = dut_id_from_target(&fetched);
                let Some(buf) = this.terminals.get_mut(&target_dut) else {
                    for b in this.terminals.values_mut() {
                        if b.scrollback_pending == Some(req_id) {
                            b.scrollback_pending = None;
                        }
                    }
                    return;
                };
                if buf.scrollback_pending != Some(req_id) {
                    return;
                }
                buf.scrollback_pending = None;
                if let Ok(val) = fetched
                    && let Some(screen_val) = val.get("screen").cloned()
                    && let Ok(screen) = serde_json::from_value::<ScreenSnapshot>(screen_val)
                {
                    let res_skip = val
                        .get("skip")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(skip);
                    let earlier = val
                        .get("earlier")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|v| usize::try_from(v).ok())
                        .unwrap_or(0);
                    let added = this.apply_terminal_history_page(
                        &target_dut,
                        screen,
                        res_skip,
                        earlier,
                        row_height,
                    );
                    if added > 0 {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn render_find_bar(
        &mut self,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.find.query.clone();
        let count = self.find.count();
        let scope = self.terminal_find_scope();
        let binding = find_form_binding(scope);
        let input_el = div().min_w_0().flex_1().child(text_field(
            self,
            &binding,
            In::Find,
            &query,
            i18n::label("findTerminal"),
            false,
            p,
            window,
            cx,
        ));

        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(42.))
            .px(px(8.))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .child(icon("search").size(px(15.)).text_color(p.muted))
            .child(input_el)
            .child(
                Button::new("find-regex")
                    .compact()
                    .w(px(30.))
                    .label(".*")
                    .tooltip(i18n::label("findRegex"))
                    .when(self.find.regex, |btn| {
                        btn.bg(p.accent_weak).text_color(p.accent)
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.find.regex = !this.find.regex;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .min_w_0()
                    .truncate()
                    .text_color(if self.find.error.is_some() {
                        p.red
                    } else {
                        p.muted
                    })
                    .child(SharedString::from(
                        self.find
                            .error
                            .clone()
                            .unwrap_or_else(|| self.find.status()),
                    )),
            )
            .children(
                [
                    (true, "find-prev", "↑", "findPrevious"),
                    (false, "find-next", "↓", "findNext"),
                ]
                .into_iter()
                .map(|(previous, id, label, tip)| {
                    Button::new(id)
                        .compact()
                        .w(px(28.))
                        .label(label)
                        .tooltip(i18n::label(tip))
                        .disabled(count == 0)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.step_terminal_find(previous);
                            cx.notify();
                        }))
                }),
            )
            .child(
                crate::components::icon_btn("find-close", "x", p)
                    .tooltip(i18n::label("close"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_terminal_find();
                        cx.notify();
                    })),
            )
    }

    pub(crate) fn render_baud_override_banner(
        dut_id: &str,
        info: &duthub_core::ipc::BaudOverrideInfo,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now_ms = duthub_core::audit::unix_ms();
        let remain_secs = info.expires_at_unix_ms.saturating_sub(now_ms) / 1000;
        let remain = if remain_secs >= 60 {
            format!("{}m{}s", remain_secs / 60, remain_secs % 60)
        } else {
            format!("{remain_secs}s")
        };
        let mut msg = i18n::message(
            "baudOverrideBanner",
            &[
                ("baud", &info.baud.to_string()),
                ("defaultBaud", &info.configured_baud.to_string()),
                ("remaining", &remain),
            ],
        );
        if let Some(reason) = info.reason.as_deref().filter(|s| !s.is_empty()) {
            msg.push_str(" — ");
            msg.push_str(reason);
        }
        let revert_dut = dut_id.to_owned();
        let default_baud = info.configured_baud;
        div()
            .id("terminal-baud-override-banner")
            .test_support()
            .px(px(12.))
            .py(px(6.))
            .bg(gpui_kit::Rgba {
                a: 0.14,
                ..p.accent
            })
            .border_b_1()
            .border_color(p.accent)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(icon("bolt").size(px(14.)).text_color(p.accent))
            .child(div().text_xs().text_color(p.text).child(msg))
            .child(
                Button::new("baud-override-revert")
                    .compact()
                    .label(SharedString::from(i18n::message(
                        "baudOverrideRevert",
                        &[("baud", &default_baud.to_string())],
                    )))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match this.core.session_revert_baud(&revert_dut) {
                            Ok(outcome) => {
                                this.refresh_config();
                                this.status_toast = Some(i18n::message(
                                    "baudOverrideReverted",
                                    &[("baud", &outcome.baud.to_string())],
                                ));
                            }
                            Err(err) => {
                                this.status_toast = Some(i18n::message(
                                    "baudSwitchFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        }
                        cx.notify();
                    })),
            )
    }

    pub(crate) fn render_garble_banner(
        dut_id: &str,
        stats: &GarbledStats,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pct = control_percent_text(stats.control_permille);
        let msg = if stats.log_guard_paused {
            let suppressed = if stats.suppressed_log_bytes >= 1024 {
                let tenths = stats.suppressed_log_bytes.saturating_mul(10) / 1024;
                format!("{}.{} KiB", tenths / 10, tenths % 10)
            } else {
                format!("{} B", stats.suppressed_log_bytes)
            };
            i18n::message(
                "garbledLogPausedDetail",
                &[("percent", &pct), ("suppressed", &suppressed)],
            )
        } else {
            format!(
                "{} ({pct}%)",
                i18n::message("garbledNoticeDetail", &[("percent", &pct)])
            )
        };
        let mut row = div()
            .px(px(12.))
            .py(px(6.))
            .bg(gpui_kit::Rgba { a: 0.16, ..p.warn })
            .border_b_1()
            .border_color(p.warn)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(icon("alert").size(px(14.)).text_color(p.warn))
            .child(div().text_xs().text_color(p.text).child(msg));

        for baud in GARBLE_BAUD_CHOICES {
            let target_dut = dut_id.to_owned();
            row = row.child(
                Button::new(SharedString::from(format!("garble-baud-{baud}")))
                    .compact()
                    .label(SharedString::from(baud.to_string()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match this.core.session_set_baud(&target_dut, baud) {
                            Ok(_) => {
                                this.refresh_config();
                                this.status_toast = Some(format!("{target_dut} @ {baud}"));
                            }
                            Err(err) => {
                                this.status_toast = Some(i18n::message(
                                    "baudSwitchFailed",
                                    &[("error", &err.to_string())],
                                ));
                            }
                        }
                        cx.notify();
                    })),
            );
        }

        let reconnect_dut = dut_id.to_owned();
        let reset_dut = dut_id.to_owned();
        row.child(
            Button::new("garble-reconnect")
                .compact()
                .label(i18n::label("reconnect"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.is_dut_open(&reconnect_dut)
                        || this.core.session_reconnect(&reconnect_dut).is_err()
                    {
                        this.open_session_for(&reconnect_dut);
                    }
                    cx.notify();
                })),
        )
        .child(
            Button::new("garble-reset")
                .compact()
                .label(i18n::label("resetTerminal"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.core.session_reset(&reset_dut).is_ok() {
                        if let Some(buf) = this.terminals.get_mut(&reset_dut) {
                            buf.reset_display();
                        }
                        this.reset_terminal_scroll();
                    }
                    cx.notify();
                })),
        )
    }

    pub(crate) fn render_terminal_tab_full(
        &mut self,
        dut_id: &str,
        p: &'static Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.is_dut_open(dut_id);
        let near_bottom = {
            let state = self.terminal_scroll.0.borrow();
            let offset = state.base_handle.offset().y;
            let max = state.base_handle.max_offset().y;
            max <= px(0.) || max + offset <= px(1.)
        };
        let scroll_on_output = self.settings.terminal.scroll_on_output;
        if let Some(buf) = self.terminals.get_mut(dut_id)
            && buf.follow_terminal_tail(near_bottom, scroll_on_output)
        {
            self.smooth_scroll_main.active = false;
            self.terminal_scroll.scroll_to_bottom();
        }
        // Resume a paused upward/downward drag auto-scroll once new history rows make scrolling possible.
        let resume_drag_gen = self
            .selection_drag_scroll
            .as_ref()
            .filter(|state| {
                state.target == WheelScrollTarget::MainTerminal
                    && state.dut_id == dut_id
                    && !state.scheduled
            })
            .and_then(|state| {
                let dragging = self
                    .terminals
                    .get(dut_id)
                    .and_then(|b| b.selection)
                    .is_some_and(|s| s.dragging);
                if !dragging {
                    return None;
                }
                let (top, bottom) =
                    self.selection_viewport_y_bounds(WheelScrollTarget::MainTerminal)?;
                let edge = classify_drag_edge(
                    f32::from(state.pointer.y),
                    f32::from(top),
                    f32::from(bottom),
                );
                let (off_y, max_y) = {
                    let s = self.terminal_scroll.0.borrow();
                    (
                        f32::from(s.base_handle.offset().y),
                        f32::from(s.base_handle.max_offset().y).max(0.0),
                    )
                };
                let can_move = match edge {
                    DragEdge::Above(_) => off_y < -0.5,
                    DragEdge::Below(_) => max_y + off_y > 0.5,
                    DragEdge::Inside => false,
                };
                can_move.then_some((state.generation, state.pointer, edge))
            });
        if let Some((generation, pointer, edge)) = resume_drag_gen {
            if let Some(state) = self.selection_drag_scroll.as_mut()
                && state.generation == generation
            {
                state.scheduled = true;
                state.last_tick = std::time::Instant::now();
            }
            let _ = self.apply_terminal_selection_drag_point(dut_id, pointer, edge, window);
            Self::schedule_selection_drag_scroll_tick(generation, window, cx);
        }
        if self.find.open {
            self.refresh_terminal_find(cx);
        }

        let (font_family, font_size, cell_width) = self.terminal_font_metrics(window);
        let row_height = terminal_row_height(font_size, window);
        if open && self.is_live() {
            let (left_w, right_w) = self.active_pane_widths(window.viewport_size().width);
            let (cols, rows) = terminal_grid_for(window, left_w + right_w, cell_width, row_height);
            if self.term_grid != Some((cols, rows))
                && self.core.session_resize(dut_id, cols, rows).is_ok()
            {
                self.term_grid = Some((cols, rows));
            }
        }

        let garbled_stats = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .filter(|s| s.garbled.level == GarbleLevel::Garbled || s.garbled.log_guard_paused)
            .map(|s| s.garbled.clone());
        let baud_override_info = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .and_then(|s| s.baud_override.clone());
        let terminal_context = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .and_then(|s| s.terminal_context.as_deref().cloned());
        let device_cursor_style = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .and_then(|s| s.cursor_style);
        let item_count = self
            .terminals
            .get(dut_id)
            .map_or(0, TerminalBuffer::list_item_count);
        let selection_colors = resolve_selection_colors(&self.settings.serial, p, self.theme_mode);
        let cursor_visual = resolve_cursor_visual(
            &self.settings.serial,
            device_cursor_style,
            self.system_blink_ms,
            self.is_cursor_typing_solid(),
        );
        let scroll_dut = dut_id.to_owned();
        let left_dut = dut_id.to_owned();
        let middle_dut = dut_id.to_owned();
        let right_dut = dut_id.to_owned();
        let list_dut = dut_id.to_owned();
        let weak = cx.entity().downgrade();
        let weak_scroll = weak.clone();

        let mut viewport = div()
            .id("terminal-viewport")
            .test_support()
            .relative()
            .flex()
            .flex_1()
            .flex_col()
            .min_h_0()
            .pl(px(19.))
            .pt(px(12.))
            .pb(px(32.))
            .bg(p.term)
            .text_size(font_size)
            .line_height(row_height)
            .font_family(font_family)
            .cursor_text()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    if this.overlay_blocks_terminal(window, cx) {
                        return;
                    }
                    if this.cancel_sticky_autoscroll() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    window.focus(&this.focus, cx);
                    if this.settings.serial.paste_on_right_click {
                        this.terminal_ctx = None;
                        this.clear_terminal_selection(&right_dut);
                        this.paste_terminal(&right_dut, cx);
                    } else {
                        this.terminal_ctx =
                            Some((f32::from(ev.position.x), f32::from(ev.position.y)));
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    if this.overlay_blocks_terminal(window, cx) {
                        return;
                    }
                    if this.cancel_sticky_autoscroll() {
                        cx.stop_propagation();
                        cx.notify();
                        return;
                    }
                    this.terminal_ctx = None;
                    window.focus(&this.focus, cx);
                    this.begin_terminal_selection(&left_dut, ev, window);
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    if this.overlay_blocks_terminal(window, cx) {
                        return;
                    }
                    this.terminal_ctx = None;
                    window.focus(&this.focus, cx);
                    this.handle_viewport_middle_down(
                        WheelScrollTarget::MainTerminal,
                        &middle_dut,
                        ev.position,
                        row_height,
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(
                canvas(
                    |bounds, _, _| bounds,
                    move |bounds, _, window, _| {
                        let weak_inner = weak_scroll.clone();
                        let dut_inner = scroll_dut.clone();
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
                                            WheelScrollTarget::MainTerminal,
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
            );

        if item_count == 0 {
            viewport = viewport.child(div().text_size(font_size).text_color(p.muted).child(
                if open {
                    i18n::label("terminalWaiting")
                } else {
                    i18n::label("terminalSelectHint")
                },
            ));
        } else {
            let list = uniform_list("terminal-list", item_count, move |range, _window, cx| {
                let Some(workbench) = weak.upgrade() else {
                    return Vec::new();
                };
                let this = workbench.read(cx);
                let Some(buf) = this.terminals.get(&list_dut) else {
                    return Vec::new();
                };
                let selection = buf.selection;
                let copy_flash = buf.copy_flash;
                let mut items = Vec::with_capacity(range.end.saturating_sub(range.start));
                for idx in range {
                    let row_char_len = buf
                        .list_item_text(idx)
                        .map_or(0, |text| text.chars().count());
                    let sel_range = selection.and_then(|sel| sel.row_range(idx, row_char_len));
                    let flash_range = copy_flash.and_then(|flash| {
                        flash
                            .selection
                            .row_range(idx, row_char_len)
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
                    match buf.list_item(idx) {
                        Some(TerminalListItem::SnapshotRow { row, cursor_char }) => {
                            let logical = buf.snapshot_logical_line_for_item(
                                idx,
                                active_agent_highlight(&this.compiled_highlight_rules),
                                this.term_grid.map(|(cols, _)| cols),
                            );
                            items.push(render_snapshot_row_item(
                                idx,
                                row,
                                logical.as_ref(),
                                cursor_char,
                                &this.compiled_highlight_rules,
                                effective_range,
                                selection_visual,
                                cursor_visual,
                                this.find.row(idx),
                                row_height,
                                font_size,
                                p,
                            ));
                        }
                        Some(TerminalListItem::Chunk(chunk)) => {
                            items.push(render_chunk_line_item(
                                idx,
                                chunk,
                                effective_range,
                                selection_visual,
                                this.find.row(idx),
                                row_height,
                                font_size,
                                p,
                            ));
                        }
                        Some(TerminalListItem::PlainLine(line)) => {
                            items.push(render_plain_line_item(
                                idx,
                                line,
                                effective_range,
                                selection_visual,
                                this.find.row(idx),
                                row_height,
                                font_size,
                                p,
                            ));
                        }
                        None => {}
                    }
                }
                items
            })
            .track_scroll(&self.terminal_scroll)
            .flex_1()
            .w_full();

            viewport = viewport.child(list);
        }

        let find_open = self.find.open;
        let find_bar = find_open.then(|| self.render_find_bar(p, window, cx).into_any_element());
        let baud_override_bar = baud_override_info
            .as_ref()
            .map(|info| Self::render_baud_override_banner(dut_id, info, p, cx).into_any_element());
        let garble_bar = garbled_stats
            .as_ref()
            .map(|stats| Self::render_garble_banner(dut_id, stats, p, cx).into_any_element());

        let mut root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .bg(p.term);
        if let Some(bar) = baud_override_bar {
            root = root.child(bar);
        }
        if let Some(bar) = garble_bar {
            root = root.child(bar);
        }
        if let Some(bar) = find_bar {
            root = root.child(bar);
        }
        let osc_context_bar = terminal_context
            .as_ref()
            .and_then(|ctx| render_osc_context_bar(ctx, p).map(IntoElement::into_any_element));
        let mut root = root.child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(viewport)
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.terminal_scroll)
                            .id("terminal-scrollbar")
                            .mode(ScrollbarMode::Always),
                    ),
                ),
        );
        if let Some(bar) = osc_context_bar {
            root = root.child(bar);
        }
        root.into_any_element()
    }

    pub(crate) fn render_terminal_ctx_menu(
        &self,
        x: f32,
        y: f32,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(active_dut) = self.active_tab_dut.clone() else {
            return div().into_any_element();
        };
        let mut menu = div()
            .id("terminal-ctx")
            .min_w(px(140.0))
            .bg(p.surface)
            .border_1()
            .border_color(p.border)
            .rounded(px(9.0))
            .shadow_lg()
            .p(px(6.0))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.terminal_ctx = None;
                cx.notify();
            }));

        let item = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .text_size(px(12.0))
                .whitespace_nowrap()
                .text_color(p.text)
                .cursor_pointer()
                .hover(|s| s.bg(p.hover))
                .child(SharedString::from(label))
        };

        let dut_reconnect = active_dut.clone();
        let dut_reset = active_dut.clone();
        let dut_paste = active_dut.clone();
        let dut_copy = active_dut.clone();
        let dut_clear = active_dut;

        menu = menu
            .child(
                item("tctx-reconnect", i18n::label("reconnect")).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        this.terminal_ctx = None;
                        if !this.is_dut_open(&dut_reconnect)
                            || this.core.session_reconnect(&dut_reconnect).is_err()
                        {
                            this.open_session_for(&dut_reconnect);
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(
                item("tctx-reset", i18n::label("resetTerminal")).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        this.terminal_ctx = None;
                        if this.core.session_reset(&dut_reset).is_ok() {
                            if let Some(buf) = this.terminals.get_mut(&dut_reset) {
                                buf.reset_display();
                            }
                            this.reset_terminal_scroll();
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(
                item("tctx-find", i18n::label("findTerminal")).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        this.terminal_ctx = None;
                        this.find.open = !this.find.open;
                        if !this.find.open {
                            this.find.reset_results();
                        }
                        cx.notify();
                    }),
                ),
            )
            .child(item("tctx-paste", i18n::label("paste")).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.terminal_ctx = None;
                    window.focus(&this.focus, cx);
                    this.clear_terminal_selection(&dut_paste);
                    this.paste_terminal(&dut_paste, cx);
                    cx.notify();
                }),
            ))
            .child(item("tctx-copy", i18n::label("copyOutput")).on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.terminal_ctx = None;
                    window.focus(&this.focus, cx);
                    if !this.copy_terminal_selection(&dut_copy, true, cx)
                        && let Some(buf) = this.terminals.get(&dut_copy)
                    {
                        copy_text(cx, &buf.plain_text());
                    }
                    cx.notify();
                }),
            ))
            .child(
                item("tctx-clear", i18n::label("clearTerminal")).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        cx.stop_propagation();
                        this.terminal_ctx = None;
                        if let Some(buf) = this.terminals.get_mut(&dut_clear) {
                            buf.chunks.clear();
                            buf.scrollback = None;
                            buf.scrollback_pending = None;
                            buf.selection = None;
                            buf.selection_anchor = None;
                            buf.copy_flash = None;
                        }
                        this.stop_selection_drag_scroll(WheelScrollTarget::MainTerminal);
                        this.reset_terminal_scroll();
                        cx.notify();
                    }),
                ),
            );

        deferred(
            anchored()
                .position(Point::new(px(x), px(y)))
                .snap_to_window()
                .child(menu),
        )
        .with_priority(10)
        .into_any_element()
    }

    pub(crate) fn render_command_dock(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        if !self.settings.terminal.show_command_bar || self.settings.commands.is_empty() {
            return div().flex_1().into_any_element();
        }
        let active_dut = self.active_tab_dut.clone();
        let can_run = active_dut
            .as_deref()
            .is_some_and(|id| self.is_live() && self.is_dut_open(id));
        let mut dock = div()
            .id("command-dock")
            .test_support()
            .flex()
            .items_center()
            .flex_1()
            .min_w_0()
            .gap(px(4.))
            .overflow_x_scroll();
        for (index, cmd) in self.settings.commands.iter().enumerate() {
            let value = cmd.value.clone();
            let target_dut = active_dut.clone();
            let glyph = if cmd.icon.is_empty() {
                "bolt"
            } else {
                cmd.icon.as_str()
            };
            dock = dock.child(
                div()
                    .id(SharedString::from(format!("dock-cmd-{index}")))
                    .test_support()
                    .when(can_run, |btn| {
                        btn.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(ref dut_id) = target_dut {
                                    this.scroll_terminal_on_input();
                                    if let Err(err) = this.core.session_write_line(dut_id, &value) {
                                        this.handle_serial_write_error(
                                            dut_id,
                                            &err.to_string(),
                                            cx,
                                        );
                                    }
                                }
                                cx.notify();
                            }))
                    })
                    .when(!can_run, |btn| btn.opacity(0.55))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .h(px(26.))
                    .flex_none()
                    .whitespace_nowrap()
                    .px(px(7.))
                    .rounded(px(5.))
                    .text_size(px(11.5))
                    .font_family(theme::MONO_FONT)
                    .text_color(p.muted)
                    .hover(|s| s.bg(p.hover).text_color(p.text))
                    .child(icon(glyph).size(px(12.)).text_color(p.accent))
                    .child(SharedString::from(cmd.name.clone())),
            );
        }
        dock.into_any_element()
    }

    pub(crate) fn handle_terminal_key_event(
        &mut self,
        dut_id: &str,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let k = &event.keystroke;
        let key = k.key.as_str();
        let key_char = k.key_char.as_deref();
        let ctrl = k.modifiers.control;
        let shift = k.modifiers.shift;
        let alt = k.modifiers.alt;

        if key == "escape" && self.terminal_ctx.take().is_some() {
            return;
        }

        // Ctrl+F toggles terminal find bar
        if ctrl && !shift && key.eq_ignore_ascii_case("f") {
            self.find.open = !self.find.open;
            if self.find.open {
                let query = self.find.query.clone();
                let scope = self.terminal_find_scope();
                let binding = find_form_binding(scope);
                let state = crate::inputs::ensure_line_editor(
                    self,
                    &binding,
                    In::Find,
                    &query,
                    i18n::label("findTerminal"),
                    false,
                    window,
                    cx,
                );
                state.update(cx, |s, cx| s.focus(window, cx));
            } else {
                self.close_terminal_find();
            }
            return;
        }
        if self.find.open && key == "escape" {
            self.close_terminal_find();
            return;
        }

        // Ctrl + / - / 0 zoom
        if ctrl && (key == "=" || key == "+") {
            self.adjust_font_size(0.5);
            return;
        }
        if ctrl && key == "-" {
            self.adjust_font_size(-0.5);
            return;
        }
        if ctrl && key == "0" {
            self.reset_font_size();
            return;
        }

        // Selection copy (`Ctrl+Shift+C`, `Ctrl+Insert`, or `Ctrl+C` when selection non-empty)
        let copy_shortcut = (ctrl && shift && key.eq_ignore_ascii_case("c"))
            || (k.modifiers.platform && !ctrl && !alt && key.eq_ignore_ascii_case("c"))
            || (ctrl && !shift && !alt && key == "insert");
        let smart_ctrl_c = ctrl
            && !shift
            && !alt
            && !k.modifiers.platform
            && key.eq_ignore_ascii_case("c")
            && self.has_terminal_selection(dut_id);
        if copy_shortcut || smart_ctrl_c {
            if !self.copy_terminal_selection(dut_id, smart_ctrl_c, cx)
                && copy_shortcut
                && let Some(buf) = self.terminals.get(dut_id)
            {
                cx.write_to_clipboard(ClipboardItem::new_string(buf.plain_text()));
                self.status_toast = Some("Copied terminal buffer".to_owned());
            }
            return;
        }

        // Paste shortcuts (`Ctrl+V`, `Ctrl+Shift+V`, `Shift+Insert`)
        let paste_shortcut = (ctrl && key.eq_ignore_ascii_case("v"))
            || (k.modifiers.platform && !ctrl && !alt && key.eq_ignore_ascii_case("v"))
            || (shift && !ctrl && !alt && key == "insert");
        if paste_shortcut {
            self.clear_terminal_selection(dut_id);
            self.paste_terminal(dut_id, cx);
            return;
        }

        if !self.is_live() || !self.is_dut_open(dut_id) || alt || k.modifiers.platform {
            return;
        }

        if ctrl {
            if let [b @ b'a'..=b'z'] = key.as_bytes() {
                self.note_terminal_key_input(cx);
                self.clear_terminal_selection(dut_id);
                self.scroll_terminal_on_input();
                let _ = self
                    .core
                    .enqueue_session_write_bytes(dut_id, vec![b - b'a' + 1]);
            }
            return;
        }

        let app_cursor = self
            .terminals
            .get(dut_id)
            .and_then(|b| b.snapshot.as_ref())
            .is_some_and(|s| s.application_cursor);
        let enter_bytes = serial_enter_bytes(self.settings.serial.enter_ending);
        let bs_byte = serial_backspace_byte(self.settings.serial.backspace);
        let arrow_prefix = arrow_escape_prefix(app_cursor);

        let bytes: Option<Vec<u8>> = match key {
            "enter" => Some(enter_bytes.to_vec()),
            "backspace" => Some(vec![bs_byte]),
            "tab" => Some(if shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }),
            "escape" => Some(b"\x1b".to_vec()),
            "delete" => Some(b"\x1b[3~".to_vec()),
            "pageup" => Some(b"\x1b[5~".to_vec()),
            "pagedown" => Some(b"\x1b[6~".to_vec()),
            "up" => Some(vec![0x1b, arrow_prefix, b'A']),
            "down" => Some(vec![0x1b, arrow_prefix, b'B']),
            "right" => Some(vec![0x1b, arrow_prefix, b'C']),
            "left" => Some(vec![0x1b, arrow_prefix, b'D']),
            "home" => Some(vec![0x1b, arrow_prefix, b'H']),
            "end" => Some(vec![0x1b, arrow_prefix, b'F']),
            _ => key_char
                .filter(|s| !s.is_empty())
                .map(|s| s.as_bytes().to_vec()),
        };

        if let Some(raw) = bytes {
            self.note_terminal_key_input(cx);
            self.clear_terminal_selection(dut_id);
            self.scroll_terminal_on_input();
            let _ = self.core.enqueue_session_write_bytes(dut_id, raw);
        }
    }

    pub(crate) fn handle_terminal_tab_action(
        &mut self,
        back_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) || self.overlay_blocks_terminal(window, cx) {
            cx.propagate();
            return;
        }
        let Some(dut_id) = self.active_tab_dut.clone() else {
            cx.propagate();
            return;
        };
        if self.is_live() && self.is_dut_open(&dut_id) {
            let raw = if back_tab {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            };
            self.note_terminal_key_input(cx);
            self.clear_terminal_selection(&dut_id);
            self.scroll_terminal_on_input();
            let _ = self.core.enqueue_session_write_bytes(&dut_id, raw);
            cx.notify();
        }
    }
}

fn dut_id_from_target(result: &anyhow::Result<serde_json::Value>) -> String {
    result
        .as_ref()
        .ok()
        .and_then(|v| v.get("dutId"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Format passive OSC 3008 context into compact breadcrumb labels for the terminal status bar.
fn format_osc_context_breadcrumb(ctx: &TerminalContextSnapshot) -> Vec<(String, bool)> {
    let mut parts = Vec::new();
    if ctx.stack.len() > 1 {
        let chain: Vec<&str> = ctx
            .stack
            .iter()
            .filter_map(|frame| {
                frame
                    .container
                    .as_deref()
                    .or(frame.vm.as_deref())
                    .or(frame.kind.as_deref())
            })
            .collect();
        if !chain.is_empty() {
            let accent = matches!(
                ctx.kind.as_deref(),
                Some("elevate" | "container" | "vm" | "remote")
            );
            parts.push((chain.join(" › "), accent));
        }
    } else if let Some(kind) = ctx.kind.as_deref() {
        let accent = matches!(kind, "elevate" | "container" | "vm" | "remote");
        parts.push((kind.to_owned(), accent));
    }

    match (ctx.user.as_deref(), ctx.hostname.as_deref()) {
        (Some(user), Some(host)) => parts.push((format!("{user}@{host}"), false)),
        (Some(user), None) => parts.push((user.to_owned(), false)),
        (None, Some(host)) => parts.push((host.to_owned(), false)),
        (None, None) => {}
    }
    if let Some(container) = ctx.container.as_deref()
        && ctx.stack.len() <= 1
    {
        parts.push((
            format!("{}:{container}", i18n::label("oscContextContainer")),
            true,
        ));
    }
    if let Some(vm) = ctx.vm.as_deref()
        && ctx.stack.len() <= 1
    {
        parts.push((format!("{}:{vm}", i18n::label("oscContextVm")), true));
    }
    if let Some(cwd) = ctx.cwd.as_deref() {
        parts.push((cwd.to_owned(), false));
    }
    if let Some(boot_id) = ctx.boot_id.as_deref() {
        let short: String = boot_id.chars().take(8).collect();
        parts.push((format!("{}:{short}", i18n::label("oscContextBoot")), false));
    }
    if let Some(exit) = ctx.last_exit.as_deref() {
        let label = match exit {
            "success" | "0" => i18n::label("oscContextExitOk"),
            "failure" => i18n::label("oscContextExitFail"),
            other => other,
        };
        let is_err = !matches!(exit, "success" | "0");
        parts.push((format!("{}:{label}", i18n::label("oscContextExit")), is_err));
    }
    parts
}

fn render_osc_context_bar(ctx: &TerminalContextSnapshot, p: &Palette) -> Option<impl IntoElement> {
    let parts = format_osc_context_breadcrumb(ctx);
    if parts.is_empty() {
        return None;
    }
    let mut bar = div()
        .id("terminal-osc-context-bar")
        .test_support()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(8.))
        .px(px(12.))
        .py(px(3.))
        .bg(p.rail)
        .border_t_1()
        .border_color(p.line)
        .text_xs()
        .text_color(p.muted)
        .child(
            div()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(p.text)
                .child(i18n::label("oscContextLabel")),
        );
    for (text, accent) in parts {
        let color = if accent { p.accent } else { p.muted };
        bar = bar.child(div().text_color(color).child(SharedString::from(text)));
    }
    Some(bar)
}

#[cfg(test)]
mod tests {
    use super::format_osc_context_breadcrumb;
    use duthub_core::ipc::{TerminalContextFrame, TerminalContextSnapshot};

    #[test]
    fn ut_osc_context_breadcrumb_formats_nested_and_partial_contexts() {
        let partial = TerminalContextSnapshot {
            kind: Some("shell".into()),
            user: Some("root".into()),
            hostname: Some("debian13".into()),
            cwd: Some("/etc".into()),
            boot_id: Some("9c12abcd-0000-0000-0000-000000000001".into()),
            depth: 1,
            ..TerminalContextSnapshot::default()
        };
        let chips = format_osc_context_breadcrumb(&partial);
        assert!(chips.iter().any(|(t, _)| t == "shell"));
        assert!(chips.iter().any(|(t, _)| t == "root@debian13"));
        assert!(chips.iter().any(|(t, _)| t == "/etc"));
        assert!(chips.iter().any(|(t, _)| t.ends_with(":9c12abcd")));

        // Numeric exit codes: "0" / "success" stay muted, non-zero codes accent as failures.
        for ok_code in ["0", "success"] {
            let ok_ctx = TerminalContextSnapshot {
                last_exit: Some(ok_code.into()),
                ..TerminalContextSnapshot::default()
            };
            let ok_chips = format_osc_context_breadcrumb(&ok_ctx);
            assert!(
                ok_chips
                    .iter()
                    .any(|(t, accent)| t.contains(':') && !accent),
                "expected non-accented exit chip for {ok_code}: {ok_chips:?}"
            );
        }
        for fail_code in ["1", "127", "failure"] {
            let fail_ctx = TerminalContextSnapshot {
                last_exit: Some(fail_code.into()),
                ..TerminalContextSnapshot::default()
            };
            let fail_chips = format_osc_context_breadcrumb(&fail_ctx);
            assert!(
                fail_chips
                    .iter()
                    .any(|(t, accent)| t.contains(':') && *accent),
                "expected accented exit chip for {fail_code}: {fail_chips:?}"
            );
        }

        // Empty context yields no breadcrumb items.
        assert_eq!(
            format_osc_context_breadcrumb(&TerminalContextSnapshot::default()),
            [] as [(String, bool); 0]
        );

        let nested = TerminalContextSnapshot {
            kind: Some("elevate".into()),
            user: Some("root".into()),
            hostname: Some("rk3588".into()),
            container: Some("edge".into()),
            last_exit: Some("failure".into()),
            depth: 2,
            stack: vec![
                TerminalContextFrame {
                    id: "1".into(),
                    kind: Some("shell".into()),
                    ..TerminalContextFrame::default()
                },
                TerminalContextFrame {
                    id: "2".into(),
                    kind: Some("elevate".into()),
                    container: Some("edge".into()),
                    ..TerminalContextFrame::default()
                },
            ],
            ..TerminalContextSnapshot::default()
        };
        let nested_chips = format_osc_context_breadcrumb(&nested);
        assert!(
            nested_chips
                .iter()
                .any(|(t, accent)| t == "shell › edge" && *accent)
        );
        let exit_prefix = format!("{}:", super::i18n::label("oscContextExit"));
        assert!(
            nested_chips
                .iter()
                .any(|(t, accent)| t.starts_with(&exit_prefix) && *accent)
        );
    }
}
