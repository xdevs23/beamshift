// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, Event, EventTarget, KeyboardEvent, PointerEvent};

use super::state::{
    compute_insertion_index, exceeds_drag_threshold, is_noop_reorder, pointer_in_rect,
};
use crate::dom_events::AttachedEventListener;

const DRAGGING_BODY_ATTR: &str = "data-dragging-project";
const HOTBAR_SLOT_SELECTOR: &str = "[data-hotbar-slot]";
const PRIMARY_MOUSE_BUTTON: i16 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotbarDragKind {
    PinNew,
    Reorder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraggedProject {
    pub project_id: String,
    pub project_name: String,
    pub kind: HotbarDragKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotbarDrop {
    pub project_id: String,
    pub insertion_index: usize,
    pub kind: HotbarDragKind,
}

#[must_use]
pub fn resolve_drop_indicator(
    dragged: Option<&DraggedProject>,
    visible_ids: &[String],
    drop_index: Option<usize>,
) -> Option<usize> {
    let insertion_index = drop_index?;
    let dragged = dragged?;
    match dragged.kind {
        HotbarDragKind::PinNew => Some(insertion_index),
        HotbarDragKind::Reorder => {
            let live_visible_index = visible_ids
                .iter()
                .position(|id| id == &dragged.project_id)?;
            (!is_noop_reorder(live_visible_index, insertion_index)).then_some(insertion_index)
        }
    }
}

#[derive(Clone, Copy)]
pub struct HotbarDragController {
    project: RwSignal<Option<DraggedProject>>,
    position: RwSignal<(f64, f64)>,
    drop_index: RwSignal<Option<usize>>,
    over_hotbar: Memo<bool>,
    pill_ref: NodeRef<html::Div>,
    on_drop: Callback<HotbarDrop>,
    session: StoredValue<Option<DragSessionGuard>, LocalStorage>,
    suppressed_click_project: StoredValue<Option<String>, LocalStorage>,
}

impl HotbarDragController {
    pub fn new(pill_ref: NodeRef<html::Div>, on_drop: Callback<HotbarDrop>) -> Self {
        let project = RwSignal::new(Option::<DraggedProject>::None);
        let position = RwSignal::new((0.0, 0.0));
        let drop_index = RwSignal::new(Option::<usize>::None);
        let over_hotbar = Memo::new(move |_| drop_index.with(Option::is_some));
        let session = StoredValue::new_local(Option::<DragSessionGuard>::None);
        let suppressed_click_project = StoredValue::new_local(Option::<String>::None);
        on_cleanup(move || {
            session.update_value(|slot| *slot = None);
        });
        Self {
            project,
            position,
            drop_index,
            over_hotbar,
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

    pub fn over_hotbar(self) -> Memo<bool> {
        self.over_hotbar
    }

    #[must_use]
    pub fn effective_drop_indicator(self, visible_ids: &[String]) -> Option<usize> {
        let drop_index = self.drop_index.get();
        self.project
            .with(|dragged| resolve_drop_indicator(dragged.as_ref(), visible_ids, drop_index))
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

    pub fn begin(
        self,
        event: &PointerEvent,
        project_id: String,
        project_name: String,
        kind: HotbarDragKind,
    ) {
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
                    kind,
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
                    kind,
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
        if !self.drop_index.is_disposed() && self.drop_index.with_untracked(Option::is_some) {
            self.drop_index.set(None);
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

    fn complete_drop(self, drop: HotbarDrop) {
        if self.on_drop.try_run(drop).is_none() {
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
    kind: HotbarDragKind,
    activated: Rc<Cell<bool>>,
    ended: Rc<Cell<bool>>,
}

struct UpState {
    pointer_id: i32,
    project_id: String,
    kind: HotbarDragKind,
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
                    kind: state.kind,
                }));
            }
        } else if !controller.position.is_disposed() {
            controller.position.set((x, y));
        }
        let next_drop_index = compute_pill_drop_index(controller.pill_ref, x, y);
        if !controller.drop_index.is_disposed()
            && controller.drop_index.get_untracked() != next_drop_index
        {
            controller.drop_index.set(next_drop_index);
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
        let drop_index = if was_active {
            compute_pill_drop_index(controller.pill_ref, x, y)
        } else {
            None
        };
        controller.finish(was_active.then(|| state.project_id.clone()));
        if let Some(insertion_index) = drop_index {
            controller.complete_drop(HotbarDrop {
                project_id: state.project_id.clone(),
                insertion_index,
                kind: state.kind,
            });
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

fn compute_pill_drop_index(pill_ref: NodeRef<html::Div>, x: f64, y: f64) -> Option<usize> {
    let pill = pill_ref.try_get_untracked().flatten()?;
    let rect = pill.get_bounding_client_rect();
    if rect.width() <= 0.0
        || rect.height() <= 0.0
        || !pointer_in_rect(x, y, rect.left(), rect.top(), rect.right(), rect.bottom())
    {
        return None;
    }
    let midpoints = measure_slot_midpoints(&pill);
    Some(compute_insertion_index(x, &midpoints))
}

fn measure_slot_midpoints(pill: &web_sys::HtmlDivElement) -> Vec<f64> {
    let Ok(nodes) = pill.query_selector_all(HOTBAR_SLOT_SELECTOR) else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|index| {
            let element = nodes.item(index)?.dyn_into::<Element>().ok()?;
            let rect = element.get_bounding_client_rect();
            Some(f64::midpoint(rect.left(), rect.right()))
        })
        .collect()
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

    use super::{
        DraggedProject, HotbarDragController, HotbarDragKind, HotbarDrop, resolve_drop_indicator,
    };
    use crate::hotbar::handle_hotbar_drop;
    use crate::hotbar::state::HotbarPins;
    use crate::shell::PopoverKind;

    #[test]
    fn drop_callback_handles_pin_insertion_and_reorder_across_owner_disposal() {
        let recorded = Arc::new(Mutex::new(Vec::<(HotbarDrop, bool)>::new()));
        let recorded_for_cb = Arc::clone(&recorded);
        let root_owner = Owner::new();
        let (pins, open_popover, set_open_popover, controller) = root_owner.with(|| {
            let pins = RwSignal::new(HotbarPins::default());
            let (open_popover, set_open_popover) = signal(PopoverKind::Projects);
            let pill_ref = NodeRef::<html::Div>::new();
            let on_drop = Callback::new(move |drop: HotbarDrop| {
                let Some(visible) = pins.try_with_untracked(|p| p.as_slice().to_vec()) else {
                    return;
                };
                let changed = handle_hotbar_drop(pins, &visible, set_open_popover, &drop);
                if let Ok(mut log) = recorded_for_cb.lock() {
                    log.push((drop, changed));
                }
            });
            let controller = HotbarDragController::new(pill_ref, on_drop);
            (pins, open_popover, set_open_popover, controller)
        });

        let row_owner = root_owner.child();
        row_owner.with(|| {
            assert!(!controller.over_hotbar().get_untracked());
        });
        row_owner.cleanup();

        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-alpha"),
            insertion_index: 0,
            kind: HotbarDragKind::PinNew,
        });
        assert_eq!(
            pins.with_untracked(|p| p.as_slice().to_vec()),
            vec!["proj-alpha"]
        );
        assert_eq!(open_popover.get_untracked(), PopoverKind::None);

        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-gamma"),
            insertion_index: 1,
            kind: HotbarDragKind::PinNew,
        });
        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-beta"),
            insertion_index: 1,
            kind: HotbarDragKind::PinNew,
        });
        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-front"),
            insertion_index: 0,
            kind: HotbarDragKind::PinNew,
        });
        assert_eq!(
            pins.with_untracked(|p| p.as_slice().to_vec()),
            vec!["proj-front", "proj-alpha", "proj-beta", "proj-gamma"]
        );

        set_open_popover.set(PopoverKind::Projects);
        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-front"),
            insertion_index: 3,
            kind: HotbarDragKind::Reorder,
        });
        assert_eq!(
            pins.with_untracked(|p| p.as_slice().to_vec()),
            vec!["proj-alpha", "proj-beta", "proj-front", "proj-gamma"]
        );
        assert_eq!(open_popover.get_untracked(), PopoverKind::Projects);

        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-gamma"),
            insertion_index: 0,
            kind: HotbarDragKind::Reorder,
        });
        assert_eq!(
            pins.with_untracked(|p| p.as_slice().to_vec()),
            vec!["proj-gamma", "proj-alpha", "proj-beta", "proj-front"]
        );

        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-alpha"),
            insertion_index: 1,
            kind: HotbarDragKind::Reorder,
        });
        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-alpha"),
            insertion_index: 2,
            kind: HotbarDragKind::Reorder,
        });
        assert_eq!(
            pins.with_untracked(|p| p.as_slice().to_vec()),
            vec!["proj-gamma", "proj-alpha", "proj-beta", "proj-front"]
        );

        root_owner.cleanup();
        controller.complete_drop(HotbarDrop {
            project_id: String::from("proj-after-teardown"),
            insertion_index: 0,
            kind: HotbarDragKind::PinNew,
        });
        assert_eq!(
            recorded
                .lock()
                .ok()
                .map(|log| log.iter().map(|(_, changed)| *changed).collect::<Vec<_>>()),
            Some(vec![true, true, true, true, true, true, false, false])
        );
    }

    #[test]
    fn handle_hotbar_drop_enforces_drag_kind_and_visible_index_mapping() {
        let root_owner = Owner::new();
        root_owner.with(|| {
            let mut initial = HotbarPins::default();
            assert!(initial.pin("unknown"));
            assert!(initial.pin("a"));
            assert!(initial.pin("b"));
            let pins = RwSignal::new(initial);
            let (open_popover, set_open_popover) = signal(PopoverKind::HotbarPicker);
            let visible = vec![String::from("a"), String::from("b")];

            let repinned = handle_hotbar_drop(
                pins,
                &visible,
                set_open_popover,
                &HotbarDrop {
                    project_id: String::from("deleted"),
                    insertion_index: 0,
                    kind: HotbarDragKind::Reorder,
                },
            );
            assert!(!repinned);
            assert_eq!(
                pins.with_untracked(|p| p.as_slice().to_vec()),
                vec!["unknown", "a", "b"]
            );
            assert_eq!(open_popover.get_untracked(), PopoverKind::HotbarPicker);

            let reordered_by_pin_new = handle_hotbar_drop(
                pins,
                &visible,
                set_open_popover,
                &HotbarDrop {
                    project_id: String::from("a"),
                    insertion_index: 2,
                    kind: HotbarDragKind::PinNew,
                },
            );
            assert!(!reordered_by_pin_new);
            assert_eq!(
                pins.with_untracked(|p| p.as_slice().to_vec()),
                vec!["unknown", "a", "b"]
            );
            assert_eq!(open_popover.get_untracked(), PopoverKind::HotbarPicker);

            let moved = handle_hotbar_drop(
                pins,
                &visible,
                set_open_popover,
                &HotbarDrop {
                    project_id: String::from("a"),
                    insertion_index: 2,
                    kind: HotbarDragKind::Reorder,
                },
            );
            assert!(moved);
            assert_eq!(
                pins.with_untracked(|p| p.as_slice().to_vec()),
                vec!["unknown", "b", "a"]
            );
            assert_eq!(open_popover.get_untracked(), PopoverKind::HotbarPicker);
        });
        root_owner.cleanup();
    }

    #[test]
    fn effective_drop_indicator_tracks_live_visible_index_and_suppresses_noops() {
        let visible = vec![
            String::from("alpha"),
            String::from("beta"),
            String::from("gamma"),
        ];
        let pin_new = DraggedProject {
            project_id: String::from("new"),
            project_name: String::from("New"),
            kind: HotbarDragKind::PinNew,
        };
        assert_eq!(resolve_drop_indicator(Some(&pin_new), &visible, None), None);
        assert_eq!(
            resolve_drop_indicator(Some(&pin_new), &visible, Some(0)),
            Some(0)
        );
        assert_eq!(
            resolve_drop_indicator(Some(&pin_new), &visible, Some(2)),
            Some(2)
        );
        assert_eq!(resolve_drop_indicator(None, &visible, Some(1)), None);

        let reorder = DraggedProject {
            project_id: String::from("beta"),
            project_name: String::from("Beta"),
            kind: HotbarDragKind::Reorder,
        };
        assert_eq!(resolve_drop_indicator(Some(&reorder), &visible, None), None);
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &visible, Some(0)),
            Some(0)
        );
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &visible, Some(1)),
            None
        );
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &visible, Some(2)),
            None
        );
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &visible, Some(3)),
            Some(3)
        );

        let shifted_visible = vec![
            String::from("beta"),
            String::from("alpha"),
            String::from("gamma"),
        ];
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &shifted_visible, Some(1)),
            None
        );
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &shifted_visible, Some(2)),
            Some(2)
        );

        let without_beta = vec![String::from("alpha"), String::from("gamma")];
        assert_eq!(
            resolve_drop_indicator(Some(&reorder), &without_beta, Some(0)),
            None
        );

        let root_owner = Owner::new();
        root_owner.with(|| {
            let pill_ref = NodeRef::<html::Div>::new();
            let controller = HotbarDragController::new(pill_ref, Callback::new(drop::<HotbarDrop>));
            controller.project.set(Some(reorder));
            controller.drop_index.set(Some(1));
            assert!(controller.over_hotbar().get_untracked());
            assert_eq!(controller.effective_drop_indicator(&visible), None);

            controller.drop_index.set(Some(3));
            assert!(controller.over_hotbar().get_untracked());
            assert_eq!(controller.effective_drop_indicator(&visible), Some(3));

            controller.drop_index.set(Some(2));
            assert_eq!(controller.effective_drop_indicator(&visible), None);
            assert_eq!(
                controller.effective_drop_indicator(&shifted_visible),
                Some(2)
            );

            controller.drop_index.set(None);
            assert!(!controller.over_hotbar().get_untracked());
            assert_eq!(controller.effective_drop_indicator(&visible), None);
        });
        root_owner.cleanup();
    }
}
