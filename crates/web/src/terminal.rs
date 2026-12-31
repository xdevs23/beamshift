// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use beamshift_contracts::{
    CursorShapeWire, SPAN_BOLD, SPAN_DIM, SPAN_INVERSE, SPAN_ITALIC, SPAN_STRIKE, SPAN_UNDERLINE,
    SPAN_WIDE, TermClientMessage, TermColor, TermCursor, TermModes, TermRow, TermServerMessage,
    TermSpan,
};
use js_sys::Reflect;
use leptos::attr::custom::custom_attribute;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    CanvasRenderingContext2d, ClipboardEvent, CloseEvent, Event, EventTarget, FontFace,
    FontFaceSetLoadEvent, HtmlCanvasElement, HtmlElement, KeyboardEvent, MessageEvent, MouseEvent,
    PointerEvent, ResizeObserver, WebSocket, WheelEvent, Window,
};

use crate::attachment_drop::{FileDropOverlay, FileDropZone};
use crate::attachments::AttachmentController;
use crate::clipboard::{self, BrowserClipboard, PasteMode, StageOutcome};
use crate::dom_events::AttachedEventListener;
use crate::float_convert::{float_to_u16, float_to_u32};
use crate::links::{self, LinkHit, LinkStyle, LinkTarget};
use crate::mobile_keys::{
    MobileExtraKey, MobileKeyAction, MobileKeysBar, MobileModifiers, ModifierFlags,
};
use crate::shell::TerminalBarCtx;
use crate::theme::ThemeMode;
use crate::timer::BrowserTimer;
use crate::voice::{VoiceController, VoicePhase};
use crate::worktree_launcher::WorktreeLauncherCtx;

mod canvas_cursor;
mod input_sink;
mod link_context_menu;
mod link_copy;
mod osc52_copy;
mod path_cache;
mod pending_pastes;
mod selection;
mod touch_gesture;
mod touch_selection;
mod window_clipboard_events;

use canvas_cursor::CanvasCursorState;
use input_sink::{CompositionMode, InputSinkState, SinkAction};
use link_context_menu::{LinkContextMenuOverlay, LinkContextMenuState};
use link_copy::show_terminal_toast;
use osc52_copy::Osc52ClipboardWriter;
use path_cache::{PathCheckState, PathScanScheduler, probe_candidates, probe_tap_at_cell};
use pending_pastes::{PendingPastes, flush_pending_pastes, queue_or_send_pasted_text};
use selection::{
    ExtractedSelection, FrameSelectionTransition, HistoryLinesReply, SelectionAutoScroller,
    SelectionCache, SelectionOrigin, SelectionState, apply_history_lines, edge_autoscroll_delta,
    extract_selection_text as extract_grid_selection_text, missing_lines_toast, paint_selection,
    reconcile_selection_after_frame, request_missing_history_lines, viewport_top_row,
    widen_viewport_to_whole_glyphs, word_cells_at as selection_word_cells_at,
};
use touch_gesture::TouchGestureState;
use touch_selection::{TouchSelectionLayout, TouchSelectionOverlay};
use window_clipboard_events::attach_window_clipboard_listeners;

// Matches Alacritty IosevkaTerm Nerd Font Mono 10.5pt (14px at 96 CSS dpi) with 1.25 natural cell height.
const FONT_SIZE_PT: &str = "10.5pt";
const TERMINAL_FONT_FAMILY_NAME: &str = "IosevkaTerm Nerd Font Mono";
const FONT_FAMILY: &str = "\"IosevkaTerm Nerd Font Mono\", ui-monospace, monospace";
const CELL_HEIGHT_PX: f64 = 18.0;
const BASELINE_OFFSET_PX: f64 = 14.0;
const FALLBACK_CELL_WIDTH_PX: f64 = 7.0;
const WHEEL_PIXELS_PER_STEP: f64 = 36.0;
const TERM_INITIAL_RETRY_MS: u32 = 300;
const TERM_MAX_RETRY_MS: u32 = 5_000;
const TERM_CONNECT_DEADLINE_MS: i32 = 8_000;

struct FontSet {
    regular: String,
    bold: String,
    italic: String,
    bold_italic: String,
}

impl FontSet {
    fn new() -> Self {
        Self {
            regular: format!("400 {FONT_SIZE_PT} {FONT_FAMILY}"),
            bold: format!("700 {FONT_SIZE_PT} {FONT_FAMILY}"),
            italic: format!("italic 400 {FONT_SIZE_PT} {FONT_FAMILY}"),
            bold_italic: format!("italic 700 {FONT_SIZE_PT} {FONT_FAMILY}"),
        }
    }
}

