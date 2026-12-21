// SPDX-License-Identifier: AGPL-3.0-only

mod drag;
mod listeners;
mod picker;
mod slots;
mod state;
mod tile_canvas;

use beamshift_contracts::ProjectRecord;
use leptos::html;
use leptos::prelude::*;
use web_sys::PointerEvent;

use self::drag::{HotbarDragController, HotbarDragKind, HotbarDrop};
use self::listeners::{
    install_canvas_repaint_triggers, install_hotbar_hotkey, install_outside_click_dismiss,
    install_project_pruning, install_storage_sync, load_pinned_projects, save_pinned_projects,
};
use self::picker::HotbarDropupPicker;
use self::slots::{HotbarAddSlot, HotbarSlot};
use self::state::{HotbarPins, KeyModifiers, map_visible_insertion_index};
use crate::client_state::ProjectUiState;
use crate::harness_consent::HarnessConsentCtx;
use crate::shell::PopoverKind;
use crate::theme::ThemeMode;
use crate::tiles::{TileSize, project_initial, project_tile};
use crate::url_state::{Stage, UrlState};

const GHOST_OFFSET_PX: f64 = 18.0;

#[derive(Clone, Copy)]
pub struct HotbarDeps {
    pub projects: ReadSignal<Vec<ProjectRecord>>,
    pub recent_projects: Memo<Vec<ProjectRecord>>,
    pub projects_loaded: ReadSignal<bool>,
    pub active_project_id: Memo<Option<String>>,
    pub current_stage: Memo<Stage>,
    pub url_state: ReadSignal<UrlState>,
    pub project_form_submitting: RwSignal<bool>,
    pub select_project: Callback<String>,
    pub open_popover: ReadSignal<PopoverKind>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub theme: ReadSignal<ThemeMode>,
    pub harness_consent: HarnessConsentCtx,
}

#[derive(Clone, Copy)]
pub struct HotbarCtx {
    pins: RwSignal<HotbarPins>,
    visible_ids: Memo<Vec<String>>,
    announcement: RwSignal<String>,
    drag: HotbarDragController,
    pill_ref: NodeRef<html::Div>,
    repaint_tick: RwSignal<u64>,
    recent_projects: Memo<Vec<ProjectRecord>>,
    active_project_id: Memo<Option<String>>,
    current_stage: Memo<Stage>,
    select_project: Callback<String>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    theme: ReadSignal<ThemeMode>,
}

impl HotbarCtx {
    pub fn pin(self, project_id: &str) {
        pin_project(self.pins, project_id);
    }

    pub fn unpin(self, project_id: &str) {
        let changed = self.pins.try_update(|pins| pins.unpin(project_id)) == Some(true);
        if changed {
            self.pins.with_untracked(save_pinned_projects);
        }
    }

    #[must_use]
    pub fn slot_for(self, project_id: &str) -> Option<usize> {
        self.pins.with(|pins| pins.slot_for(project_id))
    }

    #[must_use]
    pub fn can_drag_project(self, project_id: &str) -> bool {
        self.pins
            .with(|pins| !pins.is_full() && !pins.contains(project_id))
    }

    pub fn begin_project_drag(
        self,
        event: &PointerEvent,
        project_id: String,
        project_name: String,
    ) {
        let eligible = self
            .pins
            .with_untracked(|pins| !pins.is_full() && !pins.contains(&project_id));
        if !eligible {
            return;
        }
        self.drag
            .begin(event, project_id, project_name, HotbarDragKind::PinNew);
    }

    pub(super) fn begin_slot_drag(
        self,
        event: &PointerEvent,
        project_id: String,
        project_name: String,
    ) {
        if self.pins.with_untracked(|pins| !pins.contains(&project_id)) {
            return;
        }
        self.drag
            .begin(event, project_id, project_name, HotbarDragKind::Reorder);
    }

    pub(super) fn nudge_slot(self, project_id: &str, project_name: &str, delta: isize) -> bool {
        let Some(visible_ids) = self.visible_ids.try_get_untracked() else {
            return false;
        };
        let Some(current_slot) = visible_ids.iter().position(|id| id == project_id) else {
            return false;
        };
        let Some(new_slot) = current_slot.checked_add_signed(delta) else {
            return false;
        };
        if new_slot >= visible_ids.len() {
            return false;
        }
        let visible_insertion_index = if delta > 0 { new_slot + 1 } else { new_slot };
        let changed = self.pins.try_update(|pins| {
            let target_index =
                map_visible_insertion_index(pins, &visible_ids, visible_insertion_index);
            pins.move_project(project_id, target_index)
        }) == Some(true);
        if changed {
            self.pins.with_untracked(save_pinned_projects);
            if !self.announcement.is_disposed() {
                self.announcement
                    .set(format!("Moved {project_name} to slot {}", new_slot + 1));
            }
        }
        changed
    }

