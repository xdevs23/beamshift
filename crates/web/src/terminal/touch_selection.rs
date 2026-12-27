// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::mem;
use std::rc::Rc;

use beamshift_contracts::TermRow;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlCanvasElement, MouseEvent, PointerEvent};

use super::link_copy::{
    LinkCopyController, LinkCopyState, show_paste_failure, show_terminal_toast,
};
use super::selection::{
    BufferPos, SelectionCache, SelectionCoords, SelectionOrigin, SelectionState,
    missing_lines_toast, request_missing_history_lines, visible_selection_range,
    widen_scrollback_to_whole_glyphs,
};
use super::{
    CELL_HEIGHT_PX, CellPos, LiveTermConn, PasteCtx, TermGridState, clear_grid_selection,
    extract_selection_text, float_to_u16, paint_canvas, send_pasted_text, send_to_live_conn,
    warn_terminal_failure, widen_to_whole_glyphs,
};
use crate::clipboard;
use crate::icons::{IconCheck, IconClipboardPaste, IconClose, IconCopy, IconLink};
use crate::links::LinkTarget;
use crate::spinner::Spinner;
use crate::styles::POP_SHEET;

// Product choice: the visible teardrop of a selection handle.
const HANDLE_DROP_PX: f64 = 20.0;
// Product choice: the minimum comfortable touch target for a thumb.
const HANDLE_HIT_PX: f64 = 44.0;
const HANDLE_REACH_BELOW_ROW_PX: f64 = f64::midpoint(HANDLE_DROP_PX, HANDLE_HIT_PX);
// Product choice: the glass bar keeps a thin rim around its thumb-sized buttons.
const ACTION_BAR_PADDING_PX: f64 = 4.0;
const ACTION_BAR_HEIGHT_PX: f64 = HANDLE_HIT_PX + 2.0 * ACTION_BAR_PADDING_PX;
const ACTION_BAR_GAP_PX: f64 = 8.0;

const ACTION_BUTTON: &str = "h-full px-3.5 inline-flex items-center gap-2 whitespace-nowrap rounded-[10px] text-[13.5px] font-medium text-text-strong hover:bg-hover active:bg-active transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus";
const LINK_ICON_BUTTON_BASE: &str = "h-full aspect-square min-w-[44px] grid place-items-center rounded-[10px] transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus";
const LINK_ICON_BUTTON_IDLE: &str = "text-text-strong hover:bg-hover active:bg-active";
const LINK_ICON_BUTTON_LOADING: &str = "text-text-muted";
const LINK_ICON_BUTTON_COPIED: &str =
    "text-done bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)]";
const CLOSE_BUTTON: &str = "h-full aspect-square grid place-items-center rounded-[10px] text-text-muted hover:bg-hover hover:text-text-strong active:bg-active transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus";
const LINK_COPIED_RESET_MS: i32 = 2_400;