struct Palette {
    bg: &'static str,
    fg: &'static str,
    cursor: &'static str,
    ansi: [&'static str; 16],
}

// Exact foundrix Alacritty dark palette.
const DARK_PALETTE: Palette = Palette {
    bg: "#000000",
    fg: "#fafafa",
    cursor: "#9ca1aa",
    ansi: [
        "#121212", "#ff4053", "#00E676", "#FDD835", "#448AFF", "#9854ff", "#00a5ab", "#ffffff",
        "#212121", "#ff4053", "#11ab00", "#bf8c00", "#0099ff", "#9854ff", "#00a5ab", "#ffffff",
    ],
};

const LIGHT_PALETTE: Palette = Palette {
    bg: "#f4f4f4",
    fg: "#1a1a1a",
    cursor: "#585858",
    ansi: [
        "#1a1a1a", "#c62828", "#1b7a3d", "#9a6700", "#1565c0", "#6a1b9a", "#006978", "#d8d8d8",
        "#585858", "#d32f2f", "#2e7d32", "#b26a00", "#1976d2", "#7b1fa2", "#00838f", "#ffffff",
    ],
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CellPos {
    row: u16,
    col: u16,
}

#[derive(Debug, Clone, Default)]
struct LinkInteractionState {
    hovered: Option<LinkHit>,
    pointer_cell: Option<CellPos>,
    last_hover_cell: Option<CellPos>,
    last_hover_shift: bool,
    pending_click: Option<(CellPos, LinkTarget)>,
    suppress_click: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingLinkMousePress {
    btn: u8,
    pos: CellPos,
    mod_bits: u8,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TerminalLifecycleState {
    exited: Option<i32>,
    closed: bool,
}

impl TerminalLifecycleState {
    const fn reset_for_new_tab(&mut self) {
        self.exited = None;
        self.closed = false;
    }

    const fn mark_exited(&mut self, code: i32) {
        self.exited = Some(code);
    }

    const fn mark_closed(&mut self) {
        self.closed = true;
    }

    const fn should_reconnect(self) -> bool {
        self.exited.is_none() && !self.closed
    }
}

struct TermGridState {
    cols: u16,
    rows: u16,
    display_offset: u64,
    history_size: u64,
    history_base: u64,
    cursor: TermCursor,
    modes: TermModes,
    lines: Vec<TermRow>,
    lifecycle: TerminalLifecycleState,
    focused: bool,
    cell_width: f64,
    dark: bool,
    wheel_accum_y: f64,
    touch: TouchGestureState,
    mouse_button_down: Option<u8>,
    pending_link_mouse_press: Option<PendingLinkMousePress>,
    last_mouse_cell: Option<CellPos>,
    selection: Option<SelectionState>,
    selection_cache: SelectionCache,
    touch_selected_link: Option<LinkTarget>,
    links: LinkInteractionState,
    path_checks: PathCheckState,
    touch_selection_layout: RwSignal<Option<TouchSelectionLayout>>,
    canvas_cursor: CanvasCursorState,
}

impl TermGridState {
    fn new_shared(
        touch_selection_layout: RwSignal<Option<TouchSelectionLayout>>,
    ) -> StoredValue<Rc<RefCell<Self>>, LocalStorage> {
        let canvas_cursor = CanvasCursorState::new();
        canvas_cursor.track_shift_key();
        StoredValue::new_local(Rc::new(RefCell::new(Self::new(
            touch_selection_layout,
            canvas_cursor,
        ))))
    }

    fn new(
        touch_selection_layout: RwSignal<Option<TouchSelectionLayout>>,
        canvas_cursor: CanvasCursorState,
    ) -> Self {
        Self {
            cols: 80,
            rows: 24,
            display_offset: 0,
            history_size: 0,
            history_base: 0,
            cursor: TermCursor {
                col: 0,
                row: 0,
                shape: CursorShapeWire::Block,
                visible: true,
            },
            modes: TermModes::default(),
            lines: Vec::new(),
            lifecycle: TerminalLifecycleState::default(),
            focused: true,
            cell_width: FALLBACK_CELL_WIDTH_PX,
            dark: true,
            wheel_accum_y: 0.0,
            touch: TouchGestureState::default(),
            mouse_button_down: None,
            pending_link_mouse_press: None,
            last_mouse_cell: None,
            selection: None,
            selection_cache: SelectionCache::default(),
            touch_selected_link: None,
            links: LinkInteractionState::default(),
            path_checks: PathCheckState::default(),
            touch_selection_layout,
            canvas_cursor,
        }
    }

    fn viewport_top(&self) -> u64 {
        viewport_top_row(self.history_base, self.history_size, self.display_offset)
    }

    fn set_modes(&mut self, modes: TermModes) {
        self.modes = modes;
        self.canvas_cursor.publish_modes(modes);
    }

    fn begin_selection(&mut self, next: SelectionState) {
        if next.coords.is_scrollback() {
            self.selection_cache
                .reset_for_selection(next, self.viewport_top(), &self.lines);
        } else {
            self.selection_cache.clear();
        }
        self.set_selection(Some(next));
    }

    fn sync_selection_cache(&mut self) {
        if let Some(sel) = self.selection
            && sel.coords.is_scrollback()
        {
            self.selection_cache
                .sync_with_selection(sel, self.viewport_top(), &self.lines);
        }
    }

    fn set_selection(&mut self, next: Option<SelectionState>) {
        if next.is_some() {
            self.path_checks.clear_pending_tap_open();
        }
        if !next.is_some_and(|sel| sel.coords.is_scrollback()) {
            self.selection_cache.clear();
        }
        self.selection = next;
        self.touch_selected_link = None;
        self.canvas_cursor
            .publish_selection_dragging(next.is_some_and(|sel| sel.dragging));
    }

    fn take_selection(&mut self) -> Option<SelectionState> {
        let previous = self.selection;
        self.set_selection(None);
        previous
    }

    fn take_missing_history_request(&mut self) -> Option<(u64, u64)> {
        self.selection_cache.take_next_request(
            self.selection,
            self.viewport_top(),
            self.rows,
            self.lines.len(),
        )
    }

    const fn clear_history_request_in_flight(&mut self) {
        self.selection_cache.clear_in_flight();
    }

    fn clear_pointer_press_state(&mut self) {
        self.mouse_button_down = None;
        self.pending_link_mouse_press = None;
        self.last_mouse_cell = None;
    }
}

struct LiveTermConn {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

impl LiveTermConn {
    fn is_open(&self) -> bool {
        self.socket.ready_state() == WebSocket::OPEN
    }

    fn send(&self, msg: &TermClientMessage) -> bool {
        send_on_socket(&self.socket, msg)
    }

    fn close(self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        let _closed = self.socket.close();
    }
}

fn send_on_socket(socket: &WebSocket, msg: &TermClientMessage) -> bool {
    socket.ready_state() == WebSocket::OPEN
        && serde_json::to_string(msg).is_ok_and(|encoded| socket.send_with_str(&encoded).is_ok())
}

#[derive(Clone, Copy)]
struct PasteCtx {
    canvas_ref: NodeRef<html::Canvas>,
    paste_ref: NodeRef<html::Div>,
    armed_paste: StoredValue<Rc<Cell<Option<PasteMode>>>, LocalStorage>,
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    clipboard: StoredValue<Rc<BrowserClipboard>, LocalStorage>,
}

impl PasteCtx {
    fn new() -> Self {
        Self {
            canvas_ref: NodeRef::<html::Canvas>::new(),
            paste_ref: NodeRef::<html::Div>::new(),
            armed_paste: StoredValue::new_local(Rc::new(Cell::new(None))),
            input_sink: StoredValue::new_local(Rc::new(RefCell::new(InputSinkState::default()))),
            clipboard: StoredValue::new_local(Rc::new(BrowserClipboard::default())),
        }
    }

    fn arm_paste(self, mode: PasteMode) {
        self.armed_paste
            .try_with_value(|slot| slot.set(Some(mode)))
            .unwrap_or_default();
    }

    fn take_armed_paste(self) -> Option<PasteMode> {
        self.armed_paste
            .try_with_value(|slot| slot.take())
            .flatten()
    }

    fn disarm_paste(self) {
        self.armed_paste
            .try_with_value(|slot| slot.set(None))
            .unwrap_or_default();
    }

    fn clear_captured_clipboard(self) {
        self.clipboard
            .try_with_value(|cb| cb.clear_capture())
            .unwrap_or_default();
    }

    fn begin_composition(self) {
        input_sink::begin_composition(self.input_sink);
    }

    fn reset_input_sink(self) {
        input_sink::reset_sink(self.input_sink, self.paste_ref);
    }

    fn reset_input_sink_if_dirty(self) {
        input_sink::reset_sink_if_dirty(self.input_sink, self.paste_ref);
    }

    fn focus_preserving_active(self) {
        input_sink::focus_preserving_active(self.input_sink, self.paste_ref);
    }

    fn reset_and_focus(self) {
        input_sink::reset_and_focus(self.input_sink, self.paste_ref);
    }
}

fn warn_terminal_failure(step: &str, cause: &JsValue) {
    web_sys::console::warn_2(
        &JsValue::from_str(&format!("terminal: {step} failed")),
        cause,
    );
}

struct TermReconnectState {
    alive: bool,
    was_hidden: bool,
    attempts: u32,
    retry_timer: Option<BrowserTimer>,
    connect_timer: Option<BrowserTimer>,
    listeners: Vec<AttachedEventListener>,
    pending_pastes: PendingPastes,
}

impl TermReconnectState {
    fn new_shared(
        window: Option<&Window>,
        grid: Rc<RefCell<TermGridState>>,
        set_retry_rev: WriteSignal<u64>,
    ) -> Rc<RefCell<Self>> {
        Rc::new_cyclic(|reconnect| {
            RefCell::new(Self {
                alive: true,
                was_hidden: false,
                attempts: 0,
                retry_timer: window.map(|window| {
                    BrowserTimer::new(
                        window,
                        reconnect,
                        |state: &mut Self| state.retry_timer.as_mut(),
                        move |reconnect| {
                            if reconnect.borrow().alive {
                                set_retry_rev.update(|rev| *rev = rev.wrapping_add(1));
                            }
                        },
                    )
                }),
                connect_timer: window.map(|window| {
                    BrowserTimer::new(
                        window,
                        reconnect,
                        |state: &mut Self| state.connect_timer.as_mut(),
                        move |reconnect| {
                            if grid.borrow().lifecycle.should_reconnect() {
                                schedule_term_retry(reconnect);
                            }
                        },
                    )
                }),
                listeners: Vec::new(),
                pending_pastes: PendingPastes::new(),
            })
        })
    }

    fn retry_timer_pending(&self) -> bool {
        self.retry_timer
            .as_ref()
            .is_some_and(BrowserTimer::is_pending)
    }

    fn clear_retry_timer(&mut self) {
        if let Some(timer) = self.retry_timer.as_mut() {
            timer.cancel();
        }
    }

    fn clear_connect_timer(&mut self) {
        if let Some(timer) = self.connect_timer.as_mut() {
            timer.cancel();
        }
    }

    fn clear_timers(&mut self) {
        self.clear_retry_timer();
        self.clear_connect_timer();
    }

    fn reset_for_tab(&mut self) {
        self.clear_timers();
        self.attempts = 0;
        self.pending_pastes.clear();
    }

    fn teardown(&mut self) {
        self.alive = false;
        self.clear_timers();
        self.listeners.clear();
        self.pending_pastes.clear();
    }
}

#[derive(Clone, Copy)]
struct TermUiSignals {
    exited_code: WriteSignal<Option<i32>>,
    hovered_url: WriteSignal<Option<String>>,
    retry_rev: WriteSignal<u64>,
    link_context_menu: RwSignal<Option<LinkContextMenuState>>,
    on_toast: Callback<(String, bool)>,
    on_tab_closed: Callback<String>,
    on_tab_handshake_failed: Callback<()>,
}

#[component]
pub fn TerminalStage(
    tab_id: Memo<Option<String>>,
    theme: ReadSignal<ThemeMode>,
    reconnect_rev: ReadSignal<u64>,
    on_backdrop_click: Callback<()>,
    on_tab_closed: Callback<String>,
    on_tab_handshake_failed: Callback<()>,
    on_toast: Callback<(String, bool)>,
    voice: VoiceController,
    attachments: AttachmentController,
    term_bar: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
) -> impl IntoView {
    let paste_ctx = PasteCtx::new();
    let modifiers = MobileModifiers::new();
    let (keys_collapsed, set_keys_collapsed) = signal(false);
    let touch_selection_layout = RwSignal::new(Option::<TouchSelectionLayout>::None);
    let link_context_menu = RwSignal::new(Option::<LinkContextMenuState>::None);
    let grid = TermGridState::new_shared(touch_selection_layout);
    let conn = StoredValue::new_local(Rc::new(RefCell::new(Option::<LiveTermConn>::None)));
    let ui = TermStageUi::new(
        link_context_menu,
        on_toast,
        on_tab_closed,
        on_tab_handshake_failed,
    );
    let (reconnect, path_scanner) = setup_terminal_effects(
        tab_id,
        theme,
        (reconnect_rev, ui.retry_rev),
        paste_ctx,
        grid,
        conn,
        ui.signals,
    );

    resync_canvas_when_keys_toggle(keys_collapsed, paste_ctx.canvas_ref, grid, conn);
    reset_sink_on_voice_activity(voice, paste_ctx);

    let on_focus_change = Callback::new(build_focus_handler(paste_ctx.canvas_ref, grid));

    let on_mobile_key = Callback::new(move |action: MobileKeyAction| {
        handle_mobile_extra_key(action, paste_ctx, modifiers, grid, conn);
    });

    let file_drop = connect_attachment_input(
        attachments,
        tab_id,
        paste_ctx,
        grid,
        conn,
        reconnect,
        ui.signals.retry_rev,
    );

    view! {
        <main
            class="fixed top-0 left-0 right-0 bottom-[var(--kb-inset,0px)] z-[1] flex flex-col bg-term-bg overscroll-contain"
            on:pointerdown:capture=move |_| clear_compat_suppression(grid)
            on:pointermove:capture=move |event| clear_compat_suppression_for_non_touch(&event, grid)
            on:pointerup:capture=move |event| clear_compat_suppression_for_non_touch(&event, grid)
            on:keydown:capture=move |_| clear_compat_suppression(grid)
            on:click=move |_| handle_stage_click(paste_ctx, grid, on_backdrop_click)
            on:dragenter=move |event| file_drop.handle_drag_enter(&event)
            on:dragover=move |event| FileDropZone::handle_drag_over(&event)
            on:dragleave=move |event| file_drop.handle_drag_leave(&event)
            on:drop=move |event| file_drop.handle_drop(&event)
        >
            <TerminalInputSink
                paste_ctx=paste_ctx
                modifiers=modifiers
                grid=grid
                conn=conn
                tab_id=tab_id
                on_focus_change=on_focus_change
                on_toast=on_toast
            />
            <div class="flex-1 min-h-0 min-w-0 pt-[72px] @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+4px)] px-6 pb-[86px] max-md:px-2.5 max-md:pb-1 [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:pb-1">
                <div class="relative w-full h-full">
                    <TerminalCanvas
                        paste_ctx=paste_ctx
                        modifiers=modifiers
                        grid=grid
                        conn=conn
                        path_scanner=path_scanner
                        tab_id=tab_id
                        on_backdrop_click=on_backdrop_click
                        hovered_url=ui.hovered_url
                        set_hovered_url=ui.signals.hovered_url
                        link_context_menu=link_context_menu
                        on_focus_change=on_focus_change
                        on_toast=on_toast
                    />
                    <TerminalSelectionOverlays
                        touch_layout=touch_selection_layout
                        link_menu=link_context_menu
                        paste_ctx=paste_ctx
                        grid=grid
                        conn=conn
                        tab_id=tab_id
                        on_toast=on_toast
                    />
                </div>
            </div>
            <MobileKeysBar
                modifiers=modifiers
                collapsed=keys_collapsed
                set_collapsed=set_keys_collapsed
                on_key=on_mobile_key
                voice=voice
                attachments=attachments
                term_bar=term_bar
                worktree_launcher=worktree_launcher
            />
            <TerminalOverlays hovered_url=ui.hovered_url exited_code=ui.exited_code />
            <FileDropOverlay active=file_drop.active />
        </main>
    }
}

struct TermStageUi {
    exited_code: ReadSignal<Option<i32>>,
    hovered_url: ReadSignal<Option<String>>,
    retry_rev: ReadSignal<u64>,
    signals: TermUiSignals,
}

impl TermStageUi {
    fn new(
        link_context_menu: RwSignal<Option<LinkContextMenuState>>,
        on_toast: Callback<(String, bool)>,
        on_tab_closed: Callback<String>,
        on_tab_handshake_failed: Callback<()>,
    ) -> Self {
        let (exited_code, set_exited_code) = signal(Option::<i32>::None);
        let (hovered_url, set_hovered_url) = signal(Option::<String>::None);
        let (retry_rev, set_retry_rev) = signal(0_u64);
        Self {
            exited_code,
            hovered_url,
            retry_rev,
            signals: TermUiSignals {
                exited_code: set_exited_code,
                hovered_url: set_hovered_url,
                retry_rev: set_retry_rev,
                link_context_menu,
                on_toast,
                on_tab_closed,
                on_tab_handshake_failed,
            },
        }
    }
}

#[component]
fn TerminalSelectionOverlays(
    touch_layout: RwSignal<Option<TouchSelectionLayout>>,
    link_menu: RwSignal<Option<LinkContextMenuState>>,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    view! {
        <TouchSelectionOverlay
            layout=touch_layout
            paste_ctx=paste_ctx
            grid=grid
            conn=conn
            tab_id=tab_id
            on_toast=on_toast
        />
        <LinkContextMenuOverlay
            menu=link_menu
            paste_ctx=paste_ctx
            grid=grid
            conn=conn
            tab_id=tab_id
            on_toast=on_toast
        />
    }
}

fn build_focus_handler(
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
) -> impl Fn(bool) + Copy + 'static {
    move |focused: bool| {
        let Some(state) = grid.try_get_value() else {
            return;
        };
        state.borrow_mut().focused = focused;
        if let Some(canvas) = canvas_ref.try_get_untracked().flatten() {
            paint_canvas(&canvas, &state.borrow());
        }
    }
}

fn resync_canvas_when_keys_toggle(
    keys_collapsed: ReadSignal<bool>,
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let _rail_resize = Effect::new(move |prev: Option<bool>| {
        let now = keys_collapsed.get();
        if prev.is_some() {
            schedule_canvas_resync(canvas_ref, grid, conn);
        }
        now
    });
}

fn reset_sink_on_voice_activity(voice: VoiceController, paste_ctx: PasteCtx) {
    let voice_reset = Effect::new(move |was_dictating: Option<bool>| {
        let dictating = voice
            .phase
            .with(|phase| matches!(phase, VoicePhase::Listening | VoicePhase::Finishing));
        if dictating || was_dictating == Some(true) {
            paste_ctx.reset_input_sink_if_dirty();
        }
        dictating
    });
    on_cleanup(move || voice_reset.stop());
}

fn connect_attachment_input(
    attachments: AttachmentController,
    tab_id: Memo<Option<String>>,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    reconnect: StoredValue<Rc<RefCell<TermReconnectState>>, LocalStorage>,
    retry_rev: WriteSignal<u64>,
) -> FileDropZone {
    attachments.connect_terminal(Callback::new(move |paths: String| {
        tab_id.with_untracked(Option::is_some)
            && grid
                .try_get_value()
                .zip(conn.try_get_value())
                .zip(reconnect.try_get_value())
                .is_some_and(|((grid, conn), reconnect)| {
                    queue_or_send_pasted_text(paste_ctx, &reconnect, &grid, &conn, retry_rev, paths)
                })
    }));
    FileDropZone::new(attachments, tab_id)
}

#[component]
fn TerminalCanvas(
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    path_scanner: StoredValue<Rc<RefCell<PathScanScheduler>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_backdrop_click: Callback<()>,
    hovered_url: ReadSignal<Option<String>>,
    set_hovered_url: WriteSignal<Option<String>>,
    link_context_menu: RwSignal<Option<LinkContextMenuState>>,
    on_focus_change: Callback<bool>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let canvas_ref = paste_ctx.canvas_ref;
    let canvas_cursor = grid.with_value(|state| state.borrow().canvas_cursor);
    view! {
        <canvas
            node_ref=canvas_ref
            class=move || {
                format!(
                    "w-full h-full block outline-none {} touch-none select-none [-webkit-touch-callout:none]",
                    canvas_cursor.cursor(hovered_url.get().is_some()).class(),
                )
            }
            tabindex="-1"
            aria-label="Live VM terminal"
            on:keydown=move |event| handle_keydown_event(&event, paste_ctx, modifiers, grid, conn, on_toast)
            on:keyup=move |_| handle_keyup_event(paste_ctx, grid, conn, tab_id)
            on:copy=move |event| handle_copy_event(&event, grid, on_toast)
            on:paste=move |event| handle_paste_event(&event, paste_ctx, grid, conn, tab_id)
            on:wheel=move |event| handle_wheel_event(&event, paste_ctx, grid, conn)
            on:mousedown=move |event| handle_mouse_down(&event, paste_ctx, grid, conn)
            on:mousemove=move |event| {
                handle_mouse_move(&event, paste_ctx, grid, conn, path_scanner, set_hovered_url);
            }
            on:mouseleave=move |_| handle_mouse_leave(canvas_ref, grid, set_hovered_url)
            on:click=move |event| {
                handle_canvas_click(&event, canvas_ref, grid, path_scanner, tab_id, on_backdrop_click);
            }
            on:dblclick=move |event| handle_dblclick(&event, canvas_ref, grid)
            on:contextmenu=move |event| {
                handle_context_menu(&event, canvas_ref, grid, link_context_menu);
            }
            on:focus=move |_| notify_focus_change(on_focus_change, true)
            on:blur=move |_| notify_focus_change(on_focus_change, false)
        />
    }
}

enum ContextMenuOutcome {
    TerminalOwned,
    Link(LinkContextMenuState),
    BrowserDefault,
}

fn handle_context_menu(
    event: &MouseEvent,
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    link_context_menu: RwSignal<Option<LinkContextMenuState>>,
) {
    let outcome = grid.with_value(|state| {
        let guard = state.borrow();
        if guard.modes.mouse_reporting() || guard.touch.is_tracking() {
            return ContextMenuOutcome::TerminalOwned;
        }
        let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
            return ContextMenuOutcome::BrowserDefault;
        };
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        match find_interactive_link_at(&guard, pos) {
            Some(hit) => ContextMenuOutcome::Link(LinkContextMenuState::from_context_event(
                &canvas,
                event.client_x(),
                &hit,
                pos.row,
            )),
            None => ContextMenuOutcome::BrowserDefault,
        }
    });
    match outcome {
        ContextMenuOutcome::TerminalOwned => {
            event.prevent_default();
            link_context_menu.set(None);
        }
        ContextMenuOutcome::Link(menu) => {
            event.prevent_default();
            link_context_menu.set(Some(menu));
        }
        ContextMenuOutcome::BrowserDefault => {
            link_context_menu.set(None);
        }
    }
}

#[component]
fn TerminalInputSink(
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_focus_change: Callback<bool>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    view! {
        <div
            node_ref=paste_ctx.paste_ref
            class="fixed top-1/2 left-0 w-px h-px text-[16px] leading-none opacity-0 overflow-hidden pointer-events-none whitespace-pre caret-transparent select-text"
            contenteditable="true"
            data-terminal-input="true"
            inputmode="text"
            enterkeyhint="send"
            autocapitalize="off"
            {..custom_attribute("autocorrect", "off")}
            {..custom_attribute("autocomplete", "off")}
            spellcheck="false"
            aria-label="Live VM terminal input"
            tabindex="0"
            on:keydown=move |event| handle_keydown_event(&event, paste_ctx, modifiers, grid, conn, on_toast)
            on:keyup=move |_| handle_keyup_event(paste_ctx, grid, conn, tab_id)
            on:input=move |event| handle_input_event(&event, paste_ctx, modifiers, grid, conn)
            on:compositionstart=move |_| paste_ctx.begin_composition()
            on:compositionend=move |_| handle_composition_end(paste_ctx, modifiers, grid, conn)
            on:copy=move |event| handle_copy_event(&event, grid, on_toast)
            on:paste=move |event| handle_paste_event(&event, paste_ctx, grid, conn, tab_id)
            on:focus=move |_| notify_focus_change(on_focus_change, true)
            on:blur=move |_| {
                paste_ctx.disarm_paste();
                paste_ctx.reset_input_sink();
                notify_focus_change(on_focus_change, false);
            }
        />
    }
}

fn notify_focus_change(on_focus_change: Callback<bool>, focused: bool) {
    on_focus_change.try_run(focused).unwrap_or_default();
}

#[component]
fn TerminalOverlays(
    hovered_url: ReadSignal<Option<String>>,
    exited_code: ReadSignal<Option<i32>>,
) -> impl IntoView {
    let link_cls = format!(
        "{} fixed z-20 left-[18px] bottom-[18px] md:bottom-[68px] max-w-[min(460px,calc(50vw-40px))] px-2.5 py-[5px] text-xs font-mono [font-variant-ligatures:none] text-text-muted whitespace-nowrap overflow-hidden text-ellipsis pointer-events-none max-[900px]:hidden [@media(hover:none)]:hidden",
        crate::styles::GLASS_SHEET,
    );
    let exit_cls = format!(
        "{} fixed z-[15] top-5 left-1/2 -translate-x-1/2 px-3 py-1.5 text-[12.5px] font-mono [font-variant-ligatures:none] text-text-muted",
        crate::styles::GLASS_SHEET,
    );
    view! {
        <Show when=move || hovered_url.get().is_some()>
            <div class=link_cls.clone()>
                {move || hovered_url.get().unwrap_or_default()}
            </div>
        </Show>
        <Show when=move || exited_code.get().is_some()>
            <div class=exit_cls.clone()>
                {move || format!("Session exited ({})", exited_code.get().unwrap_or(0))}
            </div>
        </Show>
    }
}

type TerminalControllers = (
    StoredValue<Rc<RefCell<TermReconnectState>>, LocalStorage>,
    StoredValue<Rc<RefCell<PathScanScheduler>>, LocalStorage>,
);

fn setup_terminal_effects(
    tab_id: Memo<Option<String>>,
    theme: ReadSignal<ThemeMode>,
    sync_revs: (ReadSignal<u64>, ReadSignal<u64>),
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    ui: TermUiSignals,
) -> TerminalControllers {
    let (reconnect_rev, term_retry_rev) = sync_revs;
    let canvas_ref = paste_ctx.canvas_ref;
    let browser_clipboard = paste_ctx.clipboard;
    let window = web_sys::window();
    let reconnect = StoredValue::new_local(TermReconnectState::new_shared(
        window.as_ref(),
        grid.get_value(),
        ui.retry_rev,
    ));
    let path_scanner = StoredValue::new_local(PathScanScheduler::new_shared(
        canvas_ref,
        grid.get_value(),
        ui.hovered_url,
    ));
    let auto_scroller = StoredValue::new_local(SelectionAutoScroller::new_shared(
        grid.get_value(),
        conn.get_value(),
    ));
    let osc52_copies = StoredValue::new_local(Osc52ClipboardWriter::new(ui.on_toast));

    let _theme_paint = Effect::new(move |_| {
        let mode = theme.get();
        let dark = is_dark_theme(mode);
        grid.with_value(|state| {
            state.borrow_mut().dark = dark;
            if let Some(canvas) = canvas_ref.get() {
                paint_canvas(&canvas, &state.borrow());
            }
        });
    });

    let _tab_connect = Effect::new(move |prev_tab: Option<Option<String>>| {
        let current_tab = tab_id.get();
        let _retry = term_retry_rev.get();
        let _sync = reconnect_rev.get();
        let same_tab = prev_tab.as_ref().is_some_and(|prev| *prev == current_tab);

        if same_tab && grid.with_value(|state| !state.borrow().lifecycle.should_reconnect()) {
            return current_tab;
        }

        if same_tab {
            reconnect.with_value(|state| state.borrow_mut().clear_timers());
        } else {
            reset_terminal_for_tab_switch(
                ui,
                paste_ctx,
                reconnect,
                path_scanner,
                auto_scroller,
                grid,
                current_tab.clone(),
            );
        }

        conn.with_value(|slot| {
            if let Some(old) = slot.borrow_mut().take() {
                old.close();
            }
        });

        if let Some(id) = current_tab.as_deref() {
            let reconnect_rc = reconnect.get_value();
            let live = connect_terminal_socket(
                id,
                paste_ctx,
                &grid.get_value(),
                &browser_clipboard.get_value(),
                &reconnect_rc,
                TermConnectOptions {
                    theme_mode: theme.get_untracked(),
                    is_reconnect: same_tab,
                    ui,
                    osc52_copies: osc52_copies.get_value(),
                    path_scanner: path_scanner.get_value(),
                    auto_scroller: auto_scroller.get_value(),
                },
            );
            if live.is_none() {
                schedule_term_retry(&reconnect_rc);
            }
            conn.with_value(|slot| *slot.borrow_mut() = live);
        }

        current_tab
    });

    install_terminal_listeners(
        paste_ctx,
        &grid.get_value(),
        &conn.get_value(),
        &reconnect.get_value(),
        &auto_scroller.get_value(),
        path_scanner.get_value(),
        ui.retry_rev,
    );

    on_cleanup(move || {
        paste_ctx.clear_captured_clipboard();
        auto_scroller.with_value(|state| state.borrow_mut().teardown());
        reconnect.with_value(|state| state.borrow_mut().teardown());
        path_scanner.with_value(|state| state.borrow_mut().teardown());
        conn.with_value(|slot| {
            if let Some(old) = slot.borrow_mut().take() {
                old.close();
            }
        });
    });

    (reconnect, path_scanner)
}

fn install_terminal_listeners(
    paste_ctx: PasteCtx,
    grid_rc: &Rc<RefCell<TermGridState>>,
    conn_rc: &Rc<RefCell<Option<LiveTermConn>>>,
    reconnect_rc: &Rc<RefCell<TermReconnectState>>,
    auto_scroller_rc: &Rc<RefCell<SelectionAutoScroller>>,
    path_scanner_rc: Rc<RefCell<PathScanScheduler>>,
    retry_rev: WriteSignal<u64>,
) {
    install_resize_listener(paste_ctx.canvas_ref, Rc::clone(grid_rc), Rc::clone(conn_rc));
    observe_canvas_size(paste_ctx.canvas_ref, Rc::clone(grid_rc), Rc::clone(conn_rc));
    touch_gesture::install_touch_gesture_listeners(
        paste_ctx,
        Rc::clone(grid_rc),
        Rc::clone(conn_rc),
        path_scanner_rc,
    );
    install_term_lifecycle_listeners(
        paste_ctx,
        reconnect_rc,
        auto_scroller_rc,
        grid_rc,
        conn_rc,
        retry_rev,
    );
    reconnect_rc
        .borrow_mut()
        .listeners
        .extend(attach_window_clipboard_listeners(paste_ctx));
}

fn reset_terminal_for_tab_switch(
    ui: TermUiSignals,
    paste_ctx: PasteCtx,
    reconnect: StoredValue<Rc<RefCell<TermReconnectState>>, LocalStorage>,
    path_scanner: StoredValue<Rc<RefCell<PathScanScheduler>>, LocalStorage>,
    auto_scroller: StoredValue<Rc<RefCell<SelectionAutoScroller>>, LocalStorage>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    next_tab: Option<String>,
) {
    ui.exited_code.set(None);
    ui.hovered_url.set(None);
    ui.link_context_menu.set(None);
    auto_scroller.with_value(|state| state.borrow_mut().stop());
    reconnect.with_value(|state| state.borrow_mut().reset_for_tab());
    path_scanner.with_value(|state| state.borrow_mut().cancel());
    grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        guard.lifecycle.reset_for_new_tab();
        guard.path_checks.reset_for_tab(next_tab);
        guard.clear_pointer_press_state();
    });
    paste_ctx.clear_captured_clipboard();
    paste_ctx.reset_input_sink();
    if is_touch_primary() {
        blur_terminal_input(paste_ctx.paste_ref);
    }
}

fn blur_terminal_input(paste_ref: NodeRef<html::Div>) {
    if let Some(sink) = paste_ref.try_get_untracked().flatten()
        && let Err(cause) = sink.blur()
    {
        warn_terminal_failure("blurring terminal input", &cause);
    }
}

fn is_touch_primary() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches())
}

