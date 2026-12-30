// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ModelRoleWire, ReasoningEffortLevel, RoleModelEntryWire};
use leptos::html;
use leptos::prelude::*;

use crate::icons::IconChevronDown;
use crate::manager::pickers::{
    EffortMeter, EffortPickerPopover, effort_dial_spec, effort_label as picker_effort_label,
    effort_short_label as picker_effort_short_label,
};
use crate::settings::SettingsPopover;
use crate::settings::popover_placement::{
    PopoverHorizontalAlign, PopoverPlacement, PopoverPlacementConfig, use_popover_placement,
};

use super::super::state::ModelsPanelState;
use super::logic::{SlotEffortInfo, set_slot_effort, slot_effort_info};
use super::picker::attach_trigger_focus_restore;
use super::tw;

const ROLE_EFFORT_POPOVER_CONFIG: PopoverPlacementConfig = PopoverPlacementConfig {
    preferred_align: PopoverHorizontalAlign::Left,
    min_width_px: 220.0,
    max_width_px: 296.0,
    max_height_px: 320.0,
};

const fn effort_placement_class(placement: PopoverPlacement) -> &'static str {
    match (placement.is_upward(), placement.align()) {
        (false, PopoverHorizontalAlign::Left) => tw::EFFORT_POPOVER_DOWN_LEFT,
        (false, PopoverHorizontalAlign::Right) => tw::EFFORT_POPOVER_DOWN_RIGHT,
        (true, PopoverHorizontalAlign::Left) => tw::EFFORT_POPOVER_UP_LEFT,
        (true, PopoverHorizontalAlign::Right) => tw::EFFORT_POPOVER_UP_RIGHT,
    }
}

#[component]
pub(super) fn RoleEffortTrigger(
    state: ModelsPanelState,
    role: ModelRoleWire,
    index: usize,
    role_label: Memo<String>,
    effort_info: Memo<Option<SlotEffortInfo>>,
    effort_picker_open: Memo<bool>,
    disabled: Memo<bool>,
) -> impl IntoView {
    let anchor_ref = NodeRef::<html::Div>::new();
    let trigger_ref = NodeRef::<html::Button>::new();
    attach_trigger_focus_restore(
        state,
        effort_picker_open,
        trigger_ref,
        "effort trigger focus restore failed",
    );

    view! {
        <Show when=move || effort_info.with(Option::is_some)>
            <div node_ref=anchor_ref class=tw::ROLE_EFFORT_ANCHOR>
                <button
                    node_ref=trigger_ref
                    type="button"
                    class=tw::ROLE_EFFORT_TRIGGER
                    aria-haspopup="menu"
                    aria-expanded=move || if effort_picker_open.get() { "true" } else { "false" }
                    aria-label=move || {
                        let eff = effort_info.with(|info| {
                            info.as_ref()
                                .map_or("", |spec| picker_effort_label(spec.selected_effort))
                        });
                        format!(
                            "{} priority {} reasoning effort: {eff}",
                            role_label.get(),
                            index + 1
                        )
                    }
                    disabled=move || {
                        disabled.get()
                            || effort_info
                                .with(|info| info.as_ref().is_none_or(|spec| !spec.harness_allowed))
                    }
                    on:click=move |event| {
                        event.stop_propagation();
                        let target = SettingsPopover::RoleEffortPicker(role, index);
                        let pop = state.ctx().open_popover();
                        if pop.get_untracked() == target {
                            pop.set(SettingsPopover::None);
                        } else {
                            pop.set(target);
                        }
                    }
                >
                    {move || {
                        effort_info.with(|info| {
                            info.as_ref().map(|spec| {
                                let dial =
                                    effort_dial_spec(spec.selected_effort, &spec.supported_efforts);
                                view! { <EffortMeter spec=dial /> }
                            })
                        })
                    }}
                    <span class="max-sm:hidden">
                        {move || {
                            effort_info.with(|info| {
                                info.as_ref()
                                    .map_or("", |spec| picker_effort_label(spec.selected_effort))
                            })
                        }}
                    </span>
                    <span class="hidden max-sm:inline">
                        {move || {
                            effort_info.with(|info| {
                                info.as_ref().map_or("", |spec| {
                                    picker_effort_short_label(spec.selected_effort)
                                })
                            })
                        }}
                    </span>
                    <IconChevronDown class=tw::ROLE_CARET />
                </button>

                <Show when=move || effort_picker_open.get()>
                    <RoleEffortPicker
                        state=state
                        role=role
                        index=index
                        effort_info=effort_info
                        anchor_ref=anchor_ref
                    />
                </Show>
            </div>
        </Show>
    }
}

