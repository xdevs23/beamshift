// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Event, EventTarget, KeyboardEvent, PointerEvent};

use super::state::{exceeds_drag_threshold, pointer_in_rect};
use crate::dom_events::AttachedEventListener;

const DRAGGING_BODY_ATTR: &str = "data-dragging-project";
const PRIMARY_MOUSE_BUTTON: i16 = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraggedProject {
    pub project_id: String,
    pub project_name: String,
}

#[derive(Clone, Copy)]
pub struct HotbarDragController {
    project: RwSignal<Option<DraggedProject>>,
    position: RwSignal<(f64, f64)>,
    over_hotbar: RwSignal<bool>,
    pill_ref: NodeRef<html::Div>,
    on_drop: Callback<String>,
    session: StoredValue<Option<DragSessionGuard>, LocalStorage>,
    suppressed_click_project: StoredValue<Option<String>, LocalStorage>,
}

impl HotbarDragController {
    pub fn new(pill_ref: NodeRef<html::Div>, on_drop: Callback<String>) -> Self {
        let session = StoredValue::new_local(Option::<DragSessionGuard>::None);
        let suppressed_click_project = StoredValue::new_local(Option::<String>::None);
        on_cleanup(move || {
            session.update_value(|slot| *slot = None);
        });
        Self {
            project: RwSignal::new(None),
            position: RwSignal::new((0.0, 0.0)),
            over_hotbar: RwSignal::new(false),
            pill_ref,
            on_drop,
            session,
            suppressed_click_project,
        }
    }

    pub fn project(self) -> ReadSignal<Option<DraggedProject>> {
        self.project.read_only()
    }

    pub fn position(self) -> ReadSignal<(f64, f64)> {
        self.position.read_only()
    }

    pub fn over_hotbar(self) -> ReadSignal<bool> {
        self.over_hotbar.read_only()
    }