fn handle_mobile_extra_key(
    action: MobileKeyAction,
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let (key, mods) = match action {
        MobileKeyAction::Tap(MobileExtraKey::Ctrl) => {
            paste_ctx.reset_input_sink_if_dirty();
            modifiers.toggle_ctrl();
            return;
        }
        MobileKeyAction::Tap(MobileExtraKey::Alt) => {
            paste_ctx.reset_input_sink_if_dirty();
            modifiers.toggle_alt();
            return;
        }
        MobileKeyAction::Tap(key) => (key, modifiers.take()),
        MobileKeyAction::Repeat { key, modifiers } => (key, modifiers),
    };
    let encoded = if key == MobileExtraKey::Escape {
        Some(String::from("\x1b"))
    } else {
        key.dom_key().and_then(|dom_key| {
            let xterm_mod = 1_u8 + (u8::from(mods.alt) << 1) + (u8::from(mods.ctrl) << 2);
            let term_modes = grid.with_value(|state| state.borrow().modes);
            encode_special_key(dom_key, xterm_mod, false, mods.ctrl, mods.alt, term_modes)
        })
    };
    if let Some(data) = encoded {
        clear_selection_if_present(paste_ctx.canvas_ref, grid);
        send_terminal_message(paste_ctx, conn, &TermClientMessage::Input { data });
    }
}

fn apply_mobile_modifiers(text: String, mods: ModifierFlags) -> String {
    if !mods.any() {
        return text;
    }
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return text;
    };
    let mut out = String::with_capacity(text.len().saturating_add(1));
    if mods.alt {
        out.push('\x1b');
    }
    if mods.ctrl {
        out.push(ctrl_char_code(first).unwrap_or(first));
    } else {
        out.push(first);
    }
    out.push_str(chars.as_str());
    out
}

fn schedule_canvas_resync(
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let grid_rc = grid.get_value();
    let conn_rc = conn.get_value();
    let immediate = Closure::once_into_js(move || {
        refit_terminal_canvas(canvas_ref, &grid_rc, &conn_rc);
    });
    let _raf = window.request_animation_frame(immediate.unchecked_ref());

    let settled_grid = grid.get_value();
    let settled_conn = conn.get_value();
    let settled = Closure::once_into_js(move || {
        refit_terminal_canvas(canvas_ref, &settled_grid, &settled_conn);
    });
    let _timer =
        window.set_timeout_with_callback_and_timeout_and_arguments_0(settled.unchecked_ref(), 300);
}

fn handle_input_event(
    event: &Event,
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let Some(state) = paste_ctx.input_sink.try_get_value() else {
        return;
    };
    let Some(latched) = modifiers.try_peek() else {
        return;
    };
    let Some(sink) = paste_ctx.paste_ref.try_get_untracked().flatten() else {
        return;
    };
    let raw_dom = sink.text_content().unwrap_or_default();
    let input_event = input_sink::read_input_event(event);
    let composition_mode = if is_touch_primary() {
        CompositionMode::Live
    } else {
        CompositionMode::Deferred
    };
    let Some(action) =
        state
            .borrow_mut()
            .apply_input(&raw_dom, input_event, composition_mode, latched)
    else {
        return;
    };
    execute_sink_action(
        action,
        latched,
        &sink,
        paste_ctx.canvas_ref,
        modifiers,
        grid,
        conn,
    );
}

fn handle_composition_end(
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let Some(state) = paste_ctx.input_sink.try_get_value() else {
        return;
    };
    let Some(latched) = modifiers.try_peek() else {
        return;
    };
    let Some(sink) = paste_ctx.paste_ref.try_get_untracked().flatten() else {
        state.borrow_mut().clear();
        return;
    };
    let raw_dom = sink.text_content().unwrap_or_default();
    let Some(action) = state.borrow_mut().apply_composition_end(&raw_dom, latched) else {
        return;
    };
    execute_sink_action(
        action,
        latched,
        &sink,
        paste_ctx.canvas_ref,
        modifiers,
        grid,
        conn,
    );
}

fn execute_sink_action(
    action: SinkAction,
    latched: ModifierFlags,
    sink: &HtmlElement,
    canvas_ref: NodeRef<html::Canvas>,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let should_reset_dom = action.should_reset_dom();
    if action.has_payload() {
        send_sink_input(action, latched, canvas_ref, modifiers, grid, conn);
    }
    if should_reset_dom {
        input_sink::reset_dom_to_sentinel(sink);
    }
}

fn send_sink_input(
    action: SinkAction,
    latched: ModifierFlags,
    canvas_ref: NodeRef<html::Canvas>,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let (Some(grid), Some(conn)) = (grid.try_get_value(), conn.try_get_value()) else {
        return;
    };
    let mods = if action.consumes_modifiers(latched) {
        let Some(taken) = modifiers.try_take() else {
            return;
        };
        taken
    } else {
        ModifierFlags::default()
    };
    let data = action.encode_pty_input(mods);
    grid.borrow_mut().path_checks.clear_pending_tap_open();
    clear_grid_selection(canvas_ref, &grid);
    send_or_report_dropped(&conn, &TermClientMessage::Input { data });
}

fn handle_keydown_event(
    event: &KeyboardEvent,
    paste_ctx: PasteCtx,
    modifiers: MobileModifiers,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    on_toast: Callback<(String, bool)>,
) {
    let key = event.key();
    if event.is_composing() || matches!(key.as_str(), "Unidentified" | "Process" | "Dead") {
        return;
    }
    let is_copy_shortcut = ((event.ctrl_key() && event.shift_key()) || event.meta_key())
        && matches!(key.as_str(), "C" | "c");
    if is_copy_shortcut {
        let selected = grid.with_value(|state| extract_selection_text(&state.borrow()));
        if let Some(extracted) = selected {
            event.prevent_default();
            event.stop_propagation();
            paste_ctx.clear_captured_clipboard();
            if extracted.text.is_empty() {
                let notice = missing_lines_toast(false, extracted.missing_lines);
                show_terminal_toast(on_toast, &notice, true);
            } else {
                write_clipboard_text(extracted.text, extracted.missing_lines, on_toast);
            }
            return;
        }
    }

    let is_paste_shortcut = ((event.ctrl_key() && event.shift_key())
        || (event.meta_key() && !event.ctrl_key()))
        && matches!(key.as_str(), "V" | "v");
    if is_paste_shortcut {
        await_native_paste(paste_ctx, PasteMode::DirectPtyText);
        return;
    }

    let is_agent_paste = event.ctrl_key()
        && !event.shift_key()
        && !event.alt_key()
        && !event.meta_key()
        && matches!(key.as_str(), "v" | "V");
    if is_agent_paste {
        clear_selection_if_present(paste_ctx.canvas_ref, grid);
        await_native_paste(paste_ctx, PasteMode::CaptureForAgent);
        return;
    }

    let latched = modifiers.peek();
    let modes = grid.with_value(|state| state.borrow().modes);
    if let Some(encoded) = encode_key_event(event, modes, latched) {
        if latched.any() {
            modifiers.clear();
        }
        event.prevent_default();
        event.stop_propagation();
        grid.with_value(|state| state.borrow_mut().path_checks.clear_pending_tap_open());
        clear_selection_if_present(paste_ctx.canvas_ref, grid);
        send_terminal_message(paste_ctx, conn, &TermClientMessage::Input { data: encoded });
    }
}

fn clear_selection_if_present(
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
) {
    grid.with_value(|state| clear_grid_selection(canvas_ref, state));
}

fn clear_grid_selection(canvas_ref: NodeRef<html::Canvas>, grid: &RefCell<TermGridState>) {
    let cleared = grid.borrow_mut().take_selection().is_some();
    if cleared && let Some(canvas) = canvas_ref.try_get_untracked().flatten() {
        paint_canvas(&canvas, &grid.borrow());
    }
}

fn await_native_paste(paste_ctx: PasteCtx, mode: PasteMode) {
    paste_ctx.reset_and_focus();
    paste_ctx.arm_paste(mode);
}

fn handle_keyup_event(
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
) {
    match paste_ctx.take_armed_paste() {
        Some(PasteMode::CaptureForAgent) => {
            let (prev_tab, expected_gen) = paste_ctx.clipboard.with_value(|cb| {
                let prev_tab = cb.clear_capture_and_take_staged_tab();
                (prev_tab, cb.generation())
            });
            send_agent_paste_after_clear(paste_ctx, conn, tab_id, prev_tab, expected_gen);
        }
        Some(PasteMode::DirectPtyText) => paste_clipboard_text(paste_ctx, grid, conn),
        None => {}
    }
}

fn send_agent_paste_after_clear(
    paste_ctx: PasteCtx,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    prev_tab: Option<String>,
    expected_gen: u64,
) {
    let Some(prev_tab) = prev_tab else {
        send_agent_paste_key(paste_ctx, conn);
        return;
    };
    let Some(window) = web_sys::window() else {
        send_agent_paste_key(paste_ctx, conn);
        return;
    };
    let active_tab = tab_id.get_untracked();
    let clipboard_rc = paste_ctx.clipboard.get_value();
    let conn_rc = conn.get_value();
    spawn_local(async move {
        clipboard::delete_staged_clipboard_now(&window, &prev_tab).await;
        if clipboard_rc.generation() == expected_gen
            && tab_id.try_get_untracked().flatten() == active_tab
        {
            send_agent_paste_key_to_conn(paste_ctx, &conn_rc);
        }
    });
}

fn paste_clipboard_text(
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let pending = match clipboard::start_clipboard_text_read(&window) {
        Ok(pending) => pending,
        Err(failure) => {
            failure.report();
            return;
        }
    };
    let (grid, conn) = (grid.get_value(), conn.get_value());
    spawn_local(async move {
        match pending.finish().await {
            Ok(text) => {
                if !text.is_empty() && !send_pasted_text(paste_ctx, &grid, &conn, text) {
                    report_dropped_message();
                }
            }
            Err(failure) => failure.report(),
        }
    });
}

fn send_agent_paste_key(
    paste_ctx: PasteCtx,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    conn.with_value(|slot| send_agent_paste_key_to_conn(paste_ctx, slot));
}

fn send_agent_paste_key_to_conn(paste_ctx: PasteCtx, conn: &RefCell<Option<LiveTermConn>>) {
    send_terminal_message_to_conn(
        paste_ctx,
        conn,
        &TermClientMessage::Input {
            data: String::from("\x16"),
        },
    );
}

fn handle_copy_event(
    event: &ClipboardEvent,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    on_toast: Callback<(String, bool)>,
) {
    let selected = grid.with_value(|state| extract_selection_text(&state.borrow()));
    if let Some(extracted) = selected {
        if !extracted.text.is_empty()
            && let Some(data) = event.clipboard_data()
        {
            event.prevent_default();
            let _written = data.set_data("text/plain", &extracted.text);
        }
        if extracted.missing_lines > 0 {
            let notice = missing_lines_toast(!extracted.text.is_empty(), extracted.missing_lines);
            show_terminal_toast(on_toast, &notice, true);
        }
    }
}