fn commit_slot_effort(
    state: ModelsPanelState,
    role: ModelRoleWire,
    index: usize,
    effort: ReasoningEffortLevel,
) {
    state.ctx().open_popover().set(SettingsPopover::None);
    if !state.can_manage().get_untracked() || state.mutating().get_untracked() {
        return;
    }
    let Some(current) = state.find_role_default_untracked(role) else {
        return;
    };
    let Some(entry) = current.entries.get(index) else {
        return;
    };
    let consent = state.ctx().harness_consent();
    let consent_allowed = match entry {
        RoleModelEntryWire::Specific { harness, .. } => {
            !consent.is_loaded_untracked() || consent.is_allowed_untracked(harness)
        }
        RoleModelEntryWire::SameAsConversation | RoleModelEntryWire::Unknown => false,
    };
    if !consent_allowed {
        return;
    }
    let live = state.models().with_untracked(|models| {
        state
            .harnesses()
            .with_untracked(|harnesses| slot_effort_info(entry, models, harnesses))
    });
    let Some(spec) = live else {
        return;
    };
    if !spec.harness_allowed || !spec.supported_efforts.contains(&effort) {
        return;
    }
    if let Some(entries) = set_slot_effort(&current, index, effort) {
        state.save_role_default(role, entries);
    }
}

#[component]
fn RoleEffortPicker(
    state: ModelsPanelState,
    role: ModelRoleWire,
    index: usize,
    effort_info: Memo<Option<SlotEffortInfo>>,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(anchor_ref, popover_ref, ROLE_EFFORT_POPOVER_CONFIG);
    let placement_class =
        Signal::derive(move || effort_placement_class(placement.get()).to_owned());

    let is_valid = Memo::new(move |_| {
        let consent = state.ctx().harness_consent();
        let entry_allowed = state
            .find_role_default(role)
            .and_then(|dto| dto.entries.get(index).cloned())
            .is_some_and(|entry| match entry {
                RoleModelEntryWire::Specific { harness, .. } => {
                    !consent.is_loaded() || consent.is_allowed(&harness)
                }
                RoleModelEntryWire::SameAsConversation | RoleModelEntryWire::Unknown => false,
            });
        entry_allowed
            && effort_info.with(|info| {
                info.as_ref()
                    .is_some_and(|spec| spec.harness_allowed && !spec.supported_efforts.is_empty())
            })
    });

    let close_if_invalid = Effect::new(move |_| {
        if !is_valid.get() {
            state.ctx().open_popover().set(SettingsPopover::None);
        }
    });
    on_cleanup(move || close_if_invalid.stop());

    let model_name = Signal::derive(move || {
        effort_info.with(|info| {
            info.as_ref()
                .map(|spec| spec.model_name.clone())
                .unwrap_or_default()
        })
    });
    let default_effort = Signal::derive(move || {
        effort_info.with(|info| {
            info.as_ref()
                .map_or(ReasoningEffortLevel::Medium, |spec| spec.default_effort)
        })
    });
    let supported_efforts = Signal::derive(move || {
        effort_info.with(|info| {
            info.as_ref()
                .map(|spec| spec.supported_efforts.clone())
                .unwrap_or_default()
        })
    });
    let selected_effort = Signal::derive(move || {
        effort_info.with(|info| {
            info.as_ref()
                .map_or(ReasoningEffortLevel::Medium, |spec| spec.selected_effort)
        })
    });

    let on_select = Callback::new(move |effort: ReasoningEffortLevel| {
        commit_slot_effort(state, role, index, effort);
    });
    let on_close = Callback::new(move |()| {
        state.ctx().open_popover().set(SettingsPopover::None);
    });

    view! {
        <Show when=move || is_valid.get()>
            <div
                class="contents"
                style:--role-pop-max-h=move || placement.get().max_height_css()
                style:--role-pop-max-w=move || placement.get().max_width_css()
            >
                <EffortPickerPopover
                    model_name=model_name
                    default_effort=default_effort
                    supported_efforts=supported_efforts
                    selected_effort=selected_effort
                    on_select=on_select
                    on_close=on_close
                    placement_class=placement_class
                    container_ref=popover_ref
                />
            </div>
        </Show>
    }
}
