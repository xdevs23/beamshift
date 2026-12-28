// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CuratedModelEntryDto, ModelRoleDefaultDto, ModelRoleWire, ModelsSettingsHarnessDto,
    RoleModelEntryWire,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, KeyboardEvent};

use crate::icons::IconCheck;
use crate::settings::popover_placement::{
    PopoverHorizontalAlign, PopoverPlacementConfig, use_popover_placement,
};
use crate::settings::{RolePickerSlot, SettingsPopover};
use crate::styles::HSCROLL_ROW;

use super::super::logic::effort_label;
use super::super::state::ModelsPanelState;
use super::logic::{
    append_same_as_conversation, append_specific_model, is_harness_allowed, is_same_used_elsewhere,
    is_specific_used_elsewhere, set_slot_effort, set_slot_same_as_conversation,
    set_slot_specific_model, supported_efforts_for_model,
};
use super::tw;

const ROLE_PICKER_POPOVER_CONFIG: PopoverPlacementConfig = PopoverPlacementConfig {
    preferred_align: PopoverHorizontalAlign::Left,
    min_width_px: 260.0,
    max_width_px: 296.0,
    max_height_px: 320.0,
};

#[component]
pub(super) fn RoleModelPicker(
    state: ModelsPanelState,
    role: ModelRoleWire,
    target: RolePickerSlot,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(anchor_ref, popover_ref, ROLE_PICKER_POPOVER_CONFIG);

    let live_role = Memo::new(move |_| state.find_role_default(role));
    let disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());

    let focus_on_open = Effect::new(move |_| {
        let Some(popover_el) = popover_ref.get() else {
            return;
        };
        request_animation_frame(move || {
            let root: &Element = popover_el.as_ref();
            let preferred = root
                .query_selector("[data-role-opt][aria-selected=\"true\"]:not(:disabled)")
                .ok()
                .flatten()
                .or_else(|| {
                    root.query_selector("[data-role-opt]:not(:disabled)")
                        .ok()
                        .flatten()
                });
            if let Some(el) = preferred
                && let Ok(html_el) = el.dyn_into::<HtmlElement>()
                && let Err(err) = html_el.focus()
            {
                web_sys::console::warn_2(&"role picker initial focus failed".into(), &err);
            }
        });
    });
    on_cleanup(move || focus_on_open.stop());

    view! {
        <div
            node_ref=popover_ref
            class=move || {
                format!(
                    "{} {}",
                    placement.get().popover_class(),
                    tw::ROLE_POPOVER_MOBILE_INLINE
                )
            }
            style:min-width=move || placement.get().min_width_css()
            style:max-width=move || placement.get().max_width_css()
            style:max-height=move || placement.get().max_height_css()
            on:click=move |event| event.stop_propagation()
            on:keydown=move |event| handle_picker_keydown(&event)
        >
            <div class=tw::ROLE_PICKER data-role-picker="true">
                {move || {
                    let Some(role_dto) = live_role.get() else {
                        return ().into_any();
                    };
                    let models = state.models().get();
                    let harnesses = state.harnesses().get();
                    render_picker_contents(state, &role_dto, target, &models, &harnesses, disabled)
                }}
            </div>
        </div>
    }
}

fn render_picker_contents(
    state: ModelsPanelState,
    role_dto: &ModelRoleDefaultDto,
    slot: RolePickerSlot,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
    disabled: Memo<bool>,
) -> AnyView {
    let slot_idx = match slot {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };
    let current_entry = slot_idx.and_then(|idx| role_dto.entries.get(idx));
    let mut group_views: Vec<AnyView> = harnesses
        .iter()
        .filter_map(|harness| {
            render_harness_group(
                state,
                role_dto,
                slot,
                current_entry,
                harness,
                models,
                disabled,
            )
        })
        .collect();
    if let Some(uncataloged) = render_uncataloged_current_option(current_entry, models, harnesses) {
        group_views.push(uncataloged);
    }
    let effort_view =
        render_effort_section(state, role_dto, slot_idx, current_entry, models, disabled);
    let has_following = !group_views.is_empty() || effort_view.is_some();
    let same_view = render_same_option(
        state,
        role_dto,
        slot,
        current_entry,
        has_following,
        disabled,
    );

    view! {
        <>
            {same_view}
            {group_views}
            {effort_view}
        </>
    }
    .into_any()
}

fn render_uncataloged_current_option(
    current_entry: Option<&RoleModelEntryWire>,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
) -> Option<AnyView> {
    let Some(RoleModelEntryWire::Specific {
        harness, model_id, ..
    }) = current_entry
    else {
        return None;
    };
    let present_in_models = models
        .iter()
        .any(|model| model.harness == *harness && model.id == *model_id);
    if present_in_models {
        return None;
    }
    let harness_label = harnesses
        .iter()
        .find(|entry| entry.id == *harness)
        .map_or_else(
            || harness.as_str().to_owned(),
            |entry| entry.display_name.clone(),
        );
    let display_model = model_id.clone();
    Some(
        view! {
            <div class=tw::ROLE_PICKER_LABEL>{harness_label}</div>
            <div role="listbox" aria-label="Current model">
                <button
                    type="button"
                    role="option"
                    data-role-opt="true"
                    class=tw::ROLE_OPT
                    aria-selected="true"
                    disabled=true
                >
                    <span class="truncate">{display_model}</span>
                    <span class=tw::ROLE_OPT_META>"Hidden"</span>
                    <IconCheck class="!w-3.5 !h-3.5 flex-none" />
                </button>
            </div>
        }
        .into_any(),
    )
}