fn handle_paste_event(
    event: &ClipboardEvent,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
) {
    let mode = paste_ctx
        .take_armed_paste()
        .unwrap_or(PasteMode::DirectPtyText);
    event.prevent_default();
    paste_ctx.reset_and_focus();
    if mode == PasteMode::CaptureForAgent {
        let (has_entries, expected_gen) = paste_ctx.clipboard.with_value(|cb| {
            cb.capture_from_paste_event(event);
            (cb.has_captured_entries(), cb.generation())
        });
        if has_entries
            && let Some(active_tab) = tab_id.get_untracked()
            && let Some(window) = web_sys::window()
        {
            let clipboard_rc = paste_ctx.clipboard.get_value();
            let conn_rc = conn.get_value();
            let stage_id = clipboard::generate_stage_id(&window, expected_gen);
            spawn_local(async move {
                let outcome = clipboard::stage_captured_clipboard(
                    &window,
                    &active_tab,
                    &clipboard_rc,
                    expected_gen,
                    &stage_id,
                )
                .await;
                if outcome == StageOutcome::Superseded {
                    return;
                }
                if clipboard_rc.generation() == expected_gen
                    && tab_id.try_get_untracked().flatten().as_deref() == Some(active_tab.as_str())
                {
                    send_agent_paste_key_to_conn(paste_ctx, &conn_rc);
                } else if outcome == StageOutcome::Staged {
                    clipboard::clear_staged_clipboard_if_matching(&active_tab, &stage_id);
                }
            });
        } else {
            let prev_tab = paste_ctx.clipboard.with_value(|cb| cb.take_staged_tab());
            send_agent_paste_after_clear(paste_ctx, conn, tab_id, prev_tab, expected_gen);
        }
        return;
    }
    let Some(text) = event
        .clipboard_data()
        .and_then(|data| data.get_data("text/plain").ok())
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    if !send_pasted_text(paste_ctx, &grid.get_value(), &conn.get_value(), text) {
        report_dropped_message();
    }
}

fn send_pasted_text(
    paste_ctx: PasteCtx,
    grid: &RefCell<TermGridState>,
    conn: &RefCell<Option<LiveTermConn>>,
    text: String,
) -> bool {
    paste_ctx.reset_input_sink_if_dirty();
    send_to_live_conn(conn, &pasted_text_input(&grid.borrow(), text))
}

fn pasted_text_input(
    grid: &TermGridState,
    text: impl Into<String> + std::fmt::Display,
) -> TermClientMessage {
    let data = if grid.modes.bracketed_paste() {
        format!("\x1b[200~{text}\x1b[201~")
    } else {
        text.into()
    };
    TermClientMessage::Input { data }
}

fn clear_compat_suppression(grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>) {
    grid.with_value(|state| state.borrow_mut().touch.clear_compat_suppression());
}

fn clear_compat_suppression_for_non_touch(
    event: &PointerEvent,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
) {
    if event.pointer_type() != "touch" {
        grid.with_value(|state| state.borrow_mut().touch.clear_compat_suppression());
    }
}

fn handle_stage_click(
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    on_backdrop_click: Callback<()>,
) {
    if grid.with_value(|state| state.borrow_mut().touch.take_compat_suppression()) {
        return;
    }
    on_backdrop_click.run(());
    let dismissed = paste_ctx.canvas_ref.get_untracked().is_some_and(|canvas| {
        grid.with_value(|state| touch_selection::dismiss_held(&canvas, state))
    });
    if !dismissed {
        paste_ctx.focus_preserving_active();
    }
}

fn handle_wheel_event(
    event: &WheelEvent,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    event.prevent_default();
    event.stop_propagation();

    let (modes, steps, cell, dragging_non_alt) = grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        let steps = consume_wheel_steps(event, &mut guard.wheel_accum_y);
        let pos = paste_ctx
            .canvas_ref
            .get_untracked()
            .map_or(CellPos { row: 0, col: 0 }, |canvas| {
                event_to_cell(&canvas, &guard, event.client_x(), event.client_y())
            });
        guard.links.pointer_cell = Some(pos);
        let dragging_non_alt =
            !guard.modes.alt_screen() && guard.selection.is_some_and(|sel| sel.dragging);
        (guard.modes, steps, pos, dragging_non_alt)
    });

    if steps == 0 {
        return;
    }

    let mod_bits = mouse_mod_bits(event.shift_key(), event.alt_key(), event.ctrl_key());
    send_scroll_steps(
        modes,
        steps,
        cell,
        mod_bits,
        dragging_non_alt,
        paste_ctx,
        &conn.get_value(),
    );
}

fn send_scroll_steps(
    modes: TermModes,
    steps: i32,
    cell: CellPos,
    mod_bits: u8,
    force_scrollback: bool,
    paste_ctx: PasteCtx,
    conn: &Rc<RefCell<Option<LiveTermConn>>>,
) {
    let count = usize::try_from(steps.unsigned_abs()).unwrap_or(1);
    let msg = if force_scrollback {
        TermClientMessage::Scroll { delta: steps }
    } else if modes.mouse_reporting() {
        let base_btn = if steps > 0 { 64_u8 } else { 65_u8 };
        let code = base_btn | mod_bits;
        let Some(seq) = encode_mouse_seq(
            code,
            cell.col.saturating_add(1),
            cell.row.saturating_add(1),
            false,
            modes.sgr_mouse(),
        ) else {
            return;
        };
        TermClientMessage::Input {
            data: seq.repeat(count),
        }
    } else if modes.alt_screen() {
        let letter = if steps > 0 { 'A' } else { 'B' };
        let seq = arrow_seq(letter, modes.app_cursor());
        TermClientMessage::Input {
            data: seq.repeat(count),
        }
    } else {
        TermClientMessage::Scroll { delta: steps }
    };

    send_terminal_message_to_conn(paste_ctx, conn, &msg);
}

fn link_hit_bounds(hit: &LinkHit) -> Option<(CellPos, CellPos)> {
    let first = hit.segments.first()?;
    let last = hit.segments.last()?;
    Some((
        CellPos {
            row: first.row,
            col: first.col_start,
        },
        CellPos {
            row: last.row,
            col: last.col_end,
        },
    ))
}

fn find_interactive_link_at(state: &TermGridState, pos: CellPos) -> Option<LinkHit> {
    inspect_interactive_link_at(state, pos).0
}

fn inspect_interactive_link_at(
    state: &TermGridState,
    pos: CellPos,
) -> (Option<LinkHit>, Vec<String>) {
    if let Some(hit) = links::find_link_at(
        &state.lines,
        state.cols,
        state.modes.alt_screen(),
        pos.row,
        pos.col,
    ) {
        return (Some(hit), Vec::new());
    }
    let inspection = links::inspect_path_at(
        &state.lines,
        state.cols,
        state.modes.alt_screen(),
        pos.row,
        pos.col,
        state.path_checks.resolved(),
    );
    (inspection.hit, inspection.uncached_candidates)
}

fn should_ignore_mouse_event_state(state: &TermGridState) -> bool {
    state.touch.is_tracking() || state.touch.is_suppressing_compat_mouse()
}

fn should_ignore_mouse_event(grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>) -> bool {
    grid.with_value(|state| should_ignore_mouse_event_state(&state.borrow()))
}

fn handle_mouse_down(
    event: &MouseEvent,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
) {
    if should_ignore_mouse_event(grid) {
        return;
    }
    let Some(canvas) = paste_ctx.canvas_ref.get_untracked() else {
        return;
    };
    let Some(btn) = map_mouse_button(event.button()) else {
        return;
    };
    publish_event_shift_held(event, grid);

    let (modes, pos, hit_link) = grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        guard.path_checks.clear_pending_tap_open();
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        let hit = if btn == 0 && !event.shift_key() {
            find_interactive_link_at(&guard, pos).map(|item| item.target)
        } else {
            None
        };
        (guard.modes, pos, hit)
    });

    if hit_link.is_none() {
        paste_ctx.focus_preserving_active();
    }

    if modes.mouse_reporting() && !event.shift_key() {
        event.prevent_default();
        let mod_bits = mouse_mod_bits(event.shift_key(), event.alt_key(), event.ctrl_key());
        if let Some(target) = hit_link {
            grid.with_value(|state| {
                let mut guard = state.borrow_mut();
                guard.links.pending_click = Some((pos, target));
                guard.links.suppress_click = false;
                guard.mouse_button_down = None;
                guard.pending_link_mouse_press = Some(PendingLinkMousePress { btn, pos, mod_bits });
                guard.last_mouse_cell = Some(pos);
            });
            return;
        }
        grid.with_value(|state| {
            let mut guard = state.borrow_mut();
            guard.links.pending_click = None;
            guard.links.suppress_click = false;
            guard.pending_link_mouse_press = None;
            guard.mouse_button_down = Some(btn);
            guard.last_mouse_cell = Some(pos);
            guard.set_selection(None);
        });
        conn.with_value(|slot| {
            send_mouse_report(paste_ctx, slot, modes, btn | mod_bits, pos, false);
        });
        return;
    }

    grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        guard.links.pending_click = hit_link.map(|target| (pos, target));
        guard.links.suppress_click = false;
        guard.pending_link_mouse_press = None;
        if btn == 0 {
            guard.links.pointer_cell = Some(pos);
            let next =
                SelectionState::start_pointer(pos, guard.modes.alt_screen(), guard.viewport_top());
            guard.begin_selection(next);
            paint_canvas(&canvas, &guard);
        }
    });
}

enum MouseUpAction {
    FinishSelection,
    DeferredLinkDrag {
        modes: TermModes,
        pos: CellPos,
        pending: PendingLinkMousePress,
        selection_cleared: bool,
    },
    ReleaseReportedMouse {
        modes: TermModes,
        pos: CellPos,
        btn: u8,
    },
    None,
}

fn handle_mouse_up(
    event: &MouseEvent,
    paste_ctx: PasteCtx,
    grid: &RefCell<TermGridState>,
    conn: &RefCell<Option<LiveTermConn>>,
    auto_scroller: &RefCell<SelectionAutoScroller>,
) {
    auto_scroller.borrow_mut().stop();
    let active_drag = {
        let guard = grid.borrow();
        !should_ignore_mouse_event_state(&guard)
            && (guard.mouse_button_down.is_some()
                || guard.pending_link_mouse_press.is_some()
                || guard.selection.is_some_and(|sel| sel.dragging))
    };
    if !active_drag {
        return;
    }
    let Some(canvas) = paste_ctx.canvas_ref.try_get_untracked().flatten() else {
        return;
    };
    let rect = canvas.get_bounding_client_rect();
    let pointer_inside_canvas = point_inside_rect(
        f64::from(event.client_x()),
        f64::from(event.client_y()),
        rect.left(),
        rect.top(),
        rect.right(),
        rect.bottom(),
    );
    let action = {
        let mut guard = grid.borrow_mut();
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        resolve_mouse_up_action(&mut guard, pos, pointer_inside_canvas)
    };

    match action {
        MouseUpAction::FinishSelection => {
            request_missing_history_lines(grid, |msg| send_to_live_conn(conn, msg));
            paint_canvas(&canvas, &grid.borrow());
        }
        MouseUpAction::DeferredLinkDrag {
            modes,
            pos,
            pending,
            selection_cleared,
        } => {
            if selection_cleared {
                paint_canvas(&canvas, &grid.borrow());
            }
            paste_ctx.focus_preserving_active();
            if modes.mouse_reporting() {
                send_mouse_report(
                    paste_ctx,
                    conn,
                    modes,
                    pending.btn | pending.mod_bits,
                    pending.pos,
                    false,
                );
                let release_code = pending.btn
                    | mouse_mod_bits(event.shift_key(), event.alt_key(), event.ctrl_key());
                send_mouse_report(paste_ctx, conn, modes, release_code, pos, true);
            }
        }
        MouseUpAction::ReleaseReportedMouse { modes, pos, btn } => {
            let code = btn | mouse_mod_bits(event.shift_key(), event.alt_key(), event.ctrl_key());
            send_mouse_report(paste_ctx, conn, modes, code, pos, true);
        }
        MouseUpAction::None => {}
    }
}

fn point_inside_rect(x: f64, y: f64, left: f64, top: f64, right: f64, bottom: f64) -> bool {
    x >= left && x <= right && y >= top && y <= bottom
}

fn update_pointer_cell_after_mouse_up(
    pointer_cell: &mut Option<CellPos>,
    pos: CellPos,
    pointer_inside_canvas: bool,
    active_changed: bool,
) {
    if !pointer_inside_canvas {
        *pointer_cell = None;
    } else if active_changed {
        *pointer_cell = Some(pos);
    }
}

fn resolve_mouse_up_action(
    guard: &mut TermGridState,
    pos: CellPos,
    pointer_inside_canvas: bool,
) -> MouseUpAction {
    let down = guard.mouse_button_down.take();
    let pending_press = guard.pending_link_mouse_press.take();
    if !pointer_inside_canvas {
        guard.links.pointer_cell = None;
    }
    if down.is_some() && guard.last_mouse_cell != Some(pos) {
        guard.links.pending_click = None;
        guard.links.suppress_click = true;
    }
    if let Some(mut sel) = guard.selection
        && sel.dragging
    {
        let viewport_top = guard.viewport_top();
        let active_changed = sel.coords.set_active(pos, viewport_top);
        update_pointer_cell_after_mouse_up(
            &mut guard.links.pointer_cell,
            pos,
            pointer_inside_canvas,
            active_changed,
        );
        sel.dragging = false;
        if sel.coords.has_non_empty_span() {
            guard.set_selection(Some(sel));
            guard.sync_selection_cache();
            guard.links.pending_click = None;
            guard.links.suppress_click = true;
        } else {
            guard.set_selection(None);
        }
        MouseUpAction::FinishSelection
    } else if let Some(pending) = pending_press {
        if pos == pending.pos {
            MouseUpAction::None
        } else {
            guard.links.pending_click = None;
            guard.links.suppress_click = true;
            let selection_cleared = guard.selection.is_some();
            guard.set_selection(None);
            MouseUpAction::DeferredLinkDrag {
                modes: guard.modes,
                pos,
                pending,
                selection_cleared,
            }
        }
    } else if let Some(btn) = down
        && guard.modes.mouse_reporting()
    {
        MouseUpAction::ReleaseReportedMouse {
            modes: guard.modes,
            pos,
            btn,
        }
    } else {
        MouseUpAction::None
    }
}

enum HoverUrlUpdate {
    Unchanged,
    Changed(Option<String>),
}

struct MouseMoveOutcome {
    modes: TermModes,
    pos: CellPos,
    needs_paint: bool,
    hover_url: HoverUrlUpdate,
    deferred_press: Option<PendingLinkMousePress>,
    motion_btn: Option<u8>,
    probe_list: Vec<String>,
}

fn handle_mouse_move(
    event: &MouseEvent,
    paste_ctx: PasteCtx,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    path_scanner: StoredValue<Rc<RefCell<PathScanScheduler>>, LocalStorage>,
    set_hovered_url: WriteSignal<Option<String>>,
) {
    if should_ignore_mouse_event(grid) {
        return;
    }
    let Some(canvas) = paste_ctx.canvas_ref.get_untracked() else {
        return;
    };
    publish_event_shift_held(event, grid);
    let outcome = grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        advance_mouse_move(&mut guard, pos, event.shift_key())
    });

    if let HoverUrlUpdate::Changed(url_opt) = outcome.hover_url {
        set_hovered_url.set(url_opt);
    }

    if outcome.needs_paint {
        grid.with_value(|state| paint_canvas(&canvas, &state.borrow()));
    }

    if !outcome.probe_list.is_empty() {
        path_scanner.with_value(|scanner| probe_candidates(scanner, outcome.probe_list));
    }

    if let Some(pending) = outcome.deferred_press {
        paste_ctx.focus_preserving_active();
        if outcome.modes.mouse_reporting() {
            conn.with_value(|slot| {
                send_mouse_report(
                    paste_ctx,
                    slot,
                    outcome.modes,
                    pending.btn | pending.mod_bits,
                    pending.pos,
                    false,
                );
            });
        }
    }

    if let Some(btn) = outcome.motion_btn {
        let code =
            (32 + btn) | mouse_mod_bits(event.shift_key(), event.alt_key(), event.ctrl_key());
        conn.with_value(|slot| {
            send_mouse_report(paste_ctx, slot, outcome.modes, code, outcome.pos, false);
        });
    }
}