#[derive(Debug, Clone, Copy, PartialEq)]
struct OverlayPoint {
    left_px: f64,
    top_px: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ActionBarAnchor {
    center_x_px: f64,
    top_px: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct TouchSelectionLayout {
    start_handle: OverlayPoint,
    end_handle: OverlayPoint,
    action_bar: ActionBarAnchor,
    link: Option<LinkTarget>,
}

impl TouchSelectionLayout {
    fn of(
        start: CellPos,
        end: CellPos,
        cell_width: f64,
        cols: u16,
        link: Option<LinkTarget>,
    ) -> Self {
        let start_handle = CellBoundary::before(start).point(cell_width);
        let end_handle = CellBoundary::after(end).point(cell_width);
        let center_x_px = if start.row == end.row {
            f64::midpoint(start_handle.left_px, end_handle.left_px)
        } else {
            f64::from(cols) * cell_width / 2.0
        };
        let room_above = f64::from(start.row) * CELL_HEIGHT_PX;
        let top_px = if room_above >= ACTION_BAR_HEIGHT_PX + ACTION_BAR_GAP_PX {
            room_above - ACTION_BAR_GAP_PX - ACTION_BAR_HEIGHT_PX
        } else {
            end_handle.top_px + HANDLE_REACH_BELOW_ROW_PX + ACTION_BAR_GAP_PX
        };
        Self {
            start_handle,
            end_handle,
            action_bar: ActionBarAnchor {
                center_x_px,
                top_px,
            },
            link,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellBoundary {
    row: u16,
    col: u16,
}

impl CellBoundary {
    const fn before(cell: CellPos) -> Self {
        Self {
            row: cell.row,
            col: cell.col,
        }
    }

    const fn after(cell: CellPos) -> Self {
        Self {
            row: cell.row,
            col: cell.col.saturating_add(1),
        }
    }

    fn point(self, cell_width: f64) -> OverlayPoint {
        OverlayPoint {
            left_px: f64::from(self.col) * cell_width,
            top_px: (f64::from(self.row) + 1.0) * CELL_HEIGHT_PX,
        }
    }

    fn nearest(canvas: &HtmlCanvasElement, state: &TermGridState, x: f64, y: f64) -> Self {
        let rect = canvas.get_bounding_client_rect();
        let col = float_to_u16(((x - rect.left()) / state.cell_width).round()).min(state.cols);
        let row = float_to_u16(((y - rect.top()) / CELL_HEIGHT_PX - 0.5).floor())
            .min(state.rows.saturating_sub(1));
        Self { row, col }
    }

    fn cells_to(self, other: Self, cols: u16) -> Option<(CellPos, CellPos)> {
        let (low, high) = if self <= other {
            (self, other)
        } else {
            (other, self)
        };
        let start = if low.col >= cols {
            CellPos {
                row: low.row.checked_add(1)?,
                col: 0,
            }
        } else {
            CellPos {
                row: low.row,
                col: low.col,
            }
        };
        let end = match high.col.checked_sub(1) {
            Some(col) => CellPos { row: high.row, col },
            None => CellPos {
                row: high.row.checked_sub(1)?,
                col: cols.checked_sub(1)?,
            },
        };
        (start <= end).then_some((start, end))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BufferBoundary {
    row: u64,
    col: u16,
}

impl BufferBoundary {
    const fn before(pos: BufferPos) -> Self {
        Self {
            row: pos.row,
            col: pos.col,
        }
    }

    const fn after(pos: BufferPos) -> Self {
        Self {
            row: pos.row,
            col: pos.col.saturating_add(1),
        }
    }

    fn from_viewport(cell: CellBoundary, viewport_top: u64) -> Self {
        Self {
            row: viewport_top.saturating_add(u64::from(cell.row)),
            col: cell.col,
        }
    }

    fn cells_to(self, other: Self, cols: u16) -> Option<(BufferPos, BufferPos)> {
        let (low, high) = if self <= other {
            (self, other)
        } else {
            (other, self)
        };
        let start = if low.col >= cols {
            BufferPos {
                row: low.row.checked_add(1)?,
                col: 0,
            }
        } else {
            BufferPos {
                row: low.row,
                col: low.col,
            }
        };
        let end = match high.col.checked_sub(1) {
            Some(col) => BufferPos { row: high.row, col },
            None => BufferPos {
                row: high.row.checked_sub(1)?,
                col: cols.checked_sub(1)?,
            },
        };
        (start <= end).then_some((start, end))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixedBoundary {
    Viewport(CellBoundary),
    Scrollback(BufferBoundary),
}

fn fixed_boundary_for_handle(
    selection: SelectionState,
    handle: SelectionHandle,
) -> Option<FixedBoundary> {
    match selection.coords {
        SelectionCoords::Viewport { .. } => {
            let (start, end) = selection.coords.ordered_viewport()?;
            Some(FixedBoundary::Viewport(match handle {
                SelectionHandle::Start => CellBoundary::after(end),
                SelectionHandle::End => CellBoundary::before(start),
            }))
        }
        SelectionCoords::Scrollback { .. } => {
            let (start, end) = selection.coords.ordered_scrollback()?;
            Some(FixedBoundary::Scrollback(match handle {
                SelectionHandle::Start => BufferBoundary::after(end),
                SelectionHandle::End => BufferBoundary::before(start),
            }))
        }
    }
}

fn drag_scrollback_selection(
    fixed: BufferBoundary,
    tip: CellBoundary,
    viewport_top: u64,
    rows: u16,
    cols: u16,
    lines: &[TermRow],
    cache: &mut SelectionCache,
) -> Option<SelectionState> {
    let tip_buf = BufferBoundary::from_viewport(tip, viewport_top);
    let (start, end) = fixed.cells_to(tip_buf, cols)?;
    let (start, end) =
        widen_scrollback_to_whole_glyphs(lines, cache, viewport_top, rows, cols, start, end);
    let next = SelectionState::from_scrollback_range(start, end, SelectionOrigin::Touch);
    cache.sync_with_selection(next, viewport_top, lines);
    Some(next)
}

fn apply_handle_drag(state: &mut TermGridState, fixed: FixedBoundary, tip: CellBoundary) -> bool {
    match fixed {
        FixedBoundary::Viewport(fixed_cell) => {
            let Some((start, end)) = fixed_cell.cells_to(tip, state.cols) else {
                return false;
            };
            select_range(state, start, end)
        }
        FixedBoundary::Scrollback(fixed_buf) => {
            let viewport_top = state.viewport_top();
            let rows = state.rows;
            let cols = state.cols;
            let Some(next) = drag_scrollback_selection(
                fixed_buf,
                tip,
                viewport_top,
                rows,
                cols,
                &state.lines,
                &mut state.selection_cache,
            ) else {
                return false;
            };
            let changed = state.selection != Some(next);
            if changed {
                state.set_selection(Some(next));
            }
            state.links.pending_click = None;
            changed
        }
    }
}

fn touch_selection(state: &TermGridState) -> Option<SelectionState> {
    state
        .selection
        .filter(|selection| selection.origin == SelectionOrigin::Touch && selection.has_range())
}

pub(super) fn is_held(state: &TermGridState) -> bool {
    touch_selection(state).is_some()
}

pub(super) fn select_range(state: &mut TermGridState, start: CellPos, end: CellPos) -> bool {
    let (start, end) = widen_to_whole_glyphs(state, start, end);
    let next = SelectionState::from_viewport_range(
        start,
        end,
        SelectionOrigin::Touch,
        state.modes.alt_screen(),
        state.viewport_top(),
    );
    let changed = state.selection != Some(next);
    if changed {
        state.begin_selection(next);
    }
    state.links.pending_click = None;
    changed
}

pub(super) fn select_link_range(
    state: &mut TermGridState,
    start: CellPos,
    end: CellPos,
    target: LinkTarget,
) -> bool {
    let (start, end) = widen_to_whole_glyphs(state, start, end);
    let next = SelectionState::from_viewport_range(
        start,
        end,
        SelectionOrigin::Touch,
        state.modes.alt_screen(),
        state.viewport_top(),
    );
    let changed =
        state.selection != Some(next) || state.touch_selected_link.as_ref() != Some(&target);
    state.begin_selection(next);
    state.touch_selected_link = Some(target);
    state.links.pending_click = None;
    changed
}

pub(super) fn release(state: &mut TermGridState) {
    if is_held(state) {
        state.set_selection(None);
    }
}

pub(super) fn discard(canvas: &HtmlCanvasElement, grid: &RefCell<TermGridState>) {
    let mut state = grid.borrow_mut();
    if is_held(&state) {
        release(&mut state);
        paint_canvas(canvas, &state);
    }
}

pub(super) fn dismiss_held(canvas: &HtmlCanvasElement, grid: &RefCell<TermGridState>) -> bool {
    let held = is_held(&grid.borrow());
    discard(canvas, grid);
    held
}

pub(super) fn dismiss_highlight(canvas: &HtmlCanvasElement, grid: &RefCell<TermGridState>) -> bool {
    let mut state = grid.borrow_mut();
    let shown = state
        .selection
        .is_some_and(|selection| selection.has_range() && !selection.dragging);
    if shown {
        state.set_selection(None);
        paint_canvas(canvas, &state);
    }
    shown
}

pub(super) fn publish_layout(state: &TermGridState) {
    let next = touch_selection(state)
        .and_then(|selection| {
            visible_selection_range(selection, state.viewport_top(), state.rows, state.cols)
        })
        .map(|(start, end)| {
            TouchSelectionLayout::of(
                start,
                end,
                state.cell_width,
                state.cols,
                state.touch_selected_link.clone(),
            )
        });
    state.touch_selection_layout.maybe_update(|current| {
        let changed = *current != next;
        if changed {
            *current = next;
        }
        changed
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionHandle {
    Start,
    End,
}

impl SelectionHandle {
    const fn anchor_class(self) -> &'static str {
        match self {
            Self::Start => "absolute left-[var(--sel-start-x)] top-[var(--sel-start-y)]",
            Self::End => "absolute left-[var(--sel-end-x)] top-[var(--sel-end-y)]",
        }
    }

    const fn grip_class(self) -> &'static str {
        match self {
            Self::Start => {
                "absolute right-[calc((var(--sel-drop)_-_var(--sel-hit))/2)] top-[calc((var(--sel-drop)_-_var(--sel-hit))/2)] w-[var(--sel-hit)] h-[var(--sel-hit)] grid place-items-center pointer-events-auto touch-none cursor-grab"
            }
            Self::End => {
                "absolute left-[calc((var(--sel-drop)_-_var(--sel-hit))/2)] top-[calc((var(--sel-drop)_-_var(--sel-hit))/2)] w-[var(--sel-hit)] h-[var(--sel-hit)] grid place-items-center pointer-events-auto touch-none cursor-grab"
            }
        }
    }

    const fn drop_class(self) -> &'static str {
        match self {
            Self::Start => {
                "w-[var(--sel-drop)] h-[var(--sel-drop)] rounded-full rounded-tr-none bg-brand shadow-[0_1px_4px_var(--shade)] pointer-events-none"
            }
            Self::End => {
                "w-[var(--sel-drop)] h-[var(--sel-drop)] rounded-full rounded-tl-none bg-brand shadow-[0_1px_4px_var(--shade)] pointer-events-none"
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct HandleDrag {
    pointer_id: i32,
    fixed: FixedBoundary,
    grab_dx: f64,
    grab_dy: f64,
}

#[derive(Clone, Copy)]
struct SelectionTarget {
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    drag: StoredValue<Option<HandleDrag>, LocalStorage>,
    pasting: StoredValue<bool, LocalStorage>,
}

struct PasteInFlight(StoredValue<bool, LocalStorage>);

impl PasteInFlight {
    fn begin(pasting: StoredValue<bool, LocalStorage>) -> Option<Self> {
        let was_pasting = pasting.try_update_value(|in_flight| mem::replace(in_flight, true))?;
        (!was_pasting).then_some(Self(pasting))
    }
}

impl Drop for PasteInFlight {
    fn drop(&mut self) {
        self.0.set_value(false);
    }
}

impl SelectionTarget {
    fn canvas_and_grid(self) -> Option<(HtmlCanvasElement, Rc<RefCell<TermGridState>>)> {
        Some((
            self.paste_ctx.canvas_ref.try_get_untracked().flatten()?,
            self.grid.try_get_value()?,
        ))
    }

    fn grab_handle(
        self,
        event: &PointerEvent,
        handle: SelectionHandle,
        grip_ref: NodeRef<html::Div>,
    ) {
        event.prevent_default();
        event.stop_propagation();
        let Some((canvas, grid)) = self.canvas_and_grid() else {
            return;
        };
        let state = grid.borrow();
        let Some(selection) = touch_selection(&state) else {
            return;
        };
        let Some((start, end)) =
            visible_selection_range(selection, state.viewport_top(), state.rows, state.cols)
        else {
            return;
        };
        let Some(fixed) = fixed_boundary_for_handle(selection, handle) else {
            return;
        };
        let moving = match handle {
            SelectionHandle::Start => CellBoundary::before(start),
            SelectionHandle::End => CellBoundary::after(end),
        };
        let tip = moving.point(state.cell_width);
        let rect = canvas.get_bounding_client_rect();
        self.drag.set_value(Some(HandleDrag {
            pointer_id: event.pointer_id(),
            fixed,
            grab_dx: f64::from(event.client_x()) - (rect.left() + tip.left_px),
            grab_dy: f64::from(event.client_y()) - (rect.top() + tip.top_px),
        }));
        if let Some(grip) = grip_ref.try_get_untracked().flatten()
            && let Err(cause) = grip.set_pointer_capture(event.pointer_id())
        {
            warn_terminal_failure("capturing the selection handle pointer", &cause);
        }
    }

    fn drag_handle(self, event: &PointerEvent) {
        let Some(drag) = self
            .drag
            .try_get_value()
            .flatten()
            .filter(|drag| drag.pointer_id == event.pointer_id())
        else {
            return;
        };
        event.prevent_default();
        let Some((canvas, grid)) = self.canvas_and_grid() else {
            self.drag.set_value(None);
            return;
        };
        let changed = {
            let mut state = grid.borrow_mut();
            if touch_selection(&state).is_none() || event.buttons() == 0 {
                self.drag.set_value(None);
                return;
            }
            let tip = CellBoundary::nearest(
                &canvas,
                &state,
                f64::from(event.client_x()) - drag.grab_dx,
                f64::from(event.client_y()) - drag.grab_dy,
            );
            apply_handle_drag(&mut state, drag.fixed, tip)
        };
        if changed {
            if let Some(conn) = self.conn.try_get_value() {
                request_missing_history_lines(&grid, |msg| send_to_live_conn(&conn, msg));
            }
            paint_canvas(&canvas, &grid.borrow());
        }
    }

    fn release_handle(self, event: &PointerEvent) {
        let held = self
            .drag
            .try_get_value()
            .flatten()
            .is_some_and(|drag| drag.pointer_id == event.pointer_id());
        if held {
            self.drag.set_value(None);
        }
    }

    fn clear(self) {
        if let Some(grid) = self.grid.try_get_value() {
            clear_grid_selection(self.paste_ctx.canvas_ref, &grid);
        }
    }

    fn copy(self, on_toast: Callback<(String, bool)>) {
        let Some(grid) = self.grid.try_get_value() else {
            return;
        };
        let (copied_selection, selected) = {
            let state = grid.borrow();
            (state.selection, extract_selection_text(&state))
        };
        let Some(extracted) = selected else {
            self.clear();
            show_terminal_toast(on_toast, "Nothing selected", false);
            return;
        };
        if extracted.text.is_empty() {
            let notice = missing_lines_toast(false, extracted.missing_lines);
            show_terminal_toast(on_toast, &notice, true);
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        let missing_lines = extracted.missing_lines;
        self.paste_ctx.clear_captured_clipboard();
        let pending = clipboard::start_clipboard_text_write(&window, extracted.text);
        let canvas_ref = self.paste_ctx.canvas_ref;
        spawn_local(async move {
            match pending.finish().await {
                Ok(()) => {
                    if missing_lines > 0 {
                        let notice = missing_lines_toast(true, missing_lines);
                        show_terminal_toast(on_toast, &notice, true);
                    } else {
                        clear_selection_if_unchanged(canvas_ref, &grid, copied_selection);
                        show_terminal_toast(on_toast, "Copied", false);
                    }
                }
                Err(failure) => {
                    failure.report();
                    show_terminal_toast(on_toast, "Copy failed", true);
                }
            }
        });
    }

    fn paste(self, on_toast: Callback<(String, bool)>) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some((grid, conn)) = self.grid.try_get_value().zip(self.conn.try_get_value()) else {
            return;
        };
        let Some(pasting_tab) = self.tab_id.try_get_untracked() else {
            return;
        };
        let Some(in_flight) = PasteInFlight::begin(self.pasting) else {
            return;
        };
        let pasted_selection = grid.borrow().selection;
        let pending = match clipboard::start_clipboard_text_read(&window) {
            Ok(pending) => pending,
            Err(failure) => {
                show_paste_failure(on_toast, &failure);
                return;
            }
        };
        let paste_ctx = self.paste_ctx;
        let tab_id = self.tab_id;
        spawn_local(async move {
            match pending.finish().await {
                Ok(text) if text.is_empty() => {
                    clear_selection_if_unchanged(paste_ctx.canvas_ref, &grid, pasted_selection);
                    show_terminal_toast(on_toast, "Clipboard is empty", false);
                }
                Ok(text) => {
                    if tab_id.try_get_untracked().as_ref() != Some(&pasting_tab) {
                        web_sys::console::debug_1(&JsValue::from_str(
                            "terminal: dropped a paste because the active tab changed",
                        ));
                    } else if send_pasted_text(paste_ctx, &grid, &conn, text) {
                        clear_selection_if_unchanged(paste_ctx.canvas_ref, &grid, pasted_selection);
                    } else {
                        show_terminal_toast(on_toast, "Terminal disconnected", true);
                    }
                }
                Err(failure) => show_paste_failure(on_toast, &failure),
            }
            drop(in_flight);
        });
    }
}

fn clear_selection_if_unchanged(
    canvas_ref: NodeRef<html::Canvas>,
    grid: &RefCell<TermGridState>,
    expected: Option<SelectionState>,
) {
    let unchanged = grid.borrow().selection == expected;
    if unchanged {
        clear_grid_selection(canvas_ref, grid);
    }
}

fn css_px(
    layout: RwSignal<Option<TouchSelectionLayout>>,
    pick: fn(&TouchSelectionLayout) -> f64,
) -> impl Fn() -> String + Copy + 'static {
    move || {
        layout.with(|current| {
            current
                .as_ref()
                .map(|layout| format!("{:.2}px", pick(layout)))
                .unwrap_or_default()
        })
    }
}

#[component]
pub(super) fn TouchSelectionOverlay(
    layout: RwSignal<Option<TouchSelectionLayout>>,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let target = SelectionTarget {
        paste_ctx,
        grid,
        conn,
        tab_id,
        drag: StoredValue::new_local(None),
        pasting: StoredValue::new_local(false),
    };
    view! {
        <Show when=move || layout.with(Option::is_some)>
            <div
                class="absolute inset-0 pointer-events-none [container-type:size]"
                style:--sel-drop=format!("{HANDLE_DROP_PX}px")
                style:--sel-hit=format!("{HANDLE_HIT_PX}px")
                style:--sel-bar-h=format!("{ACTION_BAR_HEIGHT_PX}px")
                style:--sel-bar-pad=format!("{ACTION_BAR_PADDING_PX}px")
                style:--sel-start-x=css_px(layout, |layout| layout.start_handle.left_px)
                style:--sel-start-y=css_px(layout, |layout| layout.start_handle.top_px)
                style:--sel-end-x=css_px(layout, |layout| layout.end_handle.left_px)
                style:--sel-end-y=css_px(layout, |layout| layout.end_handle.top_px)
                style:--sel-bar-x=css_px(layout, |layout| layout.action_bar.center_x_px)
                style:--sel-bar-y=css_px(layout, |layout| layout.action_bar.top_px)
                on:click=|event: MouseEvent| event.stop_propagation()
                on:contextmenu=|event: MouseEvent| event.prevent_default()
            >
                <SelectionHandleGrip handle=SelectionHandle::Start target=target />
                <SelectionHandleGrip handle=SelectionHandle::End target=target />
                <SelectionActionBar layout=layout target=target on_toast=on_toast />
            </div>
        </Show>
    }
}

#[component]
fn SelectionHandleGrip(handle: SelectionHandle, target: SelectionTarget) -> impl IntoView {
    let grip_ref = NodeRef::<html::Div>::new();
    view! {
        <div class=handle.anchor_class()>
            <div
                node_ref=grip_ref
                class=handle.grip_class()
                aria-hidden="true"
                on:pointerdown=move |event| target.grab_handle(&event, handle, grip_ref)
                on:pointermove=move |event| target.drag_handle(&event)
                on:pointerup=move |event| target.release_handle(&event)
                on:pointercancel=move |event| target.release_handle(&event)
                on:lostpointercapture=move |event| target.release_handle(&event)
            >
                <span class=handle.drop_class()></span>
            </div>
        </div>
    }
}

#[component]
fn SelectionActionBar(
    layout: RwSignal<Option<TouchSelectionLayout>>,
    target: SelectionTarget,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let selected_link = Memo::new(move |_| {
        layout.with(|current| current.as_ref().and_then(|item| item.link.clone()))
    });
    let link_copy = LinkCopyController::new(None);
    let reset_on_link_change = Effect::new(move |_| {
        selected_link.track();
        link_copy.reset();
    });
    on_cleanup(move || reset_on_link_change.stop());

    let bar_class = format!(
        "{POP_SHEET} absolute left-[var(--sel-bar-x)] top-[var(--sel-bar-y)] h-[var(--sel-bar-h)] translate-x-[clamp(calc(10px_-_var(--sel-bar-x)),-50%,calc(100cqw_-_var(--sel-bar-x)_-_100%_-_10px))] translate-y-[min(0px,calc(100cqh_-_var(--sel-bar-y)_-_100%))] p-[var(--sel-bar-pad)] flex items-center gap-0.5 pointer-events-auto touch-manipulation"
    );
    let link_btn_class = move || {
        let variant = match link_copy.state() {
            LinkCopyState::Idle => LINK_ICON_BUTTON_IDLE,
            LinkCopyState::Loading => LINK_ICON_BUTTON_LOADING,
            LinkCopyState::Copied => LINK_ICON_BUTTON_COPIED,
        };
        format!("{LINK_ICON_BUTTON_BASE} {variant}")
    };
    let link_label = move || {
        selected_link.with(|current| match current {
            Some(LinkTarget::LocalFile { .. }) => "Copy download link",
            Some(LinkTarget::ExternalUrl(_)) | None => "Copy link",
        })
    };

    view! {
        <div
            class=bar_class
            role="toolbar"
            aria-label="Selection actions"
            on:pointerdown=|event: PointerEvent| event.prevent_default()
            on:mousedown=|event: MouseEvent| event.prevent_default()
        >
            <button type="button" class=ACTION_BUTTON on:click=move |_| target.copy(on_toast)>
                <IconCopy />
                <span>"Copy"</span>
            </button>
            <button type="button" class=ACTION_BUTTON on:click=move |_| target.paste(on_toast)>
                <IconClipboardPaste />
                <span>"Paste"</span>
            </button>
            <Show when=move || selected_link.with(Option::is_some)>
                <span class="w-px h-[22px] flex-none bg-divider mx-0.5" aria-hidden="true"></span>
                <button
                    type="button"
                    class=link_btn_class
                    aria-label=link_label
                    title=link_label
                    disabled=move || link_copy.state() == LinkCopyState::Loading
                    on:click=move |_| {
                        if let Some(link) = selected_link.get_untracked() {
                            link_copy.copy_link(
                                link,
                                target.paste_ctx.clipboard,
                                target.tab_id,
                                on_toast,
                                LINK_COPIED_RESET_MS,
                            );
                        }
                    }
                >
                    {move || match link_copy.state() {
                        LinkCopyState::Idle => view! { <IconLink /> }.into_any(),
                        LinkCopyState::Loading => view! { <Spinner class="!w-4 !h-4" /> }.into_any(),
                        LinkCopyState::Copied => view! { <IconCheck /> }.into_any(),
                    }}
                </button>
            </Show>
            <button
                type="button"
                class=CLOSE_BUTTON
                aria-label="Clear selection"
                on:click=move |_| target.clear()
            >
                <IconClose />
            </button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{TermColor, TermHistoryRow, TermRow, TermSpan};

    use super::{
        BufferBoundary, CellBoundary, FixedBoundary, SelectionHandle, drag_scrollback_selection,
        fixed_boundary_for_handle,
    };
    use crate::terminal::selection::{
        BufferPos, ExtractedSelection, HistoryLinesReply, SelectionCache, SelectionCoords,
        SelectionOrigin, SelectionState, apply_history_lines, extract_selection_text,
    };

    fn text_row(row: u16, text: &str) -> TermRow {
        TermRow {
            row,
            wrapped: false,
            spans: vec![TermSpan {
                col: 0,
                text: text.to_owned(),
                fg: TermColor::DefaultFg,
                bg: TermColor::DefaultBg,
                flags: 0,
                link: None,
            }],
        }
    }

    fn history_row(text: &str) -> TermHistoryRow {
        TermHistoryRow {
            wrapped: false,
            spans: vec![TermSpan {
                col: 0,
                text: text.to_owned(),
                fg: TermColor::DefaultFg,
                bg: TermColor::DefaultBg,
                flags: 0,
                link: None,
            }],
        }
    }

    #[test]
    fn touch_end_handle_drag_preserves_offscreen_anchor_and_cached_rows() -> Result<(), &'static str>
    {
        let initial = SelectionState::from_scrollback_range(
            BufferPos { row: 10, col: 2 },
            BufferPos { row: 15, col: 4 },
            SelectionOrigin::Touch,
        );
        let visible = vec![text_row(0, "row-15"), text_row(1, "row-16")];
        let mut cache = SelectionCache::default();
        cache.reset_for_selection(initial, 15, &visible);
        assert!(apply_history_lines(
            Some(initial),
            false,
            0,
            &mut cache,
            HistoryLinesReply {
                start_line: 10,
                lines: vec![
                    history_row("row-10"),
                    history_row("row-11"),
                    history_row("row-12"),
                    history_row("row-13"),
                    history_row("row-14"),
                ],
                has_more: false,
                unavailable: false,
            },
        ));

        let fixed =
            fixed_boundary_for_handle(initial, SelectionHandle::End).ok_or("missing boundary")?;
        assert_eq!(
            fixed,
            FixedBoundary::Scrollback(BufferBoundary { row: 10, col: 2 })
        );
        let FixedBoundary::Scrollback(fixed_buf) = fixed else {
            return Err("expected scrollback boundary");
        };

        let dragged = drag_scrollback_selection(
            fixed_buf,
            CellBoundary { row: 1, col: 6 },
            15,
            2,
            20,
            &visible,
            &mut cache,
        );
        assert_eq!(
            dragged.map(|sel| sel.coords),
            Some(SelectionCoords::Scrollback {
                anchor: BufferPos { row: 10, col: 2 },
                active: BufferPos { row: 16, col: 5 },
            })
        );
        assert_eq!(
            extract_selection_text(dragged, &visible, &cache, 15, 2, 20),
            Some(ExtractedSelection {
                text: String::from("w-10\nrow-11\nrow-12\nrow-13\nrow-14\nrow-15\nrow-16"),
                missing_lines: 0,
            })
        );
        Ok(())
    }
}
