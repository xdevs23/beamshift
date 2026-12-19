// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use beamshift_contracts::TermClientMessage;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::Window;

use crate::float_convert::float_to_u32;
use crate::terminal::{CELL_HEIGHT_PX, LiveTermConn, TermGridState, warn_terminal_failure};

pub(in crate::terminal) fn edge_autoscroll_delta(
    client_y: f64,
    rect_top: f64,
    rect_bottom: f64,
    viewport_rows: u16,
    alt_screen: bool,
) -> i32 {
    if alt_screen || !client_y.is_finite() || !rect_top.is_finite() || !rect_bottom.is_finite() {
        return 0;
    }
    if client_y < rect_top {
        edge_scroll_steps(rect_top - client_y, viewport_rows)
    } else if client_y > rect_bottom {
        -edge_scroll_steps(client_y - rect_bottom, viewport_rows)
    } else {
        0
    }
}

fn edge_scroll_steps(overhang_px: f64, viewport_rows: u16) -> i32 {
    let max_steps = i32::from(viewport_rows.max(1));
    let multiples = float_to_u32((overhang_px / CELL_HEIGHT_PX).floor());
    match i32::try_from(multiples)
        .ok()
        .and_then(|count| count.checked_add(1))
    {
        Some(steps) => steps.min(max_steps),
        None => max_steps,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateAction {
    ScheduleRaf,
    CancelRaf,
    Noop,
}

#[derive(Debug, Default)]
pub(super) struct AutoScrollGate {
    delta: i32,
    awaiting_update: bool,
    raf_pending: bool,
}

impl AutoScrollGate {
    pub(super) fn update_delta(&mut self, delta: i32) -> GateAction {
        if delta == 0 {
            return if self.stop() {
                GateAction::CancelRaf
            } else {
                GateAction::Noop
            };
        }
        self.delta = delta;
        if !self.awaiting_update && !self.raf_pending {
            self.raf_pending = true;
            GateAction::ScheduleRaf
        } else {
            GateAction::Noop
        }
    }

    pub(super) const fn delta(&self) -> i32 {
        self.delta
    }

    pub(super) const fn on_raf_fire(&mut self, can_scroll_step: bool) -> Option<i32> {
        self.raf_pending = false;
        if !can_scroll_step || self.delta == 0 || self.awaiting_update {
            return None;
        }
        self.awaiting_update = true;
        Some(self.delta)
    }

    pub(super) fn on_frame_update(&mut self, can_drag: bool, can_step: bool) -> GateAction {
        self.awaiting_update = false;
        if !can_drag || self.delta == 0 {
            return if self.stop() {
                GateAction::CancelRaf
            } else {
                GateAction::Noop
            };
        }
        if !can_step {
            return GateAction::Noop;
        }
        if self.raf_pending {
            GateAction::Noop
        } else {
            self.raf_pending = true;
            GateAction::ScheduleRaf
        }
    }

    pub(super) const fn reset(&mut self) {
        self.delta = 0;
        self.awaiting_update = false;
        self.raf_pending = false;
    }

    pub(super) const fn stop(&mut self) -> bool {
        let had_raf = self.raf_pending;
        self.reset();
        had_raf
    }
}

struct AnimationFrameHandle {
    window: Window,
    callback: Closure<dyn FnMut()>,
    pending_id: Option<i32>,
}

impl AnimationFrameHandle {
    fn new(
        window: &Window,
        owner: &Weak<RefCell<SelectionAutoScroller>>,
        on_frame: fn(&Rc<RefCell<SelectionAutoScroller>>),
    ) -> Self {
        let owner = owner.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            let fired = owner
                .borrow_mut()
                .raf
                .as_mut()
                .and_then(|handle| handle.pending_id.take())
                .is_some();
            if fired {
                on_frame(&owner);
            }
        });
        Self {
            window: window.clone(),
            callback,
            pending_id: None,
        }
    }

    fn schedule(&mut self) -> Result<(), JsValue> {
        self.cancel();
        let id = self
            .window
            .request_animation_frame(self.callback.as_ref().unchecked_ref())?;
        self.pending_id = Some(id);
        Ok(())
    }

    fn cancel(&mut self) {
        if let Some(id) = self.pending_id.take()
            && let Err(cause) = self.window.cancel_animation_frame(id)
        {
            warn_terminal_failure("cancelling selection auto-scroll frame", &cause);
        }
    }
}

