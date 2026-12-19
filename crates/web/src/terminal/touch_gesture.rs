// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::mem;
use std::rc::Rc;

use js_sys::Reflect;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Event, HtmlCanvasElement, TouchEvent};

use crate::timer::BrowserTimer;

use super::path_cache::{PathScanScheduler, probe_touch_selection_at_cell};
use super::{
    AttachedEventListener, CellPos, LiveTermConn, PasteCtx, TermGridState, client_point_to_cell,
    float_to_u32, inspect_interactive_link_at, link_hit_bounds, paint_canvas, send_scroll_steps,
    touch_selection, warn_terminal_failure, word_cells_at,
};

const TOUCH_PIXELS_PER_STEP: f64 = 20.0;
const TOUCH_SCROLL_SLOP_PX: f64 = 8.0;
const MAX_TOUCH_SCROLL_STEPS: u32 = 5;
// Product choice: close to the Android long-press timeout, so holding text feels native.
const LONG_PRESS_MS: i32 = 450;
// Product choice: a short tick that confirms the long-press without buzzing.
const LONG_PRESS_HAPTIC_MS: u32 = 15;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum TouchPhase {
    #[default]
    Idle,
    Pressing {
        start_x: f64,
        start_y: f64,
        last_y: f64,
        moved: bool,
    },
    Scrolling {
        last_y: f64,
        accum_y: f64,
    },
    Selecting {
        word_start: CellPos,
        word_end: CellPos,
    },
    MultiTouch,
}

impl TouchPhase {
    const fn suppresses_compat_mouse(self) -> bool {
        matches!(
            self,
            Self::Pressing { moved: true, .. }
                | Self::Scrolling { .. }
                | Self::Selecting { .. }
                | Self::MultiTouch
        )
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct TouchGestureState {
    phase: TouchPhase,
    suppress_compat_mouse: bool,
}

impl TouchGestureState {
    pub(super) const fn is_tracking(&self) -> bool {
        !matches!(self.phase, TouchPhase::Idle)
    }

    pub(super) const fn clear_compat_suppression(&mut self) {
        self.suppress_compat_mouse = false;
    }

    pub(super) const fn is_suppressing_compat_mouse(&self) -> bool {
        self.suppress_compat_mouse
    }

    pub(super) fn take_compat_suppression(&mut self) -> bool {
        mem::replace(&mut self.suppress_compat_mouse, false)
    }

    pub(super) const fn update_selecting_bounds(&mut self, word_start: CellPos, word_end: CellPos) {
        if matches!(self.phase, TouchPhase::Selecting { .. }) {
            self.phase = TouchPhase::Selecting {
                word_start,
                word_end,
            };
        }
    }
}

type TouchHandler = fn(&TouchGesture, &TouchEvent);

#[derive(Clone)]
struct TouchGesture {
    canvas: HtmlCanvasElement,
    paste_ctx: PasteCtx,
    grid: Rc<RefCell<TermGridState>>,
    conn: Rc<RefCell<Option<LiveTermConn>>>,
    long_press: Rc<RefCell<LongPressTimer>>,
}

struct LongPressTimer {
    point: Option<(f64, f64)>,
    timer: Option<BrowserTimer>,
}

impl LongPressTimer {
    fn new_shared(
        canvas: &HtmlCanvasElement,
        grid: &Rc<RefCell<TermGridState>>,
        path_scanner: &Rc<RefCell<PathScanScheduler>>,
    ) -> Rc<RefCell<Self>> {
        let window = web_sys::window();
        let canvas = canvas.clone();
        let grid = Rc::clone(grid);
        let path_scanner = Rc::clone(path_scanner);
        Rc::new_cyclic(|long_press| {
            RefCell::new(Self {
                point: None,
                timer: window.as_ref().map(|window| {
                    BrowserTimer::new(
                        window,
                        long_press,
                        |long_press: &mut Self| long_press.timer.as_mut(),
                        move |long_press| {
                            let point = long_press.borrow_mut().point.take();
                            if let Some((x, y)) = point {
                                select_word_under_press(&canvas, &grid, &path_scanner, x, y);
                            }
                        },
                    )
                }),
            })
        })
    }

    fn arm(&mut self, x: f64, y: f64) -> Result<(), JsValue> {
        let Some(timer) = self.timer.as_mut() else {
            return Ok(());
        };
        self.point = Some((x, y));
        timer.arm(LONG_PRESS_MS)
    }

    fn cancel(&mut self) {
        self.point = None;
        if let Some(timer) = self.timer.as_mut() {
            timer.cancel();
        }
    }
}

pub(super) fn install_touch_gesture_listeners(
    paste_ctx: PasteCtx,
    grid: Rc<RefCell<TermGridState>>,
    conn: Rc<RefCell<Option<LiveTermConn>>>,
    path_scanner: Rc<RefCell<PathScanScheduler>>,
) {
    paste_ctx.canvas_ref.on_load(move |canvas| {
        let long_press = LongPressTimer::new_shared(&canvas, &grid, &path_scanner);
        let gesture = TouchGesture {
            canvas,
            paste_ctx,
            grid,
            conn,
            long_press,
        };
        let listeners = StoredValue::new_local(gesture.attach_listeners());
        on_cleanup(move || listeners.dispose());
    });
}

impl TouchGesture {
    fn attach_listeners(&self) -> Vec<AttachedEventListener> {
        let handlers: [(&'static str, TouchHandler); 4] = [
            ("touchstart", Self::begin),
            ("touchmove", Self::track),
            ("touchend", Self::finish),
            ("touchcancel", Self::abort),
        ];
        handlers
            .into_iter()
            .filter_map(|(event_name, handler)| {
                let gesture = self.clone();
                let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
                    if let Some(touch_event) = event.dyn_ref::<TouchEvent>() {
                        handler(&gesture, touch_event);
                    }
                }));
                AttachedEventListener::attach_non_passive(
                    self.canvas.clone().into(),
                    event_name,
                    &callback,
                )
            })
            .collect()
    }

