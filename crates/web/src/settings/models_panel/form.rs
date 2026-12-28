// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ModelsSettingsHarnessDto, ReasoningEffortLevel};
use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconChevronDown, IconClose};
use crate::settings::popover_placement::{
    DEFAULT_POPOVER_MAX_HEIGHT_PX, DEFAULT_POPOVER_MAX_WIDTH_PX, PopoverHorizontalAlign,
    PopoverPlacementConfig, use_popover_placement,
};
use crate::settings::{SettingsPopover, tw};
use crate::styles::{HSCROLL_ROW, RimTone};

use super::logic::{CustomModelFormMode, CustomModelSubmitRequest, effort_label};
use super::state::ModelsPanelState;

#[component]
pub(super) fn CustomModelForm(state: ModelsPanelState) -> impl IntoView {
    let form_ref = NodeRef::<html::Div>::new();
    let slug_input_ref = NodeRef::<html::Input>::new();
    let label_input_ref = NodeRef::<html::Input>::new();

    let is_edit = Memo::new(move |_| {
        state.form().with(|form| {
            form.as_ref()
                .is_some_and(|draft| draft.mode == CustomModelFormMode::Edit)
        })
    });
    let validation = Memo::new(move |_| {
        state.models().with(|existing| {
            state
                .form()
                .with(|form| form.as_ref().map(|draft| draft.build_request(existing)))
        })
    });
    let controls_disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let identity_disabled = Memo::new(move |_| controls_disabled.get() || is_edit.get());
    let popover_open = Memo::new(move |_| {
        matches!(
            state.ctx().open_popover().get(),
            SettingsPopover::ModelFormHarnessPicker | SettingsPopover::ModelFormDefaultEffortPicker
        )
    });

    let focus_form = Effect::new(move |_| {
        let tick = state.form_focus_tick().get();
        if tick == 0 || !state.form().with_untracked(Option::is_some) {
            return;
        }
        let edit_mode = is_edit.get_untracked();
        request_animation_frame(move || {
            if let Some(card) = form_ref.try_get_untracked().flatten() {
                card.scroll_into_view();
            }
            let target = if edit_mode {
                label_input_ref.try_get_untracked().flatten()
            } else {
                slug_input_ref.try_get_untracked().flatten()
            };
            if let Some(input) = target
                && let Err(err) = input.focus()
            {
                web_sys::console::warn_2(&"custom model form focus failed".into(), &err);
            }
        });
    });
    on_cleanup(move || focus_form.stop());

    view! {
        <Show when=move || state.form().with(Option::is_some)>
            <div
                node_ref=form_ref
                class=move || {
                    if popover_open.get() {
                        format!(
                            "{} gap-3 max-w-[740px] overflow-visible z-30",
                            tw::SETTINGS_ROW_COL
                        )
                    } else {
                        format!("{} gap-3 max-w-[740px]", tw::SETTINGS_ROW_COL)
                    }
                }
                data-tone=RimTone::Info.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <FormHeader state=state is_edit=is_edit />
                <FormIdentityFields
                    state=state
                    disabled=identity_disabled
                    slug_input_ref=slug_input_ref
                />
                <FormMetadataFields
                    state=state
                    disabled=controls_disabled
                    label_input_ref=label_input_ref
                />
                <FormSupportedEfforts state=state disabled=controls_disabled />
                <FormFooter
                    state=state
                    disabled=controls_disabled
                    validation=validation
                />
            </div>
        </Show>
    }
}

#[component]
fn FormHeader(state: ModelsPanelState, is_edit: Memo<bool>) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-2">
            <div class="flex flex-col gap-0.5 min-w-0">
                <span class="text-[13px] font-[620] text-text-strong">
                    {move || if is_edit.get() { "Edit custom model" } else { "Add custom model" }}
                </span>
                <span class="text-[11.5px] text-text-muted">
                    "Configure a custom model slug, metadata, and supported reasoning efforts."
                </span>
            </div>
            <button
                type="button"
                class=tw::SETTINGS_ICON_BTN_SM
                aria-label="Close model form"
                disabled=move || state.mutating().get()
                on:click=move |_| state.close_form()
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

#[component]
fn FormIdentityFields(
    state: ModelsPanelState,
    disabled: Memo<bool>,
    slug_input_ref: NodeRef<html::Input>,
) -> impl IntoView {
    view! {
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            <FormHarnessPicker state=state disabled=disabled />
            <div class="flex flex-col gap-1 min-w-0">
                <label
                    for="bs-custom-model-slug"
                    class="text-[11.8px] font-[560] text-text-muted"
                >
                    "Model slug"
                </label>
                <input
                    node_ref=slug_input_ref
                    id="bs-custom-model-slug"
                    type="text"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="provider/model-id"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|form| {
                            form.as_ref().map(|d| d.model_id.clone()).unwrap_or_default()
                        })
                    }
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        state.form().update(|form| {
                            if let Some(draft) = form.as_mut() {
                                draft.model_id = value;
                            }
                        });
                        state.error().set(None);
                    }
                    on:keydown=move |event: KeyboardEvent| {
                        if event.key() == "Enter" {
                            event.prevent_default();
                            state.submit_form();
                        }
                    }
                />
            </div>
        </div>
    }
}

