// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ModelRoleDefaultDto, ModelRoleWire};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{DragEvent, Element, HtmlElement, KeyboardEvent};

use crate::icons::{
    IconArrowDown, IconArrowUp, IconChevronDown, IconClose, IconGripVertical, IconPlus,
};
use crate::settings::{RolePickerSlot, SettingsPopover};

use super::super::state::ModelsPanelState;
use super::logic::{
    compute_drop_target_index, format_role_entry, has_remaining_fallback_options,
    remove_role_entry, reorder_role_entries,
};
use super::picker::RoleModelPicker;
use super::tw;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in super::super) struct RoleDragState {
    pub role: ModelRoleWire,
    pub from_index: usize,
    pub over_index: Option<usize>,
    pub after: bool,
}

fn clear_drag_over_on_leave(event: &DragEvent, state: ModelsPanelState, role: ModelRoleWire) {
    let Some(current_el) = event
        .current_target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return;
    };
    let stays_inside = event
        .related_target()
        .and_then(|target| target.dyn_into::<web_sys::Node>().ok())
        .is_some_and(|node| current_el.contains(Some(&node)));
    if !stays_inside
        && let Some(drag) = state.role_drag().get_untracked()
        && drag.role == role
        && drag.over_index.is_some()
    {
        state.role_drag().set(Some(RoleDragState {
            over_index: None,
            after: false,
            ..drag
        }));
    }
}