    fn begin(&self, event: &TouchEvent) {
        self.cancel_long_press();
        let mut state = self.grid.borrow_mut();
        state.path_checks.clear_pending_tap_open();
        state.touch.clear_compat_suppression();
        let Some((x, y)) = single_touch_point(event) else {
            state.touch.phase = TouchPhase::MultiTouch;
            return;
        };
        state.touch.phase = TouchPhase::Pressing {
            start_x: x,
            start_y: y,
            last_y: y,
            moved: false,
        };
        drop(state);
        self.arm_long_press(x, y);
    }

    fn track(&self, event: &TouchEvent) {
        let Some((x, y)) = single_touch_point(event) else {
            self.cancel_long_press();
            self.grid.borrow_mut().touch.phase = TouchPhase::MultiTouch;
            return;
        };
        let phase = self.grid.borrow().touch.phase;
        match phase {
            TouchPhase::Idle | TouchPhase::MultiTouch => {}
            TouchPhase::Pressing {
                start_x,
                start_y,
                last_y,
                moved,
            } => {
                if (y - start_y).abs() >= TOUCH_SCROLL_SLOP_PX {
                    self.start_scrolling(event, (x, y), last_y);
                    return;
                }
                let next_moved = moved || (x - start_x).hypot(y - start_y) >= TOUCH_SCROLL_SLOP_PX;
                if next_moved && !moved {
                    self.cancel_long_press();
                }
                self.grid.borrow_mut().touch.phase = TouchPhase::Pressing {
                    start_x,
                    start_y,
                    last_y: y,
                    moved: next_moved,
                };
            }
            TouchPhase::Scrolling { last_y, accum_y } => {
                self.scroll(event, (x, y), last_y, accum_y);
            }
            TouchPhase::Selecting {
                word_start,
                word_end,
            } => {
                event.prevent_default();
                self.extend_selection((x, y), word_start, word_end);
            }
        }
    }

    fn finish(&self, event: &TouchEvent) {
        self.cancel_long_press();
        let phase = self.take_phase_of_lifted_touch(event);
        let consumed = phase.suppresses_compat_mouse()
            || (matches!(phase, TouchPhase::Pressing { moved: false, .. })
                && touch_selection::dismiss_highlight(&self.canvas, &self.grid));
        self.grid.borrow_mut().touch.suppress_compat_mouse = consumed;
        if consumed && event.cancelable() {
            event.prevent_default();
        }
    }

    fn abort(&self, event: &TouchEvent) {
        self.cancel_long_press();
        let mut state = self.grid.borrow_mut();
        if state.touch.phase.suppresses_compat_mouse() {
            state.touch.suppress_compat_mouse = true;
        }
        state.touch.phase = if event.touches().length() > 0 {
            TouchPhase::MultiTouch
        } else {
            TouchPhase::Idle
        };
    }

    fn take_phase_of_lifted_touch(&self, event: &TouchEvent) -> TouchPhase {
        let mut state = self.grid.borrow_mut();
        let phase = mem::take(&mut state.touch.phase);
        if phase == TouchPhase::MultiTouch && event.touches().length() > 0 {
            state.touch.phase = TouchPhase::MultiTouch;
        }
        phase
    }