fn handle_window_mouse_move(
    event: &MouseEvent,
    paste_ctx: PasteCtx,
    grid: &RefCell<TermGridState>,
    conn: &RefCell<Option<LiveTermConn>>,
    auto_scroller: &RefCell<SelectionAutoScroller>,
) {
    let dragging = {
        let guard = grid.borrow();
        !should_ignore_mouse_event_state(&guard) && guard.selection.is_some_and(|sel| sel.dragging)
    };
    if !dragging {
        return;
    }
    if event.buttons() == 0 {
        handle_mouse_up(event, paste_ctx, grid, conn, auto_scroller);
        return;
    }
    let Some(canvas) = paste_ctx.canvas_ref.try_get_untracked().flatten() else {
        auto_scroller.borrow_mut().stop();
        return;
    };
    let rect = canvas.get_bounding_client_rect();
    let (needs_paint, autoscroll_delta) = {
        let mut guard = grid.borrow_mut();
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        guard.links.pointer_cell = Some(pos);
        let viewport_top = guard.viewport_top();
        let mut changed = false;
        if let Some(mut sel) = guard.selection
            && sel.dragging
            && sel.coords.set_active(pos, viewport_top)
        {
            guard.set_selection(Some(sel));
            guard.sync_selection_cache();
            guard.links.pending_click = None;
            changed = true;
        }
        let delta = edge_autoscroll_delta(
            f64::from(event.client_y()),
            rect.top(),
            rect.bottom(),
            guard.rows,
            guard.modes.alt_screen(),
        );
        (changed, delta)
    };
    auto_scroller.borrow_mut().update_delta(autoscroll_delta);
    if needs_paint {
        paint_canvas(&canvas, &grid.borrow());
    }
}

fn advance_mouse_move(guard: &mut TermGridState, pos: CellPos, shift: bool) -> MouseMoveOutcome {
    guard.links.pointer_cell = Some(pos);
    if let Some(mut sel) = guard.selection
        && sel.dragging
    {
        guard.links.last_hover_cell = None;
        let viewport_top = guard.viewport_top();
        if sel.coords.set_active(pos, viewport_top) {
            guard.set_selection(Some(sel));
            guard.sync_selection_cache();
            guard.links.pending_click = None;
            let hover_url = if guard.links.hovered.take().is_some() {
                HoverUrlUpdate::Changed(None)
            } else {
                HoverUrlUpdate::Unchanged
            };
            return MouseMoveOutcome {
                modes: guard.modes,
                pos,
                needs_paint: true,
                hover_url,
                deferred_press: None,
                motion_btn: None,
                probe_list: Vec::new(),
            };
        }
        return MouseMoveOutcome {
            modes: guard.modes,
            pos,
            needs_paint: false,
            hover_url: HoverUrlUpdate::Unchanged,
            deferred_press: None,
            motion_btn: None,
            probe_list: Vec::new(),
        };
    }

    let hover_unchanged =
        guard.links.last_hover_cell == Some(pos) && guard.links.last_hover_shift == shift;
    let (hover_changed, hover_url, probe_list) = if hover_unchanged {
        (false, HoverUrlUpdate::Unchanged, Vec::new())
    } else {
        guard.links.last_hover_cell = Some(pos);
        guard.links.last_hover_shift = shift;
        let (next_link, candidates) = if shift {
            (None, Vec::new())
        } else {
            inspect_interactive_link_at(guard, pos)
        };
        if guard.links.hovered == next_link {
            (false, HoverUrlUpdate::Unchanged, candidates)
        } else {
            let label = next_link.as_ref().map(|item| item.target.display_label());
            guard.links.hovered = next_link;
            (true, HoverUrlUpdate::Changed(label), candidates)
        }
    };

    let (deferred_press, selection_cleared, motion_btn) =
        if let Some((pending, cleared, motion)) = take_pending_link_drag(guard, pos) {
            (Some(pending), cleared, motion)
        } else {
            (None, false, take_reported_mouse_motion(guard, pos))
        };
    MouseMoveOutcome {
        modes: guard.modes,
        pos,
        needs_paint: hover_changed || selection_cleared,
        hover_url,
        deferred_press,
        motion_btn,
        probe_list,
    }
}

fn take_pending_link_drag(
    guard: &mut TermGridState,
    pos: CellPos,
) -> Option<(PendingLinkMousePress, bool, Option<u8>)> {
    let pending = guard.pending_link_mouse_press?;
    if pos == pending.pos {
        return None;
    }
    guard.pending_link_mouse_press = None;
    guard.links.pending_click = None;
    guard.links.suppress_click = true;
    guard.mouse_button_down = Some(pending.btn);
    guard.last_mouse_cell = Some(pos);
    let selection_cleared = guard.selection.is_some();
    guard.set_selection(None);
    let motion_btn = (guard.modes.mouse_reporting()
        && (guard.modes.mouse_drag() || guard.modes.mouse_motion()))
    .then_some(pending.btn);
    Some((pending, selection_cleared, motion_btn))
}

fn send_mouse_report(
    paste_ctx: PasteCtx,
    conn: &RefCell<Option<LiveTermConn>>,
    modes: TermModes,
    code: u8,
    pos: CellPos,
    release: bool,
) {
    if let Some(seq) = encode_mouse_seq(
        code,
        pos.col.saturating_add(1),
        pos.row.saturating_add(1),
        release,
        modes.sgr_mouse(),
    ) {
        send_terminal_message_to_conn(paste_ctx, conn, &TermClientMessage::Input { data: seq });
    }
}

fn take_reported_mouse_motion(guard: &mut TermGridState, pos: CellPos) -> Option<u8> {
    let wants_motion = guard.modes.mouse_reporting()
        && (guard.modes.mouse_motion()
            || (guard.modes.mouse_drag() && guard.mouse_button_down.is_some()));
    if !wants_motion || guard.last_mouse_cell == Some(pos) {
        return None;
    }
    if guard.mouse_button_down.is_some() {
        guard.links.pending_click = None;
        guard.links.suppress_click = true;
    }
    guard.last_mouse_cell = Some(pos);
    Some(guard.mouse_button_down.unwrap_or(3))
}

fn publish_event_shift_held(
    event: &MouseEvent,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
) {
    grid.with_value(|state| state.borrow().canvas_cursor)
        .publish_shift_held(event.shift_key());
}

fn handle_mouse_leave(
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    set_hovered_url: WriteSignal<Option<String>>,
) {
    let cleared = grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        if !guard.selection.is_some_and(|sel| sel.dragging) {
            guard.links.pointer_cell = None;
        }
        guard.links.last_hover_cell = None;
        guard.links.hovered.take().is_some()
    });
    if cleared {
        set_hovered_url.set(None);
        if let Some(canvas) = canvas_ref.get_untracked() {
            grid.with_value(|state| paint_canvas(&canvas, &state.borrow()));
        }
    }
}

enum CanvasClickAction {
    SuppressGhostClick,
    OpenLink(LinkTarget),
    ProbeTap(CellPos, Vec<String>),
    ForwardToStage,
}

fn handle_canvas_click(
    event: &MouseEvent,
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    path_scanner: StoredValue<Rc<RefCell<PathScanScheduler>>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_backdrop_click: Callback<()>,
) {
    let Some(canvas) = canvas_ref.get_untracked() else {
        return;
    };
    let action = grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        if guard.touch.take_compat_suppression() {
            guard.links.pending_click = None;
            guard.links.suppress_click = false;
            return CanvasClickAction::SuppressGhostClick;
        }
        if guard.links.suppress_click {
            guard.links.suppress_click = false;
            guard.links.pending_click = None;
            return CanvasClickAction::ForwardToStage;
        }
        if event.shift_key() {
            guard.links.pending_click = None;
            return CanvasClickAction::ForwardToStage;
        }
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        let pending = guard.links.pending_click.take();
        if let Some((down_pos, target)) = pending
            && down_pos == pos
        {
            return CanvasClickAction::OpenLink(target);
        }
        if guard.selection.is_some_and(SelectionState::has_range) {
            return CanvasClickAction::ForwardToStage;
        }
        let (hit, candidates) = inspect_interactive_link_at(&guard, pos);
        if let Some(item) = hit {
            CanvasClickAction::OpenLink(item.target)
        } else if candidates.is_empty() {
            CanvasClickAction::ForwardToStage
        } else {
            CanvasClickAction::ProbeTap(pos, candidates)
        }
    });

    match action {
        CanvasClickAction::SuppressGhostClick => {
            event.prevent_default();
            event.stop_propagation();
        }
        CanvasClickAction::OpenLink(target) => {
            event.prevent_default();
            event.stop_propagation();
            on_backdrop_click.run(());
            let active_tab = tab_id.get_untracked();
            open_link_target(&target, active_tab.as_deref());
        }
        CanvasClickAction::ProbeTap(pos, candidates) => {
            path_scanner.with_value(|scanner| probe_tap_at_cell(scanner, pos, candidates));
        }
        CanvasClickAction::ForwardToStage => {}
    }
}

fn open_link_target(target: &LinkTarget, tab_id: Option<&str>) {
    let url = target.browser_open_url(tab_id);
    if let Some(window) = web_sys::window() {
        let _opened =
            window.open_with_url_and_target_and_features(&url, "_blank", "noopener,noreferrer");
    }
}

fn handle_dblclick(
    event: &MouseEvent,
    canvas_ref: NodeRef<html::Canvas>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
) {
    let Some(canvas) = canvas_ref.get_untracked() else {
        return;
    };
    grid.with_value(|state| {
        let mut guard = state.borrow_mut();
        if touch_selection::is_held(&guard) {
            return;
        }
        if guard.modes.mouse_reporting() && !event.shift_key() {
            return;
        }
        let pos = event_to_cell(&canvas, &guard, event.client_x(), event.client_y());
        if let Some((start, end)) = word_cells_at(&guard, pos) {
            let next = SelectionState::from_viewport_range(
                start,
                end,
                SelectionOrigin::Pointer,
                guard.modes.alt_screen(),
                guard.viewport_top(),
            );
            guard.begin_selection(next);
            paint_canvas(&canvas, &guard);
        }
    });
}

fn consume_wheel_steps(event: &WheelEvent, accum_y: &mut f64) -> i32 {
    let dy = event.delta_y();
    if !dy.is_finite() || dy == 0.0 {
        return 0;
    }
    match event.delta_mode() {
        WheelEvent::DOM_DELTA_LINE => {
            *accum_y = 0.0;
            let mag = float_to_u32(dy.abs().round()).clamp(1, 5);
            let signed = i32::try_from(mag).unwrap_or(1);
            if dy < 0.0 { signed } else { -signed }
        }
        WheelEvent::DOM_DELTA_PAGE => {
            *accum_y = 0.0;
            if dy < 0.0 { 5 } else { -5 }
        }
        _ => {
            if (*accum_y > 0.0 && dy < 0.0) || (*accum_y < 0.0 && dy > 0.0) {
                *accum_y = 0.0;
            }
            *accum_y += dy;
            let raw_steps = float_to_u32((*accum_y / WHEEL_PIXELS_PER_STEP).abs().floor());
            if raw_steps == 0 {
                return 0;
            }
            let clamped = raw_steps.min(3);
            let direction = if *accum_y < 0.0 { 1 } else { -1 };
            *accum_y -= f64::from(raw_steps) * WHEEL_PIXELS_PER_STEP * f64::from(-direction);
            direction * i32::try_from(clamped).unwrap_or(1)
        }
    }
}

fn event_to_cell(
    canvas: &HtmlCanvasElement,
    state: &TermGridState,
    client_x: i32,
    client_y: i32,
) -> CellPos {
    client_point_to_cell(canvas, state, f64::from(client_x), f64::from(client_y))
}

fn client_point_to_cell(
    canvas: &HtmlCanvasElement,
    state: &TermGridState,
    client_x: f64,
    client_y: f64,
) -> CellPos {
    let rect = canvas.get_bounding_client_rect();
    let rel_x = (client_x - rect.left()).max(0.0);
    let rel_y = (client_y - rect.top()).max(0.0);
    let max_col = state.cols.saturating_sub(1);
    let max_row = state.rows.saturating_sub(1);
    let col = float_to_u16((rel_x / state.cell_width).floor()).min(max_col);
    let row = float_to_u16((rel_y / CELL_HEIGHT_PX).floor()).min(max_row);
    CellPos { row, col }
}

const fn map_mouse_button(button: i16) -> Option<u8> {
    match button {
        0 => Some(0),
        1 => Some(1),
        2 => Some(2),
        _ => None,
    }
}

const fn mouse_mod_bits(shift: bool, alt: bool, ctrl: bool) -> u8 {
    (if shift { 4 } else { 0 }) | (if alt { 8 } else { 0 }) | (if ctrl { 16 } else { 0 })
}

fn encode_mouse_seq(code: u8, col: u16, row: u16, release: bool, sgr: bool) -> Option<String> {
    if sgr {
        let suffix = if release { 'm' } else { 'M' };
        return Some(format!("\x1b[<{code};{col};{row}{suffix}"));
    }
    if col > 223 || row > 223 {
        return None;
    }
    let btn_byte = 32_u8.saturating_add(if release { 3 } else { code });
    let col_byte = 32_u8.saturating_add(u8::try_from(col).ok()?);
    let row_byte = 32_u8.saturating_add(u8::try_from(row).ok()?);
    Some(format!(
        "\x1b[M{}{}{}",
        char::from(btn_byte),
        char::from(col_byte),
        char::from(row_byte),
    ))
}

fn write_clipboard_text(text: String, missing_lines: usize, on_toast: Callback<(String, bool)>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let pending = clipboard::start_clipboard_text_write(&window, text);
    spawn_local(async move {
        match pending.finish().await {
            Ok(()) => {
                if missing_lines > 0 {
                    let notice = missing_lines_toast(true, missing_lines);
                    show_terminal_toast(on_toast, &notice, true);
                }
            }
            Err(failure) => {
                failure.report();
                show_terminal_toast(on_toast, "Copy failed", true);
            }
        }
    });
}

fn word_cells_at(state: &TermGridState, pos: CellPos) -> Option<(CellPos, CellPos)> {
    selection_word_cells_at(&state.lines, state.cols, pos)
}

fn widen_to_whole_glyphs(
    state: &TermGridState,
    start: CellPos,
    end: CellPos,
) -> (CellPos, CellPos) {
    widen_viewport_to_whole_glyphs(&state.lines, state.cols, start, end)
}

fn extract_selection_text(state: &TermGridState) -> Option<ExtractedSelection> {
    extract_grid_selection_text(
        state.selection,
        &state.lines,
        &state.selection_cache,
        state.viewport_top(),
        state.rows,
        state.cols,
    )
}

fn send_terminal_message(
    paste_ctx: PasteCtx,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    message: &TermClientMessage,
) {
    conn.with_value(|slot| send_terminal_message_to_conn(paste_ctx, slot, message));
}

fn send_terminal_message_to_conn(
    paste_ctx: PasteCtx,
    conn: &RefCell<Option<LiveTermConn>>,
    message: &TermClientMessage,
) {
    if matches!(message, TermClientMessage::Input { .. }) {
        paste_ctx.reset_input_sink_if_dirty();
    }
    send_or_report_dropped(conn, message);
}

fn send_or_report_dropped(conn: &RefCell<Option<LiveTermConn>>, message: &TermClientMessage) {
    if !send_to_live_conn(conn, message) {
        report_dropped_message();
    }
}

fn report_dropped_message() {
    web_sys::console::warn_1(&JsValue::from_str(
        "terminal: message dropped because the terminal is not connected",
    ));
}

fn send_to_live_conn(conn: &RefCell<Option<LiveTermConn>>, message: &TermClientMessage) -> bool {
    conn.borrow()
        .as_ref()
        .is_some_and(|live| live.send(message))
}