#[component]
fn FormMetadataFields(
    state: ModelsPanelState,
    disabled: Memo<bool>,
    label_input_ref: NodeRef<html::Input>,
) -> impl IntoView {
    view! {
        <div class="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
            <div class="flex flex-col gap-1 min-w-0">
                <label
                    for="bs-custom-model-label"
                    class="text-[11.8px] font-[560] text-text-muted"
                >
                    "Display label"
                </label>
                <input
                    node_ref=label_input_ref
                    id="bs-custom-model-label"
                    type="text"
                    class=tw::SETTINGS_FIELD
                    placeholder="Optional"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|form| {
                            form.as_ref()
                                .map(|d| d.display_name.clone())
                                .unwrap_or_default()
                        })
                    }
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        state.form().update(|form| {
                            if let Some(draft) = form.as_mut() {
                                draft.display_name = value;
                            }
                        });
                    }
                />
            </div>
            <div class="flex flex-col gap-1 min-w-0">
                <label
                    for="bs-custom-model-provider"
                    class="text-[11.8px] font-[560] text-text-muted"
                >
                    "Provider"
                </label>
                <input
                    id="bs-custom-model-provider"
                    type="text"
                    class=tw::SETTINGS_FIELD
                    placeholder="Optional"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|form| {
                            form.as_ref().map(|d| d.provider.clone()).unwrap_or_default()
                        })
                    }
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        state.form().update(|form| {
                            if let Some(draft) = form.as_mut() {
                                draft.provider = value;
                            }
                        });
                    }
                />
            </div>
            <div class="flex flex-col gap-1 min-w-0">
                <label
                    for="bs-custom-model-context"
                    class="text-[11.8px] font-[560] text-text-muted"
                >
                    "Context window"
                </label>
                <input
                    id="bs-custom-model-context"
                    type="text"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="e.g. 1M"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|form| {
                            form.as_ref().map(|d| d.context.clone()).unwrap_or_default()
                        })
                    }
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        state.form().update(|form| {
                            if let Some(draft) = form.as_mut() {
                                draft.context = value;
                            }
                        });
                    }
                />
            </div>
        </div>
    }
}