    pub fn take_suppressed_click(self, project_id: &str) -> bool {
        self.suppressed_click_project
            .try_update_value(|slot| {
                if slot.as_deref() == Some(project_id) {
                    *slot = None;
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    }

    pub fn begin(self, event: &PointerEvent, project_id: String, project_name: String) {
        if event.button() != PRIMARY_MOUSE_BUTTON || event.pointer_type() == "touch" {
            return;
        }
        if !is_pill_visible(self.pill_ref) {
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        self.cancel();

        let window_target: EventTarget = window.into();
        let pointer_id = event.pointer_id();
        let start_x = f64::from(event.client_x());
        let start_y = f64::from(event.client_y());
        let activated = Rc::new(Cell::new(false));
        let ended = Rc::new(Cell::new(false));

        let listeners: Vec<AttachedEventListener> = [
            build_move_listener(
                self,
                window_target.clone(),
                MoveState {
                    pointer_id,
                    start_x,
                    start_y,
                    project_id: project_id.clone(),
                    project_name,
                    activated: Rc::clone(&activated),
                    ended: Rc::clone(&ended),
                },
            ),
            build_up_listener(
                self,
                window_target.clone(),
                UpState {
                    pointer_id,
                    project_id,
                    activated: Rc::clone(&activated),
                    ended: Rc::clone(&ended),
                },
            ),
            build_cancel_listener(self, window_target.clone(), pointer_id, Rc::clone(&ended)),
            build_escape_listener(
                self,
                window_target.clone(),
                Rc::clone(&activated),
                Rc::clone(&ended),
            ),
            build_blur_listener(self, window_target, ended),
        ]
        .into_iter()
        .flatten()
        .collect();

        self.session.set_value(Some(DragSessionGuard { listeners }));
    }

    fn finish(self, suppress_project: Option<String>) {
        remove_dragging_body_class();
        if !self.over_hotbar.is_disposed() && self.over_hotbar.get_untracked() {
            self.over_hotbar.set(false);
        }
        if !self.project.is_disposed() && self.project.with_untracked(Option::is_some) {
            self.project.set(None);
        }
        if let Some(project_id) = suppress_project {
            if !self.suppressed_click_project.is_disposed() {
                self.suppressed_click_project.set_value(Some(project_id));
            }
            let suppressed_slot = self.suppressed_click_project;
            request_animation_frame(move || {
                if !suppressed_slot.is_disposed() {
                    suppressed_slot.update_value(|slot| *slot = None);
                }
            });
        }
        if let Some(mut guard) = self.session.try_update_value(Option::take).flatten() {
            guard.detach_listeners();
            spawn_local(async move {
                drop(guard);
            });
        }
    }

    fn complete_drop(self, project_id: String) {
        if self.on_drop.try_run(project_id).is_none() {
            leptos::logging::warn!("hotbar drop callback was disposed before drop completed");
        }
    }

    pub fn cancel(self) {
        self.finish(None);
    }
}

struct MoveState {
    pointer_id: i32,
    start_x: f64,
    start_y: f64,
    project_id: String,
    project_name: String,
    activated: Rc<Cell<bool>>,
    ended: Rc<Cell<bool>>,
}

struct UpState {
    pointer_id: i32,
    project_id: String,
    activated: Rc<Cell<bool>>,
    ended: Rc<Cell<bool>>,
}

fn build_move_listener(
    controller: HotbarDragController,
    target: EventTarget,
    state: MoveState,
) -> Option<AttachedEventListener> {
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if state.ended.get() {
            return;
        }
        let Some(pointer) = event.dyn_ref::<PointerEvent>() else {
            return;
        };
        if pointer.pointer_id() != state.pointer_id {
            return;
        }
        let x = f64::from(pointer.client_x());
        let y = f64::from(pointer.client_y());
        if !state.activated.get() {
            if !exceeds_drag_threshold(state.start_x, state.start_y, x, y) {
                return;
            }
            state.activated.set(true);
            add_dragging_body_class();
            if !controller.position.is_disposed() {
                controller.position.set((x, y));
            }
            if !controller.project.is_disposed() {
                controller.project.set(Some(DraggedProject {
                    project_id: state.project_id.clone(),
                    project_name: state.project_name.clone(),
                }));
            }
        } else if !controller.position.is_disposed() {
            controller.position.set((x, y));
        }
        let over_hotbar = is_pointer_inside_pill(controller.pill_ref, x, y);
        if !controller.over_hotbar.is_disposed()
            && controller.over_hotbar.get_untracked() != over_hotbar
        {
            controller.over_hotbar.set(over_hotbar);
        }
    }));
    AttachedEventListener::attach_capture(target, "pointermove", &callback)
}

fn build_up_listener(
    controller: HotbarDragController,
    target: EventTarget,
    state: UpState,
) -> Option<AttachedEventListener> {
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if state.ended.get() {
            return;
        }
        let Some(pointer) = event.dyn_ref::<PointerEvent>() else {
            return;
        };
        if pointer.pointer_id() != state.pointer_id {
            return;
        }
        state.ended.set(true);
        let was_active = state.activated.get();
        let x = f64::from(pointer.client_x());
        let y = f64::from(pointer.client_y());
        let dropped = was_active && is_pointer_inside_pill(controller.pill_ref, x, y);
        controller.finish(was_active.then(|| state.project_id.clone()));
        if dropped {
            controller.complete_drop(state.project_id.clone());
        }
    }));
    AttachedEventListener::attach_capture(target, "pointerup", &callback)
}

fn build_cancel_listener(
    controller: HotbarDragController,
    target: EventTarget,
    pointer_id: i32,
    ended: Rc<Cell<bool>>,
) -> Option<AttachedEventListener> {
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if ended.get() {
            return;
        }
        if let Some(pointer) = event.dyn_ref::<PointerEvent>()
            && pointer.pointer_id() != pointer_id
        {
            return;
        }
        ended.set(true);
        controller.cancel();
    }));
    AttachedEventListener::attach_capture(target, "pointercancel", &callback)
}

fn build_escape_listener(
    controller: HotbarDragController,
    target: EventTarget,
    activated: Rc<Cell<bool>>,
    ended: Rc<Cell<bool>>,
) -> Option<AttachedEventListener> {
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if ended.get() || !activated.get() {
            return;
        }
        let Some(key) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        if key.key() == "Escape" {
            key.prevent_default();
            key.stop_propagation();
            ended.set(true);
            controller.cancel();
        }
    }));
    AttachedEventListener::attach_capture(target, "keydown", &callback)
}