struct TermConnectOptions {
    theme_mode: ThemeMode,
    is_reconnect: bool,
    ui: TermUiSignals,
    osc52_copies: Osc52ClipboardWriter,
    path_scanner: Rc<RefCell<PathScanScheduler>>,
    auto_scroller: Rc<RefCell<SelectionAutoScroller>>,
}

fn connect_terminal_socket(
    tab_id: &str,
    paste_ctx: PasteCtx,
    grid_rc: &Rc<RefCell<TermGridState>>,
    clipboard_rc: &Rc<BrowserClipboard>,
    reconnect_rc: &Rc<RefCell<TermReconnectState>>,
    options: TermConnectOptions,
) -> Option<LiveTermConn> {
    let canvas_ref = paste_ctx.canvas_ref;
    let window = web_sys::window()?;
    let url = terminal_ws_url(&window, tab_id)?;
    let socket = WebSocket::new(&url).ok()?;

    {
        options.auto_scroller.borrow_mut().stop();
        let mut guard = grid_rc.borrow_mut();
        guard.dark = is_dark_theme(options.theme_mode);
        if options.is_reconnect {
            guard.selection_cache.clear();
        } else {
            guard.lifecycle.reset_for_new_tab();
            guard.history_base = 0;
            guard.history_size = 0;
            guard.display_offset = 0;
            guard.set_selection(None);
            guard.links = LinkInteractionState::default();
            guard.set_modes(TermModes::default());
            if is_touch_primary() {
                guard.focused = false;
            }
        }
        guard.clear_pointer_press_state();
        guard.wheel_accum_y = 0.0;
        touch_selection::publish_layout(&guard);
    }

    let opened_once = Rc::new(Cell::new(false));
    let open_opened_once = Rc::clone(&opened_once);
    let open_grid = Rc::clone(grid_rc);
    let open_reconnect = Rc::clone(reconnect_rc);
    let open_sock = socket.clone();
    let is_reconnect = options.is_reconnect;
    let on_open = Closure::<dyn FnMut()>::new(move || {
        open_opened_once.set(true);
        {
            let mut state = open_reconnect.borrow_mut();
            state.clear_timers();
            state.attempts = 0;
        }
        if let Some(canvas) = canvas_ref.try_get_untracked().flatten() {
            let (cols, rows) = fit_canvas_and_measure(&canvas, &open_grid);
            if let Ok(payload) = serde_json::to_string(&TermClientMessage::Resize { cols, rows }) {
                let _sent = open_sock.send_with_str(&payload);
            }
            if !is_reconnect && !is_touch_primary() {
                paste_ctx.reset_and_focus();
            } else {
                paste_ctx.reset_input_sink_if_dirty();
            }
        } else {
            paste_ctx.reset_input_sink_if_dirty();
        }
        flush_pending_pastes(paste_ctx, &open_reconnect, &open_grid, &open_sock);
    });

    let close_auto_scroller = Rc::clone(&options.auto_scroller);
    let msg_ctx = TermMessageHandlerCtx {
        tab_id: tab_id.to_owned(),
        canvas_ref,
        grid: Rc::clone(grid_rc),
        clipboard: Rc::clone(clipboard_rc),
        reconnect: Rc::clone(reconnect_rc),
        path_scanner: options.path_scanner,
        auto_scroller: options.auto_scroller,
        socket: socket.clone(),
        osc52_copies: options.osc52_copies,
        ui: options.ui,
    };
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        handle_terminal_socket_message(&event, &msg_ctx);
    });

    let close_grid = Rc::clone(grid_rc);
    let close_reconnect = Rc::clone(reconnect_rc);
    let on_handshake_failed = options.ui.on_tab_handshake_failed;
    let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_event: CloseEvent| {
        close_auto_scroller.borrow_mut().stop();
        close_grid.borrow_mut().clear_history_request_in_flight();
        close_reconnect.borrow_mut().clear_connect_timer();
        if !close_grid.borrow().lifecycle.should_reconnect() {
            return;
        }
        if !opened_once.get() {
            on_handshake_failed.run(());
        }
        schedule_term_retry(&close_reconnect);
    });

    socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

    arm_term_connect_deadline(reconnect_rc);

    Some(LiveTermConn {
        socket,
        _on_open: on_open,
        _on_message: on_message,
        _on_close: on_close,
    })
}

struct TermMessageHandlerCtx {
    tab_id: String,
    canvas_ref: NodeRef<html::Canvas>,
    grid: Rc<RefCell<TermGridState>>,
    clipboard: Rc<BrowserClipboard>,
    reconnect: Rc<RefCell<TermReconnectState>>,
    path_scanner: Rc<RefCell<PathScanScheduler>>,
    auto_scroller: Rc<RefCell<SelectionAutoScroller>>,
    socket: WebSocket,
    osc52_copies: Osc52ClipboardWriter,
    ui: TermUiSignals,
}

fn handle_terminal_socket_message(event: &MessageEvent, ctx: &TermMessageHandlerCtx) {
    let Some(text) = event.data().as_string() else {
        return;
    };
    let Ok(message) = serde_json::from_str::<TermServerMessage>(&text) else {
        return;
    };
    match message {
        TermServerMessage::ClipboardRequest { request_id, op } => {
            clipboard::handle_clipboard_request(request_id, op, &ctx.clipboard);
        }
        TermServerMessage::ClipboardCopy { text } => {
            ctx.clipboard.clear_capture();
            ctx.osc52_copies.write_latest(text);
        }
        message => {
            if matches!(
                message,
                TermServerMessage::Exited { .. } | TermServerMessage::Closed
            ) {
                ctx.reconnect.borrow_mut().reset_for_tab();
                ctx.auto_scroller.borrow_mut().stop();
            }
            match apply_server_message(&ctx.grid, message, ctx.ui) {
                ServerMessageOutcome::FrameUpdated { lines_changed } => {
                    if lines_changed {
                        ctx.path_scanner.borrow_mut().schedule();
                    }
                    ctx.auto_scroller.borrow_mut().on_frame_update();
                    request_missing_history_lines(&ctx.grid, |msg| {
                        send_on_socket(&ctx.socket, msg)
                    });
                    if let Some(canvas) = ctx.canvas_ref.try_get_untracked().flatten() {
                        paint_canvas(&canvas, &ctx.grid.borrow());
                    }
                }
                ServerMessageOutcome::HistoryFilled { should_continue } => {
                    if should_continue {
                        request_missing_history_lines(&ctx.grid, |msg| {
                            send_on_socket(&ctx.socket, msg)
                        });
                    }
                }
                ServerMessageOutcome::Exited => {
                    if let Some(canvas) = ctx.canvas_ref.try_get_untracked().flatten() {
                        paint_canvas(&canvas, &ctx.grid.borrow());
                    }
                }
                ServerMessageOutcome::Closed => {
                    ctx.path_scanner.borrow_mut().cancel();
                    ctx.ui.on_tab_closed.run(ctx.tab_id.clone());
                }
                ServerMessageOutcome::Ignored => {}
            }
        }
    }
}

fn arm_term_connect_deadline(reconnect_rc: &RefCell<TermReconnectState>) {
    let mut state = reconnect_rc.borrow_mut();
    state.clear_connect_timer();
    if !state.alive {
        return;
    }
    if let Some(timer) = state.connect_timer.as_mut()
        && let Err(cause) = timer.arm(TERM_CONNECT_DEADLINE_MS)
    {
        warn_terminal_failure("scheduling the terminal connect deadline", &cause);
    }
}

fn schedule_term_retry(reconnect_rc: &RefCell<TermReconnectState>) {
    let mut guard = reconnect_rc.borrow_mut();
    let state = &mut *guard;
    let Some(timer) = state.retry_timer.as_mut() else {
        return;
    };
    if !state.alive || timer.is_pending() {
        return;
    }
    state.attempts = state.attempts.saturating_add(1);
    let delay_ms = term_backoff_ms(timer.window(), state.attempts);
    let delay_i32 = i32::try_from(delay_ms).unwrap_or(i32::MAX);
    if let Err(cause) = timer.arm(delay_i32) {
        warn_terminal_failure("scheduling the terminal reconnect", &cause);
    }
}

fn request_term_resync(
    reconnect_rc: &Rc<RefCell<TermReconnectState>>,
    grid_rc: &Rc<RefCell<TermGridState>>,
    set_retry_rev: WriteSignal<u64>,
) {
    if !grid_rc.borrow().lifecycle.should_reconnect() {
        return;
    }
    let should_fire = {
        let mut state = reconnect_rc.borrow_mut();
        if state.alive {
            state.clear_timers();
            state.attempts = 0;
            true
        } else {
            false
        }
    };
    if should_fire {
        set_retry_rev.update(|rev| *rev = rev.wrapping_add(1));
    }
}

fn install_term_lifecycle_listeners(
    paste_ctx: PasteCtx,
    reconnect_rc: &Rc<RefCell<TermReconnectState>>,
    auto_scroller_rc: &Rc<RefCell<SelectionAutoScroller>>,
    grid_rc: &Rc<RefCell<TermGridState>>,
    conn_rc: &Rc<RefCell<Option<LiveTermConn>>>,
    set_retry_rev: WriteSignal<u64>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let paste_ref = paste_ctx.paste_ref;
    let mut listeners = Vec::new();

    if let Some(document) = window.document() {
        let vis_doc = document.clone();
        let vis_reconnect = Rc::clone(reconnect_rc);
        let vis_scroller = Rc::clone(auto_scroller_rc);
        let vis_grid = Rc::clone(grid_rc);
        let vis_conn = Rc::clone(conn_rc);
        let on_vis = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            if vis_doc.hidden() {
                vis_scroller.borrow_mut().stop();
                if is_touch_primary() {
                    blur_terminal_input(paste_ref);
                }
                let mut state = vis_reconnect.borrow_mut();
                state.was_hidden = true;
                state.clear_timers();
                return;
            }
            let was_hidden = {
                let mut state = vis_reconnect.borrow_mut();
                let prev = state.was_hidden;
                state.was_hidden = false;
                prev
            };
            if was_hidden && is_touch_primary() {
                blur_terminal_input(paste_ref);
            }
            let socket_not_open = vis_conn
                .borrow()
                .as_ref()
                .is_none_or(|live| live.socket.ready_state() != WebSocket::OPEN);
            if was_hidden || socket_not_open {
                request_term_resync(&vis_reconnect, &vis_grid, set_retry_rev);
            }
        }));
        listeners.extend(AttachedEventListener::attach(
            document.into(),
            "visibilitychange",
            &on_vis,
        ));
    }

    let win_target: EventTarget = window.into();
    let blur_scroller = Rc::clone(auto_scroller_rc);
    let on_window_blur = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        blur_scroller.borrow_mut().stop();
        if is_touch_primary() {
            blur_terminal_input(paste_ref);
        }
    }));
    listeners.extend(AttachedEventListener::attach(
        win_target.clone(),
        "blur",
        &on_window_blur,
    ));
    let ps_reconnect = Rc::clone(reconnect_rc);
    let ps_grid = Rc::clone(grid_rc);
    let on_pageshow = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let persisted = Reflect::get(&event, &JsValue::from_str("persisted"))
            .ok()
            .and_then(|val| val.as_bool())
            .unwrap_or(false);
        if persisted {
            request_term_resync(&ps_reconnect, &ps_grid, set_retry_rev);
        }
    }));
    listeners.extend(AttachedEventListener::attach(
        win_target.clone(),
        "pageshow",
        &on_pageshow,
    ));

    let online_reconnect = Rc::clone(reconnect_rc);
    let online_grid = Rc::clone(grid_rc);
    let on_online = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        request_term_resync(&online_reconnect, &online_grid, set_retry_rev);
    }));
    listeners.extend(AttachedEventListener::attach(
        win_target.clone(),
        "online",
        &on_online,
    ));

    listeners.extend(attach_window_selection_listeners(
        win_target,
        paste_ctx,
        grid_rc,
        conn_rc,
        auto_scroller_rc,
    ));

    reconnect_rc.borrow_mut().listeners.extend(listeners);
}

fn attach_window_selection_listeners(
    win_target: EventTarget,
    paste_ctx: PasteCtx,
    grid_rc: &Rc<RefCell<TermGridState>>,
    conn_rc: &Rc<RefCell<Option<LiveTermConn>>>,
    auto_scroller_rc: &Rc<RefCell<SelectionAutoScroller>>,
) -> Vec<AttachedEventListener> {
    let mut listeners = Vec::new();
    let move_grid = Rc::clone(grid_rc);
    let move_conn = Rc::clone(conn_rc);
    let move_scroller = Rc::clone(auto_scroller_rc);
    let on_window_mousemove = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if let Some(mouse_event) = event.dyn_ref::<MouseEvent>() {
            handle_window_mouse_move(
                mouse_event,
                paste_ctx,
                &move_grid,
                &move_conn,
                &move_scroller,
            );
        }
    }));
    listeners.extend(AttachedEventListener::attach(
        win_target.clone(),
        "mousemove",
        &on_window_mousemove,
    ));

    let up_grid = Rc::clone(grid_rc);
    let up_conn = Rc::clone(conn_rc);
    let up_scroller = Rc::clone(auto_scroller_rc);
    let on_mouseup = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if let Some(mouse_event) = event.dyn_ref::<MouseEvent>() {
            handle_mouse_up(mouse_event, paste_ctx, &up_grid, &up_conn, &up_scroller);
        }
    }));
    listeners.extend(AttachedEventListener::attach(
        win_target,
        "mouseup",
        &on_mouseup,
    ));
    listeners
}

fn term_backoff_ms(window: &Window, attempts: u32) -> u32 {
    let shift = attempts.saturating_sub(1).min(5);
    let base = TERM_INITIAL_RETRY_MS
        .saturating_mul(1_u32.checked_shl(shift).unwrap_or(u32::MAX))
        .min(TERM_MAX_RETRY_MS);
    let half = base / 2;
    let byte = term_random_byte(window);
    let jitter = (half.saturating_mul(u32::from(byte))) / u32::from(u8::MAX);
    half.saturating_add(jitter)
        .clamp(TERM_INITIAL_RETRY_MS, TERM_MAX_RETRY_MS)
}

fn term_random_byte(window: &Window) -> u8 {
    let mut buf = [0_u8; 1];
    if let Ok(crypto) = window.crypto()
        && crypto.get_random_values_with_u8_array(&mut buf).is_ok()
    {
        return buf[0];
    }
    u8::MAX / 2
}

fn install_resize_listener(
    canvas_ref: NodeRef<html::Canvas>,
    grid: Rc<RefCell<TermGridState>>,
    conn: Rc<RefCell<Option<LiveTermConn>>>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    install_font_refit_listener(&window, canvas_ref, &grid, &conn);
    let on_resize = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        crate::dom_events::sync_keyboard_inset();
        refit_terminal_canvas(canvas_ref, &grid, &conn);
    }));
    let window_target: EventTarget = window.clone().into();
    let resize_listeners = StoredValue::new_local(
        std::iter::once(window_target)
            .chain(window.visual_viewport().map(EventTarget::from))
            .filter_map(|target| AttachedEventListener::attach(target, "resize", &on_resize))
            .collect::<Vec<_>>(),
    );
    on_cleanup(move || resize_listeners.dispose());
}

fn install_font_refit_listener(
    window: &Window,
    canvas_ref: NodeRef<html::Canvas>,
    grid: &Rc<RefCell<TermGridState>>,
    conn: &Rc<RefCell<Option<LiveTermConn>>>,
) {
    let Some(fonts) = window.document().map(|document| document.fonts()) else {
        return;
    };
    let on_fonts_loaded = {
        let grid = Rc::clone(grid);
        let conn = Rc::clone(conn);
        Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            if font_load_event_affects_terminal(&event) {
                refit_terminal_after_font_load(canvas_ref, &grid, &conn);
            }
        }))
    };
    let font_target: EventTarget = fonts.clone().into();
    let font_watch = StoredValue::new_local(AttachedEventListener::attach(
        font_target,
        "loadingdone",
        &on_fonts_loaded,
    ));
    on_cleanup(move || font_watch.dispose());

    let font_set = FontSet::new();
    let mut promises = vec![fonts.load(&font_set.regular)];
    if let Ok(ready) = fonts.ready() {
        promises.push(ready);
    }
    for promise in promises {
        let grid = Rc::clone(grid);
        let conn = Rc::clone(conn);
        spawn_local(async move {
            if JsFuture::from(promise).await.is_ok() {
                refit_terminal_after_font_load(canvas_ref, &grid, &conn);
            }
        });
    }
}