#[component]
fn FormSupportedEfforts(state: ModelsPanelState, disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <span class="text-[11.8px] font-[560] text-text-muted">
                "Supported reasoning efforts"
            </span>
            <div class=HSCROLL_ROW>
                <div class=tw::SEG_WELL role="group" aria-label="Supported reasoning efforts">
                    {ReasoningEffortLevel::ALL
                        .iter()
                        .copied()
                        .map(|effort| {
                            let is_selected = Memo::new(move |_| {
                                state.form().with(|form| {
                                    form.as_ref()
                                        .is_some_and(|d| d.supported_efforts.contains(&effort))
                                })
                            });
                            view! {
                                <button
                                    type="button"
                                    class=tw::SEG_BTN
                                    aria-pressed=move || if is_selected.get() { "true" } else { "false" }
                                    disabled=move || disabled.get()
                                    on:click=move |_| {
                                        state.form().update(|form| {
                                            if let Some(draft) = form.as_mut() {
                                                draft.toggle_effort(effort);
                                            }
                                        });
                                    }
                                >
                                    {effort_label(effort)}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>
        </div>
    }
}

#[component]
fn FormFooter(
    state: ModelsPanelState,
    disabled: Memo<bool>,
    validation: Memo<Option<Result<CustomModelSubmitRequest, super::logic::CustomModelFormError>>>,
) -> impl IntoView {
    view! {
        <div class="flex items-end justify-between gap-3 flex-wrap">
            <FormDefaultEffortPicker state=state disabled=disabled />
            <div class="flex items-center gap-2">
                <button
                    type="button"
                    class=tw::SETTINGS_BTN
                    disabled=move || state.mutating().get()
                    on:click=move |_| state.close_form()
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=tw::SETTINGS_BTN_PRIMARY
                    disabled=move || {
                        disabled.get() || validation.with(|res| !matches!(res, Some(Ok(_))))
                    }
                    on:click=move |_| state.submit_form()
                >
                    {move || if state.mutating().get() { "Saving…" } else { "Save model" }}
                </button>
            </div>
        </div>

        <Show when=move || {
            state
                .form()
                .with(|form| form.as_ref().is_some_and(|d| !d.model_id.trim().is_empty()))
                && validation.with(|res| matches!(res, Some(Err(_))))
        }>
            <span class="text-[11.6px] text-warn">
                {move || match validation.get() {
                    Some(Err(err)) => err.message(),
                    _ => "",
                }}
            </span>
        </Show>
    }
}

#[component]
fn FormHarnessPicker(state: ModelsPanelState, disabled: Memo<bool>) -> impl IntoView {
    let anchor_ref = NodeRef::<html::Div>::new();
    let selected_label = Memo::new(move |_| {
        state.form().with(|form| {
            form.as_ref().and_then(|d| d.harness.as_ref()).map_or_else(
                || String::from("Select harness"),
                |id| state.harness_display_name(id),
            )
        })
    });

    view! {
        <div class="flex flex-col gap-1 min-w-0">
            <span class="text-[11.8px] font-[560] text-text-muted">"Harness"</span>
            <div node_ref=anchor_ref class="relative w-full">
                <button
                    type="button"
                    class=tw::SETTINGS_PICKER_TRIGGER
                    aria-haspopup="menu"
                    aria-expanded=move || {
                        if state.ctx().open_popover().get() == SettingsPopover::ModelFormHarnessPicker {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    disabled=move || disabled.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        toggle_popover(state, SettingsPopover::ModelFormHarnessPicker);
                    }
                >
                    <span class="truncate">{move || selected_label.get()}</span>
                    <IconChevronDown class="!w-3 !h-3 flex-none" />
                </button>

                <Show when=move || {
                    state.ctx().open_popover().get() == SettingsPopover::ModelFormHarnessPicker
                }>
                    <FormHarnessMenu state=state anchor_ref=anchor_ref />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn FormHarnessMenu(state: ModelsPanelState, anchor_ref: NodeRef<html::Div>) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 200.0,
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
                let current = state
                    .form()
                    .with(|form| form.as_ref().and_then(|d| d.harness.clone()));
                state
                    .harnesses()
                    .get()
                    .into_iter()
                    .map(|entry: ModelsSettingsHarnessDto| {
                        let is_cur = current.as_ref() == Some(&entry.id);
                        let id = entry.id.clone();
                        view! {
                            <button
                                type="button"
                                role="menuitem"
                                class=tw::SETTINGS_MENU_OPT
                                aria-selected=if is_cur { "true" } else { "false" }
                                on:click=move |_| {
                                    state.form().update(|form| {
                                        if let Some(draft) = form.as_mut() {
                                            draft.harness = Some(id.clone());
                                        }
                                    });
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

#[component]
fn FormDefaultEffortPicker(state: ModelsPanelState, disabled: Memo<bool>) -> impl IntoView {
    let anchor_ref = NodeRef::<html::Div>::new();
    let selected_label = Memo::new(move |_| {
        state.form().with(|form| {
            form.as_ref()
                .map_or("Medium", |draft| effort_label(draft.default_effort))
        })
    });
    let has_efforts = Memo::new(move |_| {
        state.form().with(|form| {
            form.as_ref()
                .is_some_and(|d| !d.supported_efforts.is_empty())
        })
    });

    view! {
        <div class="flex flex-col gap-1 w-[180px] max-w-full">
            <span class="text-[11.8px] font-[560] text-text-muted">"Default effort"</span>
            <div node_ref=anchor_ref class="relative w-full">
                <button
                    type="button"
                    class=tw::SETTINGS_PICKER_TRIGGER
                    aria-haspopup="menu"
                    aria-expanded=move || {
                        if state.ctx().open_popover().get()
                            == SettingsPopover::ModelFormDefaultEffortPicker
                        {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    disabled=move || disabled.get() || !has_efforts.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        toggle_popover(state, SettingsPopover::ModelFormDefaultEffortPicker);
                    }
                >
                    <span class="truncate">{move || selected_label.get()}</span>
                    <IconChevronDown class="!w-3 !h-3 flex-none" />
                </button>

                <Show when=move || {
                    state.ctx().open_popover().get()
                        == SettingsPopover::ModelFormDefaultEffortPicker
                }>
                    <FormDefaultEffortMenu state=state anchor_ref=anchor_ref />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn FormDefaultEffortMenu(state: ModelsPanelState, anchor_ref: NodeRef<html::Div>) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 160.0,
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
                let (efforts, current) = state.form().with(|form| {
                    form.as_ref().map_or_else(
                        || (Vec::new(), ReasoningEffortLevel::Medium),
                        |d| (d.supported_efforts.clone(), d.default_effort),
                    )
                });
                efforts
                    .into_iter()
                    .map(|effort| {
                        let is_cur = effort == current;
                        view! {
                            <button
                                type="button"
                                role="menuitem"
                                class=tw::SETTINGS_MENU_OPT
                                aria-selected=if is_cur { "true" } else { "false" }
                                on:click=move |_| {
                                    state.form().update(|form| {
                                        if let Some(draft) = form.as_mut() {
                                            draft.set_default_effort(effort);
                                        }
                                    });
                                    state.ctx().open_popover().set(SettingsPopover::None);
                                }
                            >
                                <span class="flex-1 truncate">{effort_label(effort)}</span>
                                {is_cur.then(|| view! { <IconCheck class="!w-3 !h-3 flex-none" /> })}
                            </button>
                        }
                    })
                    .collect_view()
            }}
        </div>
    }
}

fn toggle_popover(state: ModelsPanelState, target: SettingsPopover) {
    state.confirm_delete().set(None);
    state.ctx().open_popover().update(|open| {
        *open = if *open == target {
            SettingsPopover::None
        } else {
            target
        };
    });
}