#[component]
pub(super) fn RoleChainPanel(state: ModelsPanelState, role: ModelRoleWire) -> impl IntoView {
    let live_role = Memo::new(move |_| state.find_role_default(role));
    let entry_count =
        Memo::new(move |_| live_role.with(|item| item.as_ref().map_or(0, |dto| dto.entries.len())));
    let can_add = Memo::new(move |_| {
        live_role.with(|item| {
            item.as_ref().is_some_and(|dto| {
                state.models().with(|models| {
                    state
                        .harnesses()
                        .with(|harnesses| has_remaining_fallback_options(dto, models, harnesses))
                })
            })
        })
    });
    let add_anchor_ref = NodeRef::<html::Div>::new();
    let add_btn_ref = NodeRef::<html::Button>::new();
    let add_open = Memo::new(move |_| {
        state.ctx().open_popover().get()
            == SettingsPopover::RoleModelPicker(role, RolePickerSlot::Add)
    });
    let disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());

    let restore_add_focus = Effect::new(move |was_open: Option<bool>| {
        let open_now = add_open.get();
        if was_open == Some(true)
            && !open_now
            && let Some(btn) = add_btn_ref.get_untracked()
        {
            let el: &HtmlElement = btn.as_ref();
            if let Err(err) = el.focus() {
                web_sys::console::warn_2(&"add fallback focus restore failed".into(), &err);
            }
        }
        open_now
    });
    on_cleanup(move || {
        restore_add_focus.stop();
        if !state.role_drag().is_disposed() {
            state.role_drag().set(None);
        }
    });

    view! {
        <div
            class=tw::ROLE_CHAIN_PANEL
            on:dragleave=move |event| clear_drag_over_on_leave(&event, state, role)
        >
            {move || {
                let count = entry_count.get();
                (0..count)
                    .map(|idx| view! { <RoleChainItem state=state role=role index=idx total=count /> })
                    .collect_view()
            }}

            <div
                node_ref=add_anchor_ref
                class=move || {
                    if add_open.get() {
                        tw::ROLE_ADD_ANCHOR_OPEN
                    } else {
                        tw::ROLE_ADD_ANCHOR
                    }
                }
            >
                <button
                    node_ref=add_btn_ref
                    type="button"
                    class=tw::ROLE_ADD_BTN
                    aria-expanded=move || if add_open.get() { "true" } else { "false" }
                    disabled=move || disabled.get() || !can_add.get()
                    on:keydown=move |event| focus_picker_from_trigger(&event, add_anchor_ref)
                    on:click=move |event| {
                        event.stop_propagation();
                        let target = SettingsPopover::RoleModelPicker(role, RolePickerSlot::Add);
                        let pop = state.ctx().open_popover();
                        if pop.get_untracked() == target {
                            pop.set(SettingsPopover::None);
                        } else {
                            pop.set(target);
                        }
                    }
                >
                    <IconPlus class="!w-[13px] !h-[13px]" />
                    <span>"Add fallback"</span>
                </button>
                <Show when=move || add_open.get()>
                    <RoleModelPicker
                        state=state
                        role=role
                        target=RolePickerSlot::Add
                        anchor_ref=add_anchor_ref
                    />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn RoleChainItem(
    state: ModelsPanelState,
    role: ModelRoleWire,
    index: usize,
    total: usize,
) -> impl IntoView {
    let slot_anchor_ref = NodeRef::<html::Div>::new();
    let trigger_ref = NodeRef::<html::Button>::new();
    let drag_armed = RwSignal::new(false);
    let picker_open = Memo::new(move |_| {
        state.ctx().open_popover().get()
            == SettingsPopover::RoleModelPicker(role, RolePickerSlot::Slot(index))
    });
    let disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let live_role = Memo::new(move |_| state.find_role_default(role));
    let formatted = Memo::new(move |_| {
        live_role.with(|item| {
            item.as_ref()
                .and_then(|dto| dto.entries.get(index))
                .map(|entry| {
                    state.models().with(|models| {
                        state
                            .harnesses()
                            .with(|harnesses| format_role_entry(entry, models, harnesses))
                    })
                })
        })
    });
    let role_label = Memo::new(move |_| {
        live_role.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |dto| dto.label.clone())
        })
    });

    let restore_slot_focus = Effect::new(move |was_open: Option<bool>| {
        let open_now = picker_open.get();
        if was_open == Some(true)
            && !open_now
            && let Some(btn) = trigger_ref.get_untracked()
        {
            let el: &HtmlElement = btn.as_ref();
            if let Err(err) = el.focus() {
                web_sys::console::warn_2(&"slot trigger focus restore failed".into(), &err);
            }
        }
        open_now
    });
    on_cleanup(move || restore_slot_focus.stop());

    let item_class = Memo::new(move |_| {
        let mut classes = String::from(tw::ROLE_CHAIN_ITEM);
        if index > 0 {
            classes.push_str(" border-t border-divider");
        }
        if picker_open.get() {
            classes.push_str(" z-20");
        }
        if let Some(drag) = state.role_drag().get()
            && drag.role == role
        {
            if drag.from_index == index {
                classes.push_str(" opacity-[0.42]");
            } else if drag.over_index == Some(index) {
                classes.push(' ');
                if drag.after {
                    classes.push_str(tw::ROLE_CHAIN_DROP_AFTER);
                } else {
                    classes.push_str(tw::ROLE_CHAIN_DROP_BEFORE);
                }
            }
        }
        classes
    });

    let can_drag = Memo::new(move |_| !disabled.get() && total > 1);
    let has_multiple = total > 1;
    let is_last_slot = index + 1 >= total;

    view! {
        <div
            class=move || item_class.get()
            draggable=move || if can_drag.get() { "true" } else { "false" }
            on:dragstart=move |event: DragEvent| {
                if !can_drag.get_untracked() || !drag_armed.get_untracked() {
                    event.prevent_default();
                    return;
                }
                drag_armed.set(false);
                state.ctx().open_popover().set(SettingsPopover::None);
                state.role_drag().set(Some(RoleDragState {
                    role,
                    from_index: index,
                    over_index: None,
                    after: false,
                }));
                if let Some(dt) = event.data_transfer() {
                    dt.set_effect_allowed("move");
                    if let Err(err) = dt.set_data("text/plain", &format!("{}:{index}", role.as_str()))
                    {
                        web_sys::console::warn_2(&"role drag data transfer failed".into(), &err);
                    }
                }
            }
            on:dragover=move |event: DragEvent| {
                let Some(current_drag) = state.role_drag().get_untracked() else {
                    return;
                };
                if current_drag.role != role {
                    return;
                }
                event.prevent_default();
                if let Some(dt) = event.data_transfer() {
                    dt.set_drop_effect("move");
                }
                let after = pointer_in_lower_half(&event);
                let target_idx = compute_drop_target_index(current_drag.from_index, index, after);
                if target_idx == current_drag.from_index {
                    if current_drag.over_index.is_some() {
                        state.role_drag().set(Some(RoleDragState {
                            over_index: None,
                            after: false,
                            ..current_drag
                        }));
                    }
                    return;
                }
                if current_drag.over_index != Some(index) || current_drag.after != after {
                    state.role_drag().set(Some(RoleDragState {
                        over_index: Some(index),
                        after,
                        ..current_drag
                    }));
                }
            }
            on:drop=move |event: DragEvent| {
                let Some(drag) = state.role_drag().get_untracked() else {
                    return;
                };
                if drag.role != role {
                    return;
                }
                event.prevent_default();
                state.role_drag().set(None);
                drag_armed.set(false);
                let Some(over_idx) = drag.over_index else {
                    return;
                };
                let target_idx = compute_drop_target_index(drag.from_index, over_idx, drag.after);
                if target_idx == drag.from_index {
                    return;
                }
                commit_reorder(state, role, drag.from_index, target_idx);
            }
            on:dragend=move |_| {
                drag_armed.set(false);
                state.role_drag().set(None);
            }
        >
            <span
                class=move || {
                    if can_drag.get() {
                        tw::ROLE_DRAG_HANDLE
                    } else {
                        tw::ROLE_DRAG_HANDLE_DISABLED
                    }
                }
                title=move || can_drag.get().then_some("Drag to reorder")
                aria-hidden="true"
                on:pointerdown=move |_| {
                    if can_drag.get_untracked() {
                        drag_armed.set(true);
                    }
                }
                on:pointerup=move |_| drag_armed.set(false)
                on:pointercancel=move |_| drag_armed.set(false)
            >
                <IconGripVertical class="!w-4 !h-4" />
            </span>

            <div node_ref=slot_anchor_ref class=tw::ROLE_SLOT_ANCHOR>
                <button
                    node_ref=trigger_ref
                    type="button"
                    class=tw::ROLE_TRIGGER
                    aria-expanded=move || if picker_open.get() { "true" } else { "false" }
                    aria-label=move || {
                        let summary = formatted
                            .get()
                            .map(|item| item.aria_summary())
                            .unwrap_or_default();
                        format!("{} priority {}: {summary}", role_label.get(), index + 1)
                    }
                    disabled=move || disabled.get()
                    on:keydown=move |event| focus_picker_from_trigger(&event, slot_anchor_ref)
                    on:click=move |event| {
                        event.stop_propagation();
                        let target =
                            SettingsPopover::RoleModelPicker(role, RolePickerSlot::Slot(index));
                        let pop = state.ctx().open_popover();
                        if pop.get_untracked() == target {
                            pop.set(SettingsPopover::None);
                        } else {
                            pop.set(target);
                        }
                    }
                >
                    <span class="truncate flex-1 text-left">
                        {move || formatted.get().map(|item| item.primary).unwrap_or_default()}
                    </span>
                    <Show when=move || formatted.with(|item| item.as_ref().is_some_and(|f| f.hidden))>
                        <span class=tw::ROLE_OPT_META>"Hidden"</span>
                    </Show>
                    <Show when=move || formatted.with(|item| item.as_ref().and_then(|f| f.effort).is_some())>
                        <span class=tw::ROLE_EFFORT>
                            {move || formatted.get().and_then(|item| item.effort).unwrap_or("")}
                        </span>
                    </Show>
                    <IconChevronDown class=tw::ROLE_CARET />
                </button>

                <Show when=move || picker_open.get()>
                    <RoleModelPicker
                        state=state
                        role=role
                        target=RolePickerSlot::Slot(index)
                        anchor_ref=slot_anchor_ref
                    />
                </Show>
            </div>

            <div class=tw::ROLE_SLOT_ACTIONS>
                <button
                    type="button"
                    class=tw::ROLE_SLOT_BTN
                    title="Move up"
                    aria-label=format!("Move priority {} up", index + 1)
                    disabled=move || disabled.get() || index == 0
                    on:click=move |_| {
                        if index > 0 {
                            commit_reorder(state, role, index, index - 1);
                        }
                    }
                >
                    <IconArrowUp class="!w-[13px] !h-[13px]" />
                </button>
                <button
                    type="button"
                    class=tw::ROLE_SLOT_BTN
                    title="Move down"
                    aria-label=format!("Move priority {} down", index + 1)
                    disabled=move || disabled.get() || is_last_slot
                    on:click=move |_| commit_reorder(state, role, index, index + 1)
                >
                    <IconArrowDown class="!w-[13px] !h-[13px]" />
                </button>
                <Show when=move || has_multiple>
                    <button
                        type="button"
                        class=tw::ROLE_SLOT_BTN
                        title="Remove fallback"
                        aria-label=format!("Remove priority {}", index + 1)
                        disabled=move || disabled.get()
                        on:click=move |_| commit_remove(state, role, index)
                    >
                        <IconClose class="!w-[13px] !h-[13px]" />
                    </button>
                </Show>
            </div>
        </div>
    }
}