fn is_terminal_font_family(family: &str) -> bool {
    family
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .eq_ignore_ascii_case(TERMINAL_FONT_FAMILY_NAME)
}

fn font_load_event_affects_terminal(event: &Event) -> bool {
    let Some(load_event) = event.dyn_ref::<FontFaceSetLoadEvent>() else {
        return false;
    };
    load_event.fontfaces().iter().any(|item| {
        item.dyn_ref::<FontFace>()
            .is_some_and(|face| is_terminal_font_family(&face.family()))
    })
}

fn refit_terminal_after_font_load(
    canvas_ref: NodeRef<html::Canvas>,
    grid: &Rc<RefCell<TermGridState>>,
    conn: &Rc<RefCell<Option<LiveTermConn>>>,
) {
    let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
        return;
    };
    let prev_size = {
        let state = grid.borrow();
        (state.cols, state.rows)
    };
    let next_size = fit_canvas_and_measure(&canvas, grid);
    if next_size != prev_size && conn.borrow().as_ref().is_some_and(LiveTermConn::is_open) {
        let (cols, rows) = next_size;
        send_or_report_dropped(conn, &TermClientMessage::Resize { cols, rows });
    }
    paint_canvas(&canvas, &grid.borrow());
}

fn refit_terminal_canvas(
    canvas_ref: NodeRef<html::Canvas>,
    grid: &Rc<RefCell<TermGridState>>,
    conn: &Rc<RefCell<Option<LiveTermConn>>>,
) {
    let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
        return;
    };
    let (cols, rows) = fit_canvas_and_measure(&canvas, grid);
    send_or_report_dropped(conn, &TermClientMessage::Resize { cols, rows });
    paint_canvas(&canvas, &grid.borrow());
}

fn observe_canvas_size(
    canvas_ref: NodeRef<html::Canvas>,
    grid: Rc<RefCell<TermGridState>>,
    conn: Rc<RefCell<Option<LiveTermConn>>>,
) {
    let on_resize = Closure::<dyn FnMut()>::new(move || {
        refit_terminal_canvas(canvas_ref, &grid, &conn);
    });
    let Ok(observer) = ResizeObserver::new(on_resize.as_ref().unchecked_ref()) else {
        return;
    };
    let size_watch = StoredValue::new_local((observer, on_resize));
    canvas_ref.on_load(move |canvas| {
        size_watch.with_value(|(observer, _)| observer.observe(&canvas));
    });
    on_cleanup(move || size_watch.with_value(|(observer, _)| observer.disconnect()));
}

enum ServerMessageOutcome {
    FrameUpdated { lines_changed: bool },
    HistoryFilled { should_continue: bool },
    Exited,
    Closed,
    Ignored,
}

struct PreviousGridFrame {
    cols: u16,
    rows: u16,
    alt: bool,
    history_base: u64,
    history_size: u64,
    viewport_top: u64,
}

impl PreviousGridFrame {
    fn capture(state: &TermGridState) -> Self {
        Self {
            cols: state.cols,
            rows: state.rows,
            alt: state.modes.alt_screen(),
            history_base: state.history_base,
            history_size: state.history_size,
            viewport_top: state.viewport_top(),
        }
    }
}

fn sync_selection_after_frame(
    state: &mut TermGridState,
    previous: &PreviousGridFrame,
    is_snapshot: bool,
    changed_rows: &[u16],
) {
    let new_cols = state.cols;
    let new_rows = state.rows;
    let new_alt = state.modes.alt_screen();
    let new_history_base = state.history_base;
    let new_display_offset = state.display_offset;
    let new_viewport_top = state.viewport_top();
    let pointer_cell = state.links.pointer_cell;
    reconcile_selection_after_frame(
        &mut state.selection,
        &mut state.selection_cache,
        &FrameSelectionTransition {
            old_cols: previous.cols,
            old_rows: previous.rows,
            old_alt: previous.alt,
            old_history_base: previous.history_base,
            old_history_size: previous.history_size,
            old_viewport_top: previous.viewport_top,
            new_cols,
            new_rows,
            new_alt,
            new_history_base,
            new_display_offset,
            new_viewport_top,
            pointer_cell,
            is_snapshot,
            lines: &state.lines,
            changed_rows,
        },
    );
    state
        .canvas_cursor
        .publish_selection_dragging(state.selection.is_some_and(|sel| sel.dragging));
}

fn apply_server_message(
    grid: &Rc<RefCell<TermGridState>>,
    message: TermServerMessage,
    ui: TermUiSignals,
) -> ServerMessageOutcome {
    let mut state = grid.borrow_mut();
    match message {
        TermServerMessage::Snapshot {
            cols,
            rows,
            display_offset,
            history_size,
            history_base,
            cursor,
            modes,
            lines,
            ..
        } => {
            let Some(header) = FrameHeader::from_wire(
                cols,
                rows,
                display_offset,
                history_size,
                history_base,
                cursor,
                modes,
            ) else {
                return ServerMessageOutcome::Ignored;
            };
            apply_snapshot_frame(&mut state, ui, header, lines);
            ServerMessageOutcome::FrameUpdated {
                lines_changed: true,
            }
        }
        TermServerMessage::Update {
            cols,
            rows,
            display_offset,
            history_size,
            history_base,
            cursor,
            modes,
            rows_changed,
            ..
        } => {
            let Some(header) = FrameHeader::from_wire(
                cols,
                rows,
                display_offset,
                history_size,
                history_base,
                cursor,
                modes,
            ) else {
                return ServerMessageOutcome::Ignored;
            };
            let lines_changed = apply_update_frame(&mut state, ui, header, rows_changed);
            ServerMessageOutcome::FrameUpdated { lines_changed }
        }
        TermServerMessage::HistoryLines {
            start_line,
            lines,
            has_more,
            unavailable,
            ..
        } => {
            let selection = state.selection;
            let alt_screen = state.modes.alt_screen();
            let current_history_base = state.history_base;
            let should_continue = apply_history_lines(
                selection,
                alt_screen,
                current_history_base,
                &mut state.selection_cache,
                HistoryLinesReply {
                    start_line,
                    lines,
                    has_more,
                    unavailable,
                },
            );
            ServerMessageOutcome::HistoryFilled { should_continue }
        }
        TermServerMessage::Exited { code } => {
            state.lifecycle.mark_exited(code);
            ui.exited_code.set(Some(code));
            ServerMessageOutcome::Exited
        }
        TermServerMessage::Closed => {
            state.lifecycle.mark_closed();
            ServerMessageOutcome::Closed
        }
        TermServerMessage::ClipboardRequest { .. }
        | TermServerMessage::ClipboardCopy { .. }
        | TermServerMessage::Unknown => ServerMessageOutcome::Ignored,
    }
}

#[derive(Clone, Copy)]
struct FrameHeader {
    cols: u16,
    rows: u16,
    display_offset: u64,
    history_size: u64,
    history_base: u64,
    cursor: TermCursor,
    modes: TermModes,
}

impl FrameHeader {
    fn from_wire(
        cols: u16,
        rows: u16,
        display_offset: usize,
        history_size: usize,
        history_base: u64,
        cursor: TermCursor,
        modes: TermModes,
    ) -> Option<Self> {
        Some(Self {
            cols,
            rows,
            display_offset: u64::try_from(display_offset).ok()?,
            history_size: u64::try_from(history_size).ok()?,
            history_base,
            cursor,
            modes,
        })
    }
}

fn apply_frame_header(state: &mut TermGridState, header: FrameHeader) {
    state.cols = header.cols;
    state.rows = header.rows;
    state.display_offset = header.display_offset;
    state.history_size = header.history_size;
    state.history_base = header.history_base;
    state.cursor = header.cursor;
    state.set_modes(header.modes);
}

fn apply_snapshot_frame(
    state: &mut TermGridState,
    ui: TermUiSignals,
    header: FrameHeader,
    lines: Vec<TermRow>,
) {
    let previous = PreviousGridFrame::capture(state);
    touch_selection::release(state);
    if !ui.link_context_menu.is_disposed() {
        ui.link_context_menu.set(None);
    }
    apply_frame_header(state, header);
    state.lines = lines;
    sync_selection_after_frame(state, &previous, true, &[]);
    state.links.last_hover_cell = None;
    state.path_checks.invalidate_missing();
    state.path_checks.clear_pending_tap_open();
    if let HoverUpdate::Changed(updated) = compute_next_hovered_link(state) {
        apply_hovered_link_update(state, ui.hovered_url, updated);
    }
}

fn apply_update_frame(
    state: &mut TermGridState,
    ui: TermUiSignals,
    header: FrameHeader,
    rows_changed: Vec<TermRow>,
) -> bool {
    let previous = PreviousGridFrame::capture(state);
    let viewport_moved = (previous.cols, previous.rows, state.display_offset)
        != (header.cols, header.rows, header.display_offset);
    let content_changed = viewport_moved || !rows_changed.is_empty();
    if viewport_moved {
        touch_selection::release(state);
        if !ui.link_context_menu.is_disposed() {
            ui.link_context_menu.set(None);
        }
        state.path_checks.clear_pending_tap_open();
    }
    let rows = header.rows;
    apply_frame_header(state, header);
    let changed_rows = apply_update_rows(&mut state.lines, rows, rows_changed);
    sync_selection_after_frame(state, &previous, false, &changed_rows);
    if content_changed {
        state.links.last_hover_cell = None;
        state.path_checks.invalidate_missing();
        if let HoverUpdate::Changed(updated) = compute_next_hovered_link(state) {
            apply_hovered_link_update(state, ui.hovered_url, updated);
        }
    }
    content_changed
}

fn apply_update_rows(lines: &mut Vec<TermRow>, rows: u16, rows_changed: Vec<TermRow>) -> Vec<u16> {
    let expected = usize::from(rows);
    if lines.len() < expected {
        lines.resize_with(expected, || TermRow {
            row: 0,
            wrapped: false,
            spans: Vec::new(),
        });
    } else if lines.len() > expected {
        lines.truncate(expected);
    }
    let mut changed_rows = Vec::with_capacity(rows_changed.len());
    for changed in rows_changed {
        let row_idx = changed.row;
        let idx = usize::from(row_idx);
        if let Some(slot) = lines.get_mut(idx) {
            *slot = changed;
            changed_rows.push(row_idx);
        }
    }
    changed_rows
}

enum HoverUpdate {
    Unchanged,
    Changed(Option<LinkHit>),
}

fn compute_next_hovered_link(state: &TermGridState) -> HoverUpdate {
    let Some(pos) = state.links.pointer_cell.or_else(|| {
        state
            .links
            .hovered
            .as_ref()
            .and_then(|hit| hit.segments.first())
            .map(|first| CellPos {
                row: first.row,
                col: first.col_start,
            })
    }) else {
        return HoverUpdate::Unchanged;
    };
    let updated =
        if state.selection.is_some_and(|sel| sel.dragging) || state.canvas_cursor.shift_held() {
            None
        } else {
            find_interactive_link_at(state, pos)
        };
    if state.links.hovered == updated {
        HoverUpdate::Unchanged
    } else {
        HoverUpdate::Changed(updated)
    }
}

fn apply_hovered_link_update(
    state: &mut TermGridState,
    set_hovered_url: WriteSignal<Option<String>>,
    updated: Option<LinkHit>,
) {
    if set_hovered_url
        .try_set(updated.as_ref().map(|item| item.target.display_label()))
        .is_none()
    {
        state.links.hovered = updated;
    }
}

fn fit_canvas_and_measure(
    canvas: &HtmlCanvasElement,
    grid: &Rc<RefCell<TermGridState>>,
) -> (u16, u16) {
    let rect = canvas.get_bounding_client_rect();
    let css_w = rect.width().max(320.0);
    let css_h = rect.height().max(180.0);
    let dpr = web_sys::window().map_or(1.0, |window| window.device_pixel_ratio().max(1.0));

    let phys_w = float_to_u32((css_w * dpr).round()).max(1);
    let phys_h = float_to_u32((css_h * dpr).round()).max(1);
    if canvas.width() != phys_w {
        canvas.set_width(phys_w);
    }
    if canvas.height() != phys_h {
        canvas.set_height(phys_h);
    }

    let cell_w = get_ctx(canvas)
        .and_then(|ctx| {
            ctx.set_font(&format!("400 {FONT_SIZE_PT} {FONT_FAMILY}"));
            ctx.measure_text("MMMMMMMMMM").ok()
        })
        .map_or(FALLBACK_CELL_WIDTH_PX, |metrics| {
            let measured = metrics.width() / 10.0;
            if measured.is_finite() && measured > 2.0 {
                measured
            } else {
                FALLBACK_CELL_WIDTH_PX
            }
        });

    grid.borrow_mut().cell_width = cell_w;

    let cols = float_to_u16((css_w / cell_w).floor()).clamp(20, 400);
    let rows = float_to_u16((css_h / CELL_HEIGHT_PX).floor()).clamp(6, 160);
    (cols, rows)
}

fn paint_canvas(canvas: &HtmlCanvasElement, state: &TermGridState) {
    let Some(ctx) = get_ctx(canvas) else {
        return;
    };
    let rect = canvas.get_bounding_client_rect();
    let css_w = rect.width().max(1.0);
    let css_h = rect.height().max(1.0);
    let dpr = web_sys::window().map_or(1.0, |window| window.device_pixel_ratio().max(1.0));

    let phys_w = float_to_u32((css_w * dpr).round()).max(1);
    let phys_h = float_to_u32((css_h * dpr).round()).max(1);
    if canvas.width() != phys_w {
        canvas.set_width(phys_w);
    }
    if canvas.height() != phys_h {
        canvas.set_height(phys_h);
    }

    let _reset = ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0);
    let palette = if state.dark {
        &DARK_PALETTE
    } else {
        &LIGHT_PALETTE
    };

    ctx.set_fill_style_str(palette.bg);
    ctx.fill_rect(0.0, 0.0, css_w, css_h);

    let cell_w = state.cell_width;
    let fonts = FontSet::new();

    for row in &state.lines {
        let y = f64::from(row.row) * CELL_HEIGHT_PX;
        if y > css_h {
            break;
        }
        for span in &row.spans {
            paint_span(&ctx, span, y, cell_w, palette, &fonts);
        }
    }

    if let Some(link) = &state.links.hovered {
        paint_link_hover(&ctx, link, &state.lines, cell_w, palette);
    }

    if let Some(sel) = state.selection.filter(|item| item.has_range()) {
        paint_selection(
            &ctx,
            sel,
            state.viewport_top(),
            state.rows,
            state.cols,
            cell_w,
            state.dark,
        );
    }

    if state.cursor.visible && state.lifecycle.should_reconnect() {
        paint_cursor(&ctx, state.cursor, cell_w, palette.cursor, state.focused);
    }

    touch_selection::publish_layout(state);
}

fn paint_link_hover(
    ctx: &CanvasRenderingContext2d,
    link: &LinkHit,
    lines: &[TermRow],
    cell_w: f64,
    palette: &Palette,
) {
    match link.style {
        LinkStyle::Explicit => {
            ctx.set_fill_style_str(palette.ansi[4]);
            for seg in &link.segments {
                let x = f64::from(seg.col_start) * cell_w;
                let y = f64::from(seg.row) * CELL_HEIGHT_PX + BASELINE_OFFSET_PX + 2.0;
                let width = f64::from(seg.col_end.saturating_sub(seg.col_start) + 1) * cell_w;
                ctx.fill_rect(x, y, width, 1.5);
            }
        }
        LinkStyle::PlainPath => {
            let dash = js_sys::Array::of2(&JsValue::from_f64(1.0), &JsValue::from_f64(2.0));
            ctx.save();
            ctx.set_line_width(1.0);
            ctx.set_global_alpha(0.75);
            if let Err(cause) = ctx.set_line_dash(&dash) {
                warn_terminal_failure("setting path hover underline dash", &cause);
            }
            for seg in &link.segments {
                let color = resolve_cell_fg_color(lines, seg.row, seg.col_start, palette);
                ctx.set_stroke_style_str(&color);
                let x = f64::from(seg.col_start) * cell_w;
                let y =
                    (f64::from(seg.row) * CELL_HEIGHT_PX + BASELINE_OFFSET_PX + 2.0).floor() + 0.5;
                let width = f64::from(seg.col_end.saturating_sub(seg.col_start) + 1) * cell_w;
                ctx.begin_path();
                ctx.move_to(x, y);
                ctx.line_to(x + width, y);
                ctx.stroke();
            }
            ctx.restore();
        }
    }
}