    #[must_use]
    pub(super) fn effective_drop_indicator(self) -> Option<usize> {
        self.visible_ids
            .with(|ids| self.drag.effective_drop_indicator(ids))
    }

    #[must_use]
    pub(super) fn is_dragging(self) -> bool {
        self.drag.project().with(Option::is_some)
    }

    #[must_use]
    pub(super) fn is_reordering_project(self, project_id: &str) -> bool {
        self.drag.project().with(|active| {
            active.as_ref().is_some_and(|dragged| {
                dragged.kind == HotbarDragKind::Reorder && dragged.project_id == project_id
            })
        })
    }

    #[must_use]
    pub fn take_suppressed_click(self, project_id: &str) -> bool {
        self.drag.take_suppressed_click(project_id)
    }

    pub(super) fn pill_ref(self) -> NodeRef<html::Div> {
        self.pill_ref
    }

    pub(super) fn theme(self) -> ReadSignal<ThemeMode> {
        self.theme
    }

    pub(super) fn repaint_tick(self) -> ReadSignal<u64> {
        self.repaint_tick.read_only()
    }

    pub(super) fn close_picker(self) {
        self.set_open_popover.set(PopoverKind::None);
    }

    pub(super) fn toggle_picker(self) {
        let next = if self.open_popover.get_untracked() == PopoverKind::HotbarPicker {
            PopoverKind::None
        } else {
            PopoverKind::HotbarPicker
        };
        self.set_open_popover.set(next);
    }

    pub(super) fn recent_projects(self) -> Vec<ProjectRecord> {
        self.recent_projects.get()
    }

    pub(super) fn unpinned_projects(self, projects: &[ProjectRecord]) -> Vec<ProjectRecord> {
        self.pins.with(|pins| {
            projects
                .iter()
                .filter(|project| !pins.contains(&project.id))
                .cloned()
                .collect()
        })
    }

    pub(super) fn project_name(self, project_id: &str) -> String {
        self.recent_projects.with(|projects| {
            projects
                .iter()
                .find(|project| project.id == project_id)
                .map_or_else(String::new, |project| project.name.clone())
        })
    }

    pub(super) fn is_project_active(self, project_id: &str) -> bool {
        self.active_project_id
            .with(|active| active.as_deref() == Some(project_id))
    }

    #[must_use]
    pub(super) fn stage_for(self, project_id: &str) -> Stage {
        if self.is_project_active(project_id) {
            self.current_stage.get()
        } else {
            ProjectUiState::load(project_id).stage()
        }
    }

    pub(super) fn resolve_hotkey_target(
        self,
        code: &str,
        modifiers: KeyModifiers,
    ) -> Option<String> {
        self.recent_projects.with_untracked(|projects| {
            let known_ids: Vec<String> =
                projects.iter().map(|project| project.id.clone()).collect();
            self.pins.with_untracked(|pins| {
                pins.resolve_hotkey_project(code, modifiers, &known_ids)
                    .map(str::to_owned)
            })
        })
    }

    pub(super) fn activate_project(self, project_id: String) {
        self.select_project.run(project_id);
    }
}

fn pin_project(pins: RwSignal<HotbarPins>, project_id: &str) {
    let changed = pins.try_update(|current| current.pin(project_id)) == Some(true);
    if changed {
        pins.with_untracked(save_pinned_projects);
    }
}

fn visible_pin_ids(pins: &HotbarPins, projects: &[ProjectRecord]) -> Vec<String> {
    pins.as_slice()
        .iter()
        .filter(|id| projects.iter().any(|project| project.id == **id))
        .cloned()
        .collect()
}

pub(super) fn handle_hotbar_drop(
    pins: RwSignal<HotbarPins>,
    visible_ids: &[String],
    set_open_popover: WriteSignal<PopoverKind>,
    drop: &HotbarDrop,
) -> bool {
    let Some(changed) = pins.try_update(|current| {
        let target_index = map_visible_insertion_index(current, visible_ids, drop.insertion_index);
        match drop.kind {
            HotbarDragKind::Reorder => current.move_project(&drop.project_id, target_index),
            HotbarDragKind::PinNew => current.pin_at(&drop.project_id, target_index),
        }
    }) else {
        return false;
    };
    if changed && drop.kind == HotbarDragKind::PinNew && !set_open_popover.is_disposed() {
        set_open_popover.set(PopoverKind::None);
    }
    changed
}