fn render_same_option(
    state: ModelsPanelState,
    role_dto: &ModelRoleDefaultDto,
    slot: RolePickerSlot,
    current_entry: Option<&RoleModelEntryWire>,
    has_following: bool,
    disabled: Memo<bool>,
) -> Option<AnyView> {
    let slot_idx = match slot {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };
    let same_used_elsewhere = is_same_used_elsewhere(&role_dto.entries, slot_idx);
    let same_selected = matches!(current_entry, Some(RoleModelEntryWire::SameAsConversation));
    let show_same =
        role_dto.allow_same_as_conversation && (slot_idx.is_some() || !same_used_elsewhere);
    if !show_same {
        return None;
    }
    let role_for_click = role_dto.clone();
    Some(
        view! {
            <div role="listbox" aria-label="Automatic">
                <button
                    type="button"
                    role="option"
                    data-role-opt="true"
                    class=tw::ROLE_OPT
                    aria-selected=if same_selected { "true" } else { "false" }
                    disabled=move || disabled.get() || same_used_elsewhere
                    on:click=move |_| {
                        let next = match slot {
                            RolePickerSlot::Slot(idx) => {
                                set_slot_same_as_conversation(&role_for_click, idx)
                            }
                            RolePickerSlot::Add => append_same_as_conversation(&role_for_click),
                        };
                        state.ctx().open_popover().set(SettingsPopover::None);
                        if let Some(entries) = next {
                            state.save_role_default(role_for_click.role, entries);
                        }
                    }
                >
                    <span class="truncate">"Same as conversation"</span>
                    {same_used_elsewhere.then(|| view! {
                        <span class=tw::ROLE_OPT_META>"In list"</span>
                    })}
                    {same_selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5 flex-none" /> })}
                </button>
            </div>
            {has_following.then(|| view! {
                <div class=tw::ROLE_PICKER_SEP aria-hidden="true"></div>
            })}
        }
        .into_any(),
    )
}

fn render_harness_group(
    state: ModelsPanelState,
    role_dto: &ModelRoleDefaultDto,
    slot: RolePickerSlot,
    current_entry: Option<&RoleModelEntryWire>,
    harness: &ModelsSettingsHarnessDto,
    models: &[CuratedModelEntryDto],
    disabled: Memo<bool>,
) -> Option<AnyView> {
    let slot_idx = match slot {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };
    let group_items: Vec<CuratedModelEntryDto> = models
        .iter()
        .filter(|model| {
            if model.harness != harness.id {
                return false;
            }
            let is_current = matches!(
                current_entry,
                Some(RoleModelEntryWire::Specific {
                    harness: cur_h,
                    model_id: cur_id,
                    ..
                }) if cur_h == &model.harness && cur_id == &model.id
            );
            if slot_idx.is_none() {
                harness.allowed
                    && model.enabled
                    && !model.undiscovered
                    && !is_specific_used_elsewhere(
                        &role_dto.entries,
                        None,
                        &model.harness,
                        &model.id,
                    )
            } else {
                (harness.allowed && model.enabled && !model.undiscovered) || is_current
            }
        })
        .cloned()
        .collect();
    if group_items.is_empty() {
        return None;
    }
    let group_label_id = format!(
        "role-grp-{}-{}",
        role_dto.role.as_str(),
        harness.id.as_str()
    );
    let current_cloned = current_entry.cloned();
    let role_cloned = role_dto.clone();
    let display_name = harness.display_name.clone();
    let harness_allowed = harness.allowed;
    Some(
        view! {
            <div class=tw::ROLE_PICKER_LABEL id=group_label_id.clone()>
                {display_name}
            </div>
            <div role="listbox" aria-labelledby=group_label_id>
                {group_items
                    .into_iter()
                    .map(|model| {
                        render_model_option(
                            state,
                            &role_cloned,
                            slot,
                            current_cloned.as_ref(),
                            model,
                            harness_allowed,
                            disabled,
                        )
                    })
                    .collect_view()}
            </div>
        }
        .into_any(),
    )
}

fn render_model_option(
    state: ModelsPanelState,
    role_dto: &ModelRoleDefaultDto,
    slot: RolePickerSlot,
    current_entry: Option<&RoleModelEntryWire>,
    model: CuratedModelEntryDto,
    harness_allowed: bool,
    disabled: Memo<bool>,
) -> AnyView {
    let slot_idx = match slot {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };
    let is_selected = matches!(
        current_entry,
        Some(RoleModelEntryWire::Specific {
            harness: cur_h,
            model_id: cur_id,
            ..
        }) if cur_h == &model.harness && cur_id == &model.id
    );
    let is_dup = slot_idx.is_some()
        && is_specific_used_elsewhere(&role_dto.entries, slot_idx, &model.harness, &model.id);
    let is_hidden = !harness_allowed || !model.enabled || model.undiscovered;
    let role_for_click = role_dto.clone();
    let model_name = model.name.clone();
    view! {
        <button
            type="button"
            role="option"
            data-role-opt="true"
            class=tw::ROLE_OPT
            aria-selected=if is_selected { "true" } else { "false" }
            disabled=move || disabled.get() || is_dup
            on:click=move |_| {
                let next = match slot {
                    RolePickerSlot::Slot(idx) => {
                        set_slot_specific_model(&role_for_click, idx, &model)
                    }
                    RolePickerSlot::Add => {
                        state.ctx().open_popover().set(SettingsPopover::None);
                        append_specific_model(&role_for_click, &model)
                    }
                };
                if let Some(entries) = next {
                    state.save_role_default(role_for_click.role, entries);
                }
            }
        >
            <span class="truncate">{model_name}</span>
            {if is_dup {
                view! { <span class=tw::ROLE_OPT_META>"In list"</span> }.into_any()
            } else if is_hidden {
                view! { <span class=tw::ROLE_OPT_META>"Hidden"</span> }.into_any()
            } else {
                ().into_any()
            }}
            {is_selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5 flex-none" /> })}
        </button>
    }
    .into_any()
}

fn render_effort_section(
    state: ModelsPanelState,
    role_dto: &ModelRoleDefaultDto,
    slot_idx: Option<usize>,
    current_entry: Option<&RoleModelEntryWire>,
    models: &[CuratedModelEntryDto],
    disabled: Memo<bool>,
) -> Option<AnyView> {
    let (
        Some(idx),
        Some(RoleModelEntryWire::Specific {
            harness,
            model_id,
            reasoning_effort,
        }),
    ) = (slot_idx, current_entry)
    else {
        return None;
    };
    let efforts = supported_efforts_for_model(harness, model_id, models);
    let effort_label_id = format!("role-eff-{}-{idx}", role_dto.role.as_str());
    let role_for_effort = role_dto.clone();
    let active_effort = *reasoning_effort;
    let harness_allowed = state
        .harnesses()
        .with_untracked(|harnesses| is_harness_allowed(harnesses, harness));
    Some(
        view! {
            <div class=tw::ROLE_PICKER_SEP aria-hidden="true"></div>
            <div class=tw::ROLE_PICKER_LABEL id=effort_label_id.clone()>"Effort"</div>
            <div class=HSCROLL_ROW>
                <div
                    class=tw::ROLE_EFFORT_ROW
                    role="radiogroup"
                    aria-labelledby=effort_label_id
                >
                    {efforts
                        .into_iter()
                        .map(|effort| {
                            let role_for_click = role_for_effort.clone();
                            let active = effort == active_effort;
                            view! {
                                <button
                                    type="button"
                                    role="radio"
                                    data-role-effort-opt="true"
                                    class=tw::ROLE_EFFORT_BTN
                                    aria-checked=if active { "true" } else { "false" }
                                    disabled=move || disabled.get() || !harness_allowed
                                    on:click=move |_| {
                                        if let Some(entries) =
                                            set_slot_effort(&role_for_click, idx, effort)
                                        {
                                            state.save_role_default(role_for_click.role, entries);
                                        }
                                    }
                                >
                                    {effort_label(effort)}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>
        }
        .into_any(),
    )
}

fn handle_picker_keydown(event: &KeyboardEvent) {
    let key = event.key();
    let vertical = matches!(key.as_str(), "ArrowDown" | "ArrowUp");
    let horizontal = matches!(key.as_str(), "ArrowLeft" | "ArrowRight");
    if !vertical && !horizontal {
        return;
    }
    let Some(target_el) = event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return;
    };
    let item_selector = if vertical {
        "[data-role-opt]:not(:disabled)"
    } else {
        "[data-role-effort-opt]:not(:disabled)"
    };
    let Ok(Some(current)) = target_el.closest(item_selector) else {
        return;
    };
    let Ok(Some(picker)) = current.closest("[data-role-picker]") else {
        return;
    };
    let Ok(node_list) = picker.query_selector_all(item_selector) else {
        return;
    };
    let mut items = Vec::with_capacity(node_list.length() as usize);
    for idx in 0..node_list.length() {
        if let Some(node) = node_list.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
        {
            items.push(el);
        }
    }
    if items.is_empty() {
        return;
    }
    let Some(pos) = items.iter().position(|el| el.is_same_node(Some(&current))) else {
        return;
    };
    let forward = matches!(key.as_str(), "ArrowDown" | "ArrowRight");
    let next_pos = if forward {
        (pos + 1) % items.len()
    } else {
        (pos + items.len() - 1) % items.len()
    };
    if let Some(next_el) = items.get(next_pos) {
        if let Err(err) = next_el.focus() {
            web_sys::console::warn_2(&"role picker option focus failed".into(), &err);
        }
        event.prevent_default();
    }
}