fn resolve_cell_fg_color(lines: &[TermRow], row: u16, col: u16, palette: &Palette) -> String {
    let Some(line) = lines.get(usize::from(row)) else {
        return palette.fg.to_owned();
    };
    for span in &line.spans {
        if col >= span.col && col < links::span_end_col(span) {
            return span_ink_color(span, palette);
        }
    }
    palette.fg.to_owned()
}

fn span_ink_color(span: &TermSpan, palette: &Palette) -> String {
    let is_inverse = (span.flags & SPAN_INVERSE) != 0;
    let is_bold = (span.flags & SPAN_BOLD) != 0;
    let ink = if is_inverse { span.bg } else { span.fg };
    resolve_color(ink, palette, is_bold)
}

fn paint_span(
    ctx: &CanvasRenderingContext2d,
    span: &TermSpan,
    y: f64,
    cell_w: f64,
    palette: &Palette,
    fonts: &FontSet,
) {
    let x = f64::from(span.col) * cell_w;
    let is_wide = (span.flags & SPAN_WIDE) != 0;
    let char_count = u32::try_from(span.text.chars().count()).unwrap_or(1).max(1);
    let cells = if is_wide { 2 } else { char_count };
    let width = f64::from(cells) * cell_w;

    let is_bold = (span.flags & SPAN_BOLD) != 0;
    let is_italic = (span.flags & SPAN_ITALIC) != 0;
    let is_inverse = (span.flags & SPAN_INVERSE) != 0;
    let is_dim = (span.flags & SPAN_DIM) != 0;

    let fill_color = if is_inverse { span.fg } else { span.bg };
    let bg_color = resolve_color(fill_color, palette, false);
    if is_inverse || fill_color != TermColor::DefaultBg {
        ctx.set_fill_style_str(&bg_color);
        ctx.fill_rect(x, y, width, CELL_HEIGHT_PX);
    }

    let fg_color = span_ink_color(span, palette);
    ctx.set_font(match (is_bold, is_italic) {
        (true, true) => &fonts.bold_italic,
        (true, false) => &fonts.bold,
        (false, true) => &fonts.italic,
        (false, false) => &fonts.regular,
    });
    if is_dim {
        ctx.set_global_alpha(0.62);
    }
    ctx.set_fill_style_str(&fg_color);
    let _drawn = ctx.fill_text(&span.text, x, y + BASELINE_OFFSET_PX);

    if (span.flags & SPAN_UNDERLINE) != 0 {
        ctx.fill_rect(x, y + BASELINE_OFFSET_PX + 2.0, width, 1.0);
    }
    if (span.flags & SPAN_STRIKE) != 0 {
        ctx.fill_rect(x, y + (CELL_HEIGHT_PX * 0.5), width, 1.0);
    }
    if is_dim {
        ctx.set_global_alpha(1.0);
    }
}

fn paint_cursor(
    ctx: &CanvasRenderingContext2d,
    cursor: TermCursor,
    cell_w: f64,
    color: &str,
    focused: bool,
) {
    let x = f64::from(cursor.col) * cell_w;
    let y = f64::from(cursor.row) * CELL_HEIGHT_PX;
    ctx.set_fill_style_str(color);
    ctx.set_stroke_style_str(color);

    match cursor.shape {
        CursorShapeWire::Beam => {
            ctx.fill_rect(x, y + 1.0, 2.0, CELL_HEIGHT_PX - 2.0);
        }
        CursorShapeWire::Underline => {
            ctx.fill_rect(x, y + CELL_HEIGHT_PX - 2.0, cell_w, 2.0);
        }
        CursorShapeWire::Hollow => {
            ctx.set_line_width(1.0);
            ctx.stroke_rect(x + 0.5, y + 0.5, cell_w - 1.0, CELL_HEIGHT_PX - 1.0);
        }
        CursorShapeWire::Block | CursorShapeWire::Unknown => {
            if focused {
                ctx.set_global_alpha(0.75);
                ctx.fill_rect(x, y, cell_w, CELL_HEIGHT_PX);
                ctx.set_global_alpha(1.0);
            } else {
                ctx.set_line_width(1.0);
                ctx.stroke_rect(x + 0.5, y + 0.5, cell_w - 1.0, CELL_HEIGHT_PX - 1.0);
            }
        }
        CursorShapeWire::Hidden => {}
    }
}

fn resolve_color(color: TermColor, palette: &Palette, bright_bold: bool) -> String {
    match color {
        TermColor::DefaultFg => palette.fg.to_owned(),
        TermColor::DefaultBg => palette.bg.to_owned(),
        TermColor::Indexed { i } => {
            let idx = if bright_bold && i < 8 { i + 8 } else { i };
            if let Some(hex) = palette.ansi.get(usize::from(idx)) {
                (*hex).to_owned()
            } else if idx < 232 {
                let offset = idx - 16;
                let r = xterm_cube_channel(offset / 36);
                let g = xterm_cube_channel((offset / 6) % 6);
                let b = xterm_cube_channel(offset % 6);
                format!("rgb({r},{g},{b})")
            } else {
                let gray = 8_u8.saturating_add((idx - 232).saturating_mul(10));
                format!("rgb({gray},{gray},{gray})")
            }
        }
        TermColor::Rgb { r, g, b } => format!("rgb({r},{g},{b})"),
    }
}

const fn xterm_cube_channel(step: u8) -> u8 {
    match step {
        0 => 0,
        1 => 95,
        2 => 135,
        3 => 175,
        4 => 215,
        _ => 255,
    }
}

fn encode_key_event(
    event: &KeyboardEvent,
    modes: TermModes,
    latched: ModifierFlags,
) -> Option<String> {
    if event.meta_key() {
        return None;
    }
    let key = event.key();
    let ctrl = event.ctrl_key() || latched.ctrl;
    let alt = event.alt_key() || latched.alt;
    let shift = event.shift_key();

    // Let browser handle Ctrl+Shift+C / Ctrl+Shift+V copy/paste.
    if ctrl && shift && matches!(key.as_str(), "C" | "c" | "V" | "v") {
        return None;
    }

    let xterm_mod = 1_u8 + u8::from(shift) + (u8::from(alt) << 1) + (u8::from(ctrl) << 2);

    if let Some(special) = encode_special_key(key.as_str(), xterm_mod, shift, ctrl, alt, modes) {
        return Some(special);
    }

    let mut chars = key.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let base = if ctrl {
        String::from(ctrl_char_code(first)?)
    } else {
        key
    };

    if alt {
        Some(format!("\x1b{base}"))
    } else {
        Some(base)
    }
}

fn encode_special_key(
    key: &str,
    xterm_mod: u8,
    shift: bool,
    ctrl: bool,
    alt: bool,
    modes: TermModes,
) -> Option<String> {
    let seq = match key {
        "Enter" => {
            if shift && !ctrl && !alt {
                String::from("\x1b[13;2u")
            } else if alt {
                String::from("\x1b\r")
            } else {
                String::from("\r")
            }
        }
        "Backspace" => {
            if alt {
                String::from("\x1b\x7f")
            } else {
                String::from("\x7f")
            }
        }
        "Tab" => {
            if shift {
                String::from("\x1b[Z")
            } else if alt {
                String::from("\x1b\t")
            } else {
                String::from("\t")
            }
        }
        "Escape" => String::from("\x1b"),
        "ArrowUp" => modified_cursor_key('A', xterm_mod, modes.app_cursor()),
        "ArrowDown" => modified_cursor_key('B', xterm_mod, modes.app_cursor()),
        "ArrowRight" => modified_cursor_key('C', xterm_mod, modes.app_cursor()),
        "ArrowLeft" => modified_cursor_key('D', xterm_mod, modes.app_cursor()),
        "Home" => modified_cursor_key('H', xterm_mod, modes.app_cursor()),
        "End" => modified_cursor_key('F', xterm_mod, modes.app_cursor()),
        "Insert" => modified_tilde_key(2, xterm_mod),
        "Delete" => modified_tilde_key(3, xterm_mod),
        "PageUp" => modified_tilde_key(5, xterm_mod),
        "PageDown" => modified_tilde_key(6, xterm_mod),
        "F1" => modified_ss3_key('P', xterm_mod),
        "F2" => modified_ss3_key('Q', xterm_mod),
        "F3" => modified_ss3_key('R', xterm_mod),
        "F4" => modified_ss3_key('S', xterm_mod),
        "F5" => modified_tilde_key(15, xterm_mod),
        "F6" => modified_tilde_key(17, xterm_mod),
        "F7" => modified_tilde_key(18, xterm_mod),
        "F8" => modified_tilde_key(19, xterm_mod),
        "F9" => modified_tilde_key(20, xterm_mod),
        "F10" => modified_tilde_key(21, xterm_mod),
        "F11" => modified_tilde_key(23, xterm_mod),
        "F12" => modified_tilde_key(24, xterm_mod),
        _ => return None,
    };
    Some(seq)
}

fn modified_cursor_key(code: char, xterm_mod: u8, app_cursor: bool) -> String {
    if xterm_mod > 1 {
        format!("\x1b[1;{xterm_mod}{code}")
    } else {
        arrow_seq(code, app_cursor)
    }
}

fn modified_ss3_key(code: char, xterm_mod: u8) -> String {
    if xterm_mod > 1 {
        format!("\x1b[1;{xterm_mod}{code}")
    } else {
        format!("\x1bO{code}")
    }
}

fn modified_tilde_key(num: u8, xterm_mod: u8) -> String {
    if xterm_mod > 1 {
        format!("\x1b[{num};{xterm_mod}~")
    } else {
        format!("\x1b[{num}~")
    }
}

fn arrow_seq(code: char, app_cursor: bool) -> String {
    if app_cursor {
        format!("\x1bO{code}")
    } else {
        format!("\x1b[{code}")
    }
}

fn ctrl_char_code(ch: char) -> Option<char> {
    let upper = ch.to_ascii_uppercase();
    match upper {
        '@' | ' ' => Some('\x00'),
        'A'..='Z' => {
            let byte = (upper as u8).checked_sub(b'@')?;
            Some(char::from(byte))
        }
        '[' => Some('\x1b'),
        '\\' => Some('\x1c'),
        ']' => Some('\x1d'),
        '^' => Some('\x1e'),
        '_' => Some('\x1f'),
        _ => None,
    }
}

fn terminal_ws_url(window: &Window, tab_id: &str) -> Option<String> {
    let location = window.location();
    let protocol = location.protocol().ok()?;
    let host = location.host().ok()?;
    let scheme = if protocol == "https:" { "wss" } else { "ws" };
    let encoded = js_sys::encode_uri_component(tab_id)
        .as_string()
        .unwrap_or_else(|| tab_id.to_owned());
    Some(format!("{scheme}://{host}/ws/terminal/{encoded}"))
}

fn is_dark_theme(mode: ThemeMode) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => web_sys::window()
            .and_then(|window| {
                window
                    .match_media("(prefers-color-scheme: light)")
                    .ok()
                    .flatten()
            })
            .is_none_or(|mql| !mql.matches()),
    }
}

fn get_ctx(canvas: &HtmlCanvasElement) -> Option<CanvasRenderingContext2d> {
    canvas
        .get_context("2d")
        .ok()
        .flatten()
        .and_then(|obj| obj.dyn_into::<CanvasRenderingContext2d>().ok())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use beamshift_contracts::TermServerMessage;
    use leptos::prelude::*;

    use super::{
        CanvasCursorState, CellPos, LinkContextMenuState, ServerMessageOutcome, TermGridState,
        TermReconnectState, TermUiSignals, TouchSelectionLayout, apply_server_message,
        is_terminal_font_family, point_inside_rect, request_term_resync,
        update_pointer_cell_after_mouse_up,
    };

    #[test]
    fn terminal_font_family_matching_ignores_quotes_and_rejects_ui_fonts() {
        assert!(is_terminal_font_family("IosevkaTerm Nerd Font Mono"));
        assert!(is_terminal_font_family("\"IosevkaTerm Nerd Font Mono\""));
        assert!(is_terminal_font_family(" 'IosevkaTerm Nerd Font Mono' "));
        assert!(is_terminal_font_family("iosevkaterm nerd font mono"));
        assert!(!is_terminal_font_family("Mona Sans"));
        assert!(!is_terminal_font_family("\"Figtree\""));
        assert!(!is_terminal_font_family(""));
    }

    #[test]
    fn off_canvas_mouseup_clears_pointer_cell_and_on_canvas_updates_it() {
        assert!(point_inside_rect(50.0, 50.0, 10.0, 20.0, 100.0, 200.0));
        assert!(!point_inside_rect(9.0, 50.0, 10.0, 20.0, 100.0, 200.0));
        assert!(!point_inside_rect(50.0, 201.0, 10.0, 20.0, 100.0, 200.0));

        let mut pointer_cell = Some(CellPos { row: 3, col: 4 });
        update_pointer_cell_after_mouse_up(
            &mut pointer_cell,
            CellPos { row: 0, col: 0 },
            false,
            true,
        );
        assert_eq!(pointer_cell, None);

        update_pointer_cell_after_mouse_up(
            &mut pointer_cell,
            CellPos { row: 2, col: 7 },
            true,
            true,
        );
        assert_eq!(pointer_cell, Some(CellPos { row: 2, col: 7 }));

        update_pointer_cell_after_mouse_up(
            &mut pointer_cell,
            CellPos { row: 5, col: 1 },
            true,
            false,
        );
        assert_eq!(pointer_cell, Some(CellPos { row: 2, col: 7 }));
    }

    #[test]
    fn closed_server_message_stops_reconnect_retries_until_tab_switch() {
        let owner = Owner::new();
        owner.with(|| {
            let touch_layout = RwSignal::new(Option::<TouchSelectionLayout>::None);
            let grid = Rc::new(RefCell::new(TermGridState::new(
                touch_layout,
                CanvasCursorState::new(),
            )));
            let (exited_code, set_exited_code) = signal(Option::<i32>::None);
            let (_hovered_url, set_hovered_url) = signal(Option::<String>::None);
            let (retry_rev, set_retry_rev) = signal(0_u64);
            let link_context_menu = RwSignal::new(Option::<LinkContextMenuState>::None);
            let ui = TermUiSignals {
                exited_code: set_exited_code,
                hovered_url: set_hovered_url,
                retry_rev: set_retry_rev,
                link_context_menu,
                on_toast: Callback::new(|_: (String, bool)| {}),
                on_tab_closed: Callback::new(|_: String| {}),
                on_tab_handshake_failed: Callback::new(|()| {}),
            };
            let reconnect = TermReconnectState::new_shared(None, Rc::clone(&grid), set_retry_rev);

            assert!(grid.borrow().lifecycle.should_reconnect());
            request_term_resync(&reconnect, &grid, set_retry_rev);
            assert_eq!(retry_rev.get_untracked(), 1);

            let outcome = apply_server_message(&grid, TermServerMessage::Closed, ui);
            assert!(matches!(outcome, ServerMessageOutcome::Closed));
            assert!(!grid.borrow().lifecycle.should_reconnect());
            assert_eq!(exited_code.get_untracked(), None);

            request_term_resync(&reconnect, &grid, set_retry_rev);
            assert_eq!(retry_rev.get_untracked(), 1);

            grid.borrow_mut().lifecycle.reset_for_new_tab();
            assert!(grid.borrow().lifecycle.should_reconnect());
            request_term_resync(&reconnect, &grid, set_retry_rev);
            assert_eq!(retry_rev.get_untracked(), 2);
        });
    }
}