    fn cancel_long_press(&self) {
        self.long_press.borrow_mut().cancel();
    }

    fn arm_long_press(&self, x: f64, y: f64) {
        let armed = self.long_press.borrow_mut().arm(x, y);
        if let Err(cause) = armed {
            warn_terminal_failure("scheduling touch long-press", &cause);
        }
    }

    fn start_scrolling(&self, event: &TouchEvent, point: (f64, f64), last_y: f64) {
        self.cancel_long_press();
        touch_selection::discard(&self.canvas, &self.grid);
        self.scroll(event, point, last_y, 0.0);
    }

    fn scroll(&self, event: &TouchEvent, (x, y): (f64, f64), last_y: f64, accum_y: f64) {
        event.prevent_default();
        event.stop_propagation();
        let mut accum_y = accum_y + (y - last_y);
        let raw_steps = float_to_u32((accum_y / TOUCH_PIXELS_PER_STEP).abs().floor());
        let steps = if raw_steps == 0 {
            0
        } else {
            let direction = if accum_y > 0.0 { 1 } else { -1 };
            accum_y -= f64::from(raw_steps) * TOUCH_PIXELS_PER_STEP * f64::from(direction);
            direction * i32::try_from(raw_steps.min(MAX_TOUCH_SCROLL_STEPS)).unwrap_or(1)
        };
        let (modes, cell) = {
            let mut state = self.grid.borrow_mut();
            state.touch.phase = TouchPhase::Scrolling { last_y: y, accum_y };
            (
                state.modes,
                client_point_to_cell(&self.canvas, &state, x, y),
            )
        };
        if steps != 0 {
            send_scroll_steps(modes, steps, cell, 0, false, self.paste_ctx, &self.conn);
        }
    }

    fn extend_selection(&self, (x, y): (f64, f64), word_start: CellPos, word_end: CellPos) {
        let mut state = self.grid.borrow_mut();
        let finger = client_point_to_cell(&self.canvas, &state, x, y);
        if touch_selection::select_range(&mut state, word_start.min(finger), word_end.max(finger)) {
            paint_canvas(&self.canvas, &state);
        }
    }
}

fn select_word_under_press(
    canvas: &HtmlCanvasElement,
    grid: &RefCell<TermGridState>,
    path_scanner: &Rc<RefCell<PathScanScheduler>>,
    x: f64,
    y: f64,
) {
    let pending_probe = {
        let mut state = grid.borrow_mut();
        if !matches!(state.touch.phase, TouchPhase::Pressing { moved: false, .. }) {
            return;
        }
        let cell = client_point_to_cell(canvas, &state, x, y);
        let (hit, candidates) = inspect_interactive_link_at(&state, cell);
        let (word_start, word_end, link_target) = if let Some(hit) = hit
            && let Some((start, end)) = link_hit_bounds(&hit)
        {
            (start, end, Some(hit.target))
        } else {
            let (start, end) = word_cells_at(&state, cell).unwrap_or((cell, cell));
            (start, end, None)
        };
        state.touch.phase = TouchPhase::Selecting {
            word_start,
            word_end,
        };
        let has_link = link_target.is_some();
        let changed = match link_target {
            Some(target) => {
                touch_selection::select_link_range(&mut state, word_start, word_end, target)
            }
            None => touch_selection::select_range(&mut state, word_start, word_end),
        };
        if changed {
            paint_canvas(canvas, &state);
        }
        if !has_link && !candidates.is_empty() {
            state
                .selection
                .map(|selection| (cell, selection, candidates))
        } else {
            None
        }
    };
    if let Some((cell, selection, candidates)) = pending_probe {
        probe_touch_selection_at_cell(path_scanner, cell, selection, candidates);
    }
    pulse_long_press_haptic();
}

fn pulse_long_press_haptic() {
    let Some(navigator) = web_sys::window().map(|window| window.navigator()) else {
        return;
    };
    let supported = Reflect::has(&navigator, &JsValue::from_str("vibrate")).unwrap_or(false);
    if supported && !navigator.vibrate_with_duration(LONG_PRESS_HAPTIC_MS) {
        web_sys::console::debug_1(&JsValue::from_str(
            "terminal: the browser declined the long-press vibration",
        ));
    }
}

fn single_touch_point(event: &TouchEvent) -> Option<(f64, f64)> {
    let touches = event.touches();
    if touches.length() != 1 {
        return None;
    }
    let touch = touches.get(0)?;
    Some((f64::from(touch.client_x()), f64::from(touch.client_y())))
}