fn focus_picker_from_trigger(event: &KeyboardEvent, anchor_ref: NodeRef<html::Div>) {
    let key = event.key();
    if !matches!(key.as_str(), "ArrowDown" | "ArrowUp") {
        return;
    }
    let Some(anchor) = anchor_ref.get_untracked() else {
        return;
    };
    let anchor_el: &Element = anchor.as_ref();
    let Ok(node_list) = anchor_el.query_selector_all("[data-role-opt]:not(:disabled)") else {
        return;
    };
    let count = node_list.length();
    if count == 0 {
        return;
    }
    let target_idx = if key == "ArrowUp" { count - 1 } else { 0 };
    if let Some(node) = node_list.item(target_idx)
        && let Ok(html_el) = node.dyn_into::<HtmlElement>()
    {
        if let Err(err) = html_el.focus() {
            web_sys::console::warn_2(&"role picker trigger focus jump failed".into(), &err);
        }
        event.prevent_default();
    }
}

fn commit_reorder(state: ModelsPanelState, role: ModelRoleWire, from_idx: usize, to_idx: usize) {
    let Some(role_dto): Option<ModelRoleDefaultDto> = state.find_role_default_untracked(role)
    else {
        return;
    };
    state.ctx().open_popover().set(SettingsPopover::None);
    if let Some(entries) = reorder_role_entries(&role_dto.entries, from_idx, to_idx) {
        state.save_role_default(role, entries);
    }
}

fn commit_remove(state: ModelsPanelState, role: ModelRoleWire, slot: usize) {
    let Some(role_dto): Option<ModelRoleDefaultDto> = state.find_role_default_untracked(role)
    else {
        return;
    };
    state.ctx().open_popover().set(SettingsPopover::None);
    if let Some(entries) = remove_role_entry(&role_dto.entries, slot) {
        state.save_role_default(role, entries);
    }
}

fn pointer_in_lower_half(event: &DragEvent) -> bool {
    let Some(current) = event
        .current_target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return false;
    };
    let rect = current.get_bounding_client_rect();
    f64::from(event.client_y()) > rect.top() + rect.height() / 2.0
}
