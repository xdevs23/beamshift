// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessConsentEntryDto, ManagerModelDto};
use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconChevronDown};
use crate::settings::SettingsPopover;
use crate::settings::popover_placement::{
    DEFAULT_POPOVER_MAX_HEIGHT_PX, DEFAULT_POPOVER_MAX_WIDTH_PX, PopoverHorizontalAlign,
    PopoverPlacementConfig, use_popover_placement,
};
use crate::styles::RimTone;

use super::logic::{TitleGenDraft, models_for_harness};
use super::state::TitleGenState;

#[component]
pub(super) fn TitleHarnessPickerRow(
    state: TitleGenState,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let selected_label = Memo::new(move |_| {
        state.draft().with(|d| match &d.harness {
            Some(id) => state.ctx().harness_consent().display_name(id),
            None => String::from("Select harness"),
        })
    });
    let harness_blocked = Memo::new(move |_| {
        state.draft().with(|d| {
            d.harness.as_ref().is_some_and(|id| {
                state
                    .allowed_harnesses()
                    .with(|allowed| !allowed.contains(id))
            })
        })
    });
    let allowed_entries = Memo::new(move |_| {
        state.allowed_harnesses().with(|allowed| {
            state.entries().with(|list| {
                list.iter()
                    .filter(|entry| allowed.contains(&entry.harness))
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
    });

    let anchor_ref = NodeRef::<html::Div>::new();

    view! {
        <div
            class="bs-rim-row bs-settings-row flex-wrap"
            data-tone=move || {
                if harness_blocked.get() {
                    RimTone::Warn
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="bs-settings-row-copy">
                <span class="text-[13px] font-[580] text-text-strong">"Harness"</span>
                <span class="text-[11.6px] text-text-muted">
                    {move || if harness_blocked.get() {
                        "Blocked — currently falling back to the conversation's model"
                    } else {
                        "Allowed harness used for title derivation"
                    }}
                </span>
            </div>

            <div node_ref=anchor_ref class="relative w-[220px] max-w-full">
                <button
                    type="button"
                    class="bs-settings-picker-trigger"
                    aria-haspopup="menu"
                    aria-expanded=move || {
                        if state.ctx().open_popover().get() == SettingsPopover::TitleHarnessPicker {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    disabled=move || controls_disabled.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        toggle_popover(state, SettingsPopover::TitleHarnessPicker);
                    }
                >
                    <span class="truncate">{move || selected_label.get()}</span>
                    <IconChevronDown class="!w-3 !h-3 flex-none" />
                </button>

                <Show when=move || state.ctx().open_popover().get() == SettingsPopover::TitleHarnessPicker>
                    <TitleHarnessMenu
                        state=state
                        allowed_entries=allowed_entries
                        anchor_ref=anchor_ref
                    />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn TitleHarnessMenu(
    state: TitleGenState,
    allowed_entries: Memo<Vec<HarnessConsentEntryDto>>,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Right,
            min_width_px: 220.0,
            max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
            max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
        },
    );

    view! {
        <div
            node_ref=popover_ref
            class=move || placement.get().popover_class()
            style:min-width=move || placement.get().min_width_css()
            style:max-width=move || placement.get().max_width_css()
            style:max-height=move || placement.get().max_height_css()
            role="menu"
            on:click=move |event| event.stop_propagation()
        >
            {move || {
                let current = state.draft().with(|d| d.harness.clone());
                allowed_entries
                    .get()
                    .into_iter()
                    .map(|entry| {
                        let is_cur = current.as_ref() == Some(&entry.harness);
                        let harness_id = entry.harness.clone();
                        view! {
                            <button
                                type="button"
                                role="menuitem"
                                class="bs-settings-menu-opt"
                                aria-selected=if is_cur { "true" } else { "false" }
                                on:click=move |_| {
                                    state.with_policy_untracked(|policy| {
                                        state.draft().update(|d| {
                                            d.select_harness(harness_id.clone(), policy);
                                        });
                                    });
                                    state.error().set(None);
                                    state.ctx().open_popover().set(SettingsPopover::None);
                                }
                            >
                                <span class="flex-1 truncate">{entry.display_name}</span>
                                {is_cur.then(|| view! { <IconCheck class="!w-3 !h-3 flex-none" /> })}
                            </button>
                        }
                    })
                    .collect_view()
            }}
        </div>
    }
}

fn format_selected_title_model_label(
    models: &[ManagerModelDto],
    selected_id: Option<String>,
) -> String {
    match selected_id {
        Some(id) => models
            .iter()
            .find(|model| model.id == id)
            .map_or(id, |model| {
                match model
                    .provider
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    Some(provider) => format!("{} ({provider})", model.name),
                    None => model.name.clone(),
                }
            }),
        None => String::from("Select model"),
    }
}

#[component]
pub(super) fn TitleModelPickerRows(
    state: TitleGenState,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let harness_models = Memo::new(move |_| {
        state.draft().with(|d| match &d.harness {
            Some(id) => state.catalog_models().with(|models| {
                models_for_harness(models, id)
                    .into_iter()
                    .cloned()
                    .collect()
            }),
            None => Vec::new(),
        })
    });
    let allowlist_enforced = Memo::new(move |_| state.enforce_allowlist().get());
    let model_blocked = Memo::new(move |_| state.is_selected_model_blocked());
    let use_custom =
        Memo::new(move |_| !allowlist_enforced.get() && state.draft().with(|d| d.use_custom_model));
    let selected_model_label = Memo::new(move |_| {
        if use_custom.get() {
            return String::from("Custom model…");
        }
        let selected_id = state.draft().with(|d| d.catalog_model.clone());
        harness_models.with(|models| format_selected_title_model_label(models, selected_id))
    });

    let anchor_ref = NodeRef::<html::Div>::new();

    view! {
        <div
            class="bs-rim-row bs-settings-row flex-wrap"
            data-tone=move || {
                if model_blocked.get() {
                    RimTone::Warn
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="bs-settings-row-copy">
                <span class="text-[13px] font-[580] text-text-strong">"Model"</span>
                <span class="text-[11.6px] text-text-muted">
                    {move || {
                        if model_blocked.get() {
                            "Blocked by Models policy — currently falling back to the conversation's model"
                        } else if allowlist_enforced.get() {
                            "Enabled model for this harness"
                        } else {
                            "Catalog model for this harness or a custom model slug"
                        }
                    }}
                </span>
            </div>

            <div node_ref=anchor_ref class="relative w-[220px] max-w-full">
                <button
                    type="button"
                    class="bs-settings-picker-trigger"
                    aria-haspopup="menu"
                    aria-expanded=move || {
                        if state.ctx().open_popover().get() == SettingsPopover::TitleModelPicker {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    disabled=move || controls_disabled.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        toggle_popover(state, SettingsPopover::TitleModelPicker);
                    }
                >
                    <span class="truncate">{move || selected_model_label.get()}</span>
                    <IconChevronDown class="!w-3 !h-3 flex-none" />
                </button>

                <Show when=move || state.ctx().open_popover().get() == SettingsPopover::TitleModelPicker>
                    <TitleModelMenu
                        state=state
                        harness_models=harness_models
                        use_custom=use_custom
                        anchor_ref=anchor_ref
                    />
                </Show>
            </div>
        </div>

        <Show when=move || use_custom.get()>
            <TitleCustomModelRow state=state controls_disabled=controls_disabled />
        </Show>
    }
}

#[component]
fn TitleModelMenu(
    state: TitleGenState,
    harness_models: Memo<Vec<ManagerModelDto>>,
    use_custom: Memo<bool>,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Right,
            min_width_px: 240.0,
            max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
            max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
        },
    );

    view! {
        <div
            node_ref=popover_ref
            class=move || placement.get().popover_class()
            style:min-width=move || placement.get().min_width_css()
            style:max-width=move || placement.get().max_width_css()
            style:max-height=move || placement.get().max_height_css()
            role="menu"
            on:click=move |event| event.stop_propagation()
        >
            {move || {
                let allow_custom = !state.enforce_allowlist().get();
                let current_custom = allow_custom && use_custom.get();
                let current_id = state.draft().with(|d| d.catalog_model.clone());
                let models = harness_models.get();
                let empty_allowlist_models = !allow_custom && models.is_empty();
                view! {
                    {models.into_iter().map(|model| {
                        let is_cur = !current_custom && current_id.as_deref() == Some(model.id.as_str());
                        let model_id = model.id.clone();
                        let show_slug = model.name != model.id;
                        let slug_text = model.id.clone();
                        view! {
                            <button
                                type="button"
                                role="menuitem"
                                class="bs-settings-menu-opt"
                                aria-selected=if is_cur { "true" } else { "false" }
                                on:click=move |_| {
                                    state.draft().update(|d| d.select_catalog_model(model_id.clone()));
                                    state.error().set(None);
                                    state.ctx().open_popover().set(SettingsPopover::None);
                                }
                            >
                                <div class="flex flex-col min-w-0 flex-1">
                                    <span class="truncate">{model.name}</span>
                                    {show_slug.then(|| view! {
                                        <span class="text-[11px] font-mono text-text-faint truncate">
                                            {slug_text}
                                        </span>
                                    })}
                                </div>
                                {is_cur.then(|| view! { <IconCheck class="!w-3 !h-3 flex-none" /> })}
                            </button>
                        }
                    }).collect_view()}
                    {empty_allowlist_models.then(|| view! {
                        <div class="px-2.5 py-2 text-[11.5px] text-text-muted">
                            "No models enabled for this harness"
                        </div>
                    })}
                    {allow_custom.then(|| view! {
                        <button
                            type="button"
                            role="menuitem"
                            class="bs-settings-menu-opt"
                            aria-selected=if current_custom { "true" } else { "false" }
                            on:click=move |_| {
                                state.draft().update(TitleGenDraft::select_custom_model);
                                state.error().set(None);
                                state.ctx().open_popover().set(SettingsPopover::None);
                            }
                        >
                            <span class="flex-1 truncate">"Custom model…"</span>
                            {current_custom.then(|| view! { <IconCheck class="!w-3 !h-3 flex-none" /> })}
                        </button>
                    })}
                }
            }}
        </div>
    }
}

#[component]
fn TitleCustomModelRow(state: TitleGenState, controls_disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div
            class="bs-rim-row bs-settings-row flex-wrap"
            data-tone=RimTone::Neutral.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="bs-settings-row-copy">
                <label for="bs-title-custom-model" class="text-[13px] font-[580] text-text-strong">
                    "Custom model slug"
                </label>
                <span class="text-[11.6px] text-text-muted">
                    "Exact model identifier passed to the selected harness"
                </span>
            </div>
            <div class="w-[220px] max-w-full">
                <input
                    id="bs-title-custom-model"
                    type="text"
                    class="bs-settings-field font-mono !text-[12.2px]"
                    placeholder="provider/model-id"
                    disabled=move || controls_disabled.get()
                    prop:value=move || state.draft().with(|d| d.custom_model.clone())
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        state.draft().update(|d| d.custom_model = value);
                        state.error().set(None);
                    }
                    on:keydown=move |event: KeyboardEvent| {
                        if event.key() == "Enter" {
                            event.prevent_default();
                            if state.is_dirty_untracked() {
                                state.save();
                            }
                        }
                    }
                />
            </div>
        </div>
    }
}

fn toggle_popover(state: TitleGenState, target: SettingsPopover) {
    state.ctx().confirm_action().set(None);
    state.ctx().open_popover().update(|open| {
        *open = if *open == target {
            SettingsPopover::None
        } else {
            target
        };
    });
}