fn build_blur_listener(
    controller: HotbarDragController,
    target: EventTarget,
    ended: Rc<Cell<bool>>,
) -> Option<AttachedEventListener> {
    let expected = target.clone();
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if ended.get() {
            return;
        }
        if event.target().is_some_and(|actual| actual == expected) {
            ended.set(true);
            controller.cancel();
        }
    }));
    AttachedEventListener::attach(target, "blur", &callback)
}

fn is_pill_visible(pill_ref: NodeRef<html::Div>) -> bool {
    pill_ref.try_get_untracked().flatten().is_some_and(|pill| {
        let rect = pill.get_bounding_client_rect();
        rect.width() > 0.0 && rect.height() > 0.0
    })
}

fn is_pointer_inside_pill(pill_ref: NodeRef<html::Div>, x: f64, y: f64) -> bool {
    pill_ref.try_get_untracked().flatten().is_some_and(|pill| {
        let rect = pill.get_bounding_client_rect();
        rect.width() > 0.0
            && rect.height() > 0.0
            && pointer_in_rect(x, y, rect.left(), rect.top(), rect.right(), rect.bottom())
    })
}

fn add_dragging_body_class() {
    if let Some(body) = web_sys::window()
        .and_then(|win| win.document())
        .and_then(|doc| doc.body())
        && let Err(err) = body.set_attribute(DRAGGING_BODY_ATTR, "")
    {
        leptos::logging::warn!("could not set dragging cursor attribute: {err:?}");
    }
}

fn remove_dragging_body_class() {
    if let Some(body) = web_sys::window()
        .and_then(|win| win.document())
        .and_then(|doc| doc.body())
        && let Err(err) = body.remove_attribute(DRAGGING_BODY_ATTR)
    {
        leptos::logging::warn!("could not clear dragging cursor attribute: {err:?}");
    }
}

struct DragSessionGuard {
    listeners: Vec<AttachedEventListener>,
}

impl DragSessionGuard {
    fn detach_listeners(&mut self) {
        for listener in &mut self.listeners {
            listener.detach();
        }
    }
}

impl Drop for DragSessionGuard {
    fn drop(&mut self) {
        self.detach_listeners();
        remove_dragging_body_class();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use leptos::html;
    use leptos::prelude::*;

    use super::HotbarDragController;
    use crate::hotbar::state::HotbarPins;
    use crate::shell::PopoverKind;

    #[test]
    fn drop_callback_survives_child_owner_disposal_and_closed_popover() {
        let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded_for_cb = Arc::clone(&recorded);
        let root_owner = Owner::new();
        let (pins, open_popover, controller) = root_owner.with(|| {
            let pins = RwSignal::new(HotbarPins::default());
            let (open_popover, set_open_popover) = signal(PopoverKind::Projects);
            let pill_ref = NodeRef::<html::Div>::new();
            let on_drop = Callback::new(move |dropped_id: String| {
                if let Ok(mut log) = recorded_for_cb.lock() {
                    log.push(dropped_id.clone());
                }
                if pins
                    .try_update(|current| current.pin(&dropped_id))
                    .is_some()
                    && !set_open_popover.is_disposed()
                {
                    set_open_popover.set(PopoverKind::None);
                }
            });
            let controller = HotbarDragController::new(pill_ref, on_drop);
            (pins, open_popover, controller)
        });

        let row_owner = root_owner.child();
        row_owner.with(|| {
            assert!(!controller.over_hotbar().get_untracked());
        });
        row_owner.cleanup();

        controller.complete_drop(String::from("proj-alpha"));
        assert_eq!(pins.with_untracked(|p| p.slot_for("proj-alpha")), Some(0));
        assert_eq!(open_popover.get_untracked(), PopoverKind::None);

        controller.complete_drop(String::from("proj-beta"));
        assert_eq!(pins.with_untracked(|p| p.slot_for("proj-beta")), Some(1));
        assert_eq!(open_popover.get_untracked(), PopoverKind::None);

        root_owner.cleanup();
        controller.complete_drop(String::from("proj-after-teardown"));
        assert_eq!(
            recorded.lock().ok().map(|log| log.clone()),
            Some(vec![String::from("proj-alpha"), String::from("proj-beta")])
        );
    }
}