pub fn setup_hotbar(deps: HotbarDeps) -> HotbarCtx {
    let pill_ref = NodeRef::<html::Div>::new();
    let pins = RwSignal::new(load_pinned_projects());
    let visible_ids = Memo::new(move |_| {
        pins.with(|current| {
            deps.recent_projects
                .with(|projects| visible_pin_ids(current, projects))
        })
    });
    let announcement = RwSignal::new(String::new());
    let repaint_tick = RwSignal::new(0_u64);
    let set_open_popover = deps.set_open_popover;
    let on_drop = Callback::new(move |drop: HotbarDrop| {
        let Some(visible) = visible_ids.try_get_untracked() else {
            return;
        };
        if handle_hotbar_drop(pins, &visible, set_open_popover, &drop) {
            pins.with_untracked(save_pinned_projects);
        }
    });
    let drag = HotbarDragController::new(pill_ref, on_drop);

    let ctx = HotbarCtx {
        pins,
        visible_ids,
        announcement,
        drag,
        pill_ref,
        repaint_tick,
        recent_projects: deps.recent_projects,
        active_project_id: deps.active_project_id,
        current_stage: deps.current_stage,
        select_project: deps.select_project,
        open_popover: deps.open_popover,
        set_open_popover: deps.set_open_popover,
        theme: deps.theme,
    };

    install_project_pruning(deps.projects_loaded, deps.projects, pins);
    install_storage_sync(pins);
    install_canvas_repaint_triggers(repaint_tick);
    install_hotbar_hotkey(
        ctx,
        deps.url_state,
        deps.project_form_submitting,
        deps.harness_consent,
    );

    ctx
}

#[component]
pub fn ProjectHotbar(ctx: HotbarCtx) -> impl IntoView {
    let zone_ref = NodeRef::<html::Div>::new();
    let add_btn_ref = NodeRef::<html::Button>::new();
    let picker_open = Memo::new(move |_| ctx.open_popover.get() == PopoverKind::HotbarPicker);
    let is_full = Memo::new(move |_| ctx.pins.with(HotbarPins::is_full));
    let drag_over = ctx.drag.over_hotbar();
    let drag_letter = Memo::new(move |_| {
        ctx.drag.project().with(|active| {
            active.as_ref().map_or_else(
                || String::from("+"),
                |dragged| project_initial(&dragged.project_name),
            )
        })
    });
    let pinned_ids = ctx.visible_ids;
    let slot_count = Memo::new(move |_| pinned_ids.with(Vec::len));
    let drag_over_empty =
        Memo::new(move |_| slot_count.get() == 0 && ctx.effective_drop_indicator().is_some());

    let close_when_full = Effect::new(move |_| {
        if is_full.get() && ctx.open_popover.get_untracked() == PopoverKind::HotbarPicker {
            ctx.set_open_popover.set(PopoverKind::None);
        }
    });
    on_cleanup(move || close_when_full.stop());

    install_outside_click_dismiss(zone_ref, picker_open, ctx.set_open_popover);

    let pill_cls = move || {
        let ring = if drag_over.get() {
            "shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--text-strong)_28%,transparent),0_20px_50px_-18px_var(--shade)]"
        } else {
            "shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_20px_50px_-18px_var(--shade)]"
        };
        format!(
            "inline-flex items-center gap-[2px] px-[6px] py-1 h-11 rounded-[14px] bg-glass-fill backdrop-blur-2xl transition-[box-shadow,background-color] duration-180 ease-out {ring}"
        )
    };

    view! {
        <div
            node_ref=zone_ref
            class="relative flex-none flex items-center select-none"
            on:click=move |event| event.stop_propagation()
        >
            <Show when=move || picker_open.get()>
                <HotbarDropupPicker ctx=ctx add_btn_ref=add_btn_ref />
            </Show>

            <div
                node_ref=ctx.pill_ref
                data-switcher-floor=""
                role="region"
                aria-label="Pinned projects"
                class=pill_cls
            >
                <ForEnumerate
                    each=move || pinned_ids.get()
                    key=|id| id.clone()
                    children=move |index, project_id| {
                        view! {
                            <HotbarSlot
                                ctx=ctx
                                project_id=project_id
                                slot_index=index
                                slot_count=slot_count
                                add_btn_ref=add_btn_ref
                            />
                        }
                    }
                />

                <Show when=move || !is_full.get()>
                    <HotbarAddSlot
                        ctx=ctx
                        add_btn_ref=add_btn_ref
                        picker_open=picker_open
                        drag_over_empty=drag_over_empty
                        drag_letter=drag_letter
                    />
                </Show>
            </div>
            <span class="sr-only" role="status" aria-live="polite">
                {move || ctx.announcement.get()}
            </span>
        </div>
    }
}

#[component]
pub fn HotbarDragGhost(ctx: HotbarCtx) -> impl IntoView {
    view! {
        {move || {
            ctx.drag.project().get().map(|dragged| {
                let transform = move || {
                    let (x, y) = ctx.drag.position().get();
                    format!(
                        "translate({:.1}px, {:.1}px)",
                        x - GHOST_OFFSET_PX,
                        y - GHOST_OFFSET_PX
                    )
                };
                view! {
                    <div
                        class="fixed top-0 left-0 z-[100] pointer-events-none p-[5px] rounded-[11px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_18px_36px_-10px_var(--shade)] grid place-items-center"
                        style:transform=transform
                        aria-hidden="true"
                    >
                        {project_tile(&dragged.project_id, &dragged.project_name, TileSize::Regular)}
                    </div>
                }
            })
        }}
    }
}