impl Drop for AnimationFrameHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(in crate::terminal) struct SelectionAutoScroller {
    alive: bool,
    gate: AutoScrollGate,
    raf: Option<AnimationFrameHandle>,
    grid: Rc<RefCell<TermGridState>>,
    conn: Rc<RefCell<Option<LiveTermConn>>>,
}

impl SelectionAutoScroller {
    pub(in crate::terminal) fn new_shared(
        grid: Rc<RefCell<TermGridState>>,
        conn: Rc<RefCell<Option<LiveTermConn>>>,
    ) -> Rc<RefCell<Self>> {
        let window = web_sys::window();
        Rc::new_cyclic(|scroller| {
            RefCell::new(Self {
                alive: true,
                gate: AutoScrollGate::default(),
                raf: window.as_ref().map(|window| {
                    AnimationFrameHandle::new(window, scroller, tick_selection_autoscroll)
                }),
                grid,
                conn,
            })
        })
    }

    pub(in crate::terminal) fn update_delta(&mut self, delta: i32) {
        if !self.alive {
            self.stop();
            return;
        }
        let action = self.gate.update_delta(delta);
        self.apply_gate_action(action);
    }

    pub(in crate::terminal) fn on_frame_update(&mut self) {
        if !self.alive {
            self.stop();
            return;
        }
        let (can_drag, can_step) = {
            let state = self.grid.borrow();
            let delta = self.gate.delta();
            let socket_open = self
                .conn
                .borrow()
                .as_ref()
                .is_some_and(LiveTermConn::is_open);
            let drag_ok = can_drag_autoscroll(&state) && socket_open;
            let step_ok = drag_ok && can_scroll_in_direction(&state, delta);
            (drag_ok, step_ok)
        };
        let action = self.gate.on_frame_update(can_drag, can_step);
        self.apply_gate_action(action);
    }

    pub(in crate::terminal) fn stop(&mut self) {
        self.gate.reset();
        if let Some(raf) = self.raf.as_mut() {
            raf.cancel();
        }
    }

    pub(in crate::terminal) fn teardown(&mut self) {
        self.alive = false;
        self.stop();
    }

    fn apply_gate_action(&mut self, action: GateAction) {
        match action {
            GateAction::ScheduleRaf => {
                if let Some(raf) = self.raf.as_mut()
                    && let Err(cause) = raf.schedule()
                {
                    self.gate.reset();
                    warn_terminal_failure("scheduling selection edge auto-scroll", &cause);
                }
            }
            GateAction::CancelRaf => {
                if let Some(raf) = self.raf.as_mut() {
                    raf.cancel();
                }
            }
            GateAction::Noop => {}
        }
    }
}

fn can_drag_autoscroll(state: &TermGridState) -> bool {
    !state.modes.alt_screen() && state.selection.is_some_and(|sel| sel.dragging)
}

fn can_scroll_in_direction(state: &TermGridState, delta: i32) -> bool {
    (delta > 0 && state.display_offset < state.history_size)
        || (delta < 0 && state.display_offset > 0)
}

fn tick_selection_autoscroll(scroller: &Rc<RefCell<SelectionAutoScroller>>) {
    let step = {
        let mut guard = scroller.borrow_mut();
        if !guard.alive {
            guard.stop();
            return;
        }
        let delta = guard.gate.delta();
        let can_drag = {
            let state = guard.grid.borrow();
            can_drag_autoscroll(&state)
        };
        let socket_open = guard
            .conn
            .borrow()
            .as_ref()
            .is_some_and(LiveTermConn::is_open);
        if !can_drag || !socket_open {
            guard.stop();
            return;
        }
        let can_step = {
            let state = guard.grid.borrow();
            can_scroll_in_direction(&state, delta)
        };
        guard
            .gate
            .on_raf_fire(can_step)
            .map(|scroll_delta| (scroll_delta, Rc::clone(&guard.conn)))
    };

    let Some((delta, conn)) = step else {
        return;
    };

    let sent = conn
        .borrow()
        .as_ref()
        .is_some_and(|live| live.is_open() && live.send(&TermClientMessage::Scroll { delta }));
    if !sent {
        scroller.borrow_mut().stop();
    }
}
