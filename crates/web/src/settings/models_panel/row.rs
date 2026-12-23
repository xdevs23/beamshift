// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{CuratedModelEntryDto, ModelEntrySourceWire};
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconClose, IconPencil, IconRotateCcw, IconTrash};
use crate::styles::RimTone;

use super::logic::effort_label;
use super::state::ModelsPanelState;

#[component]
pub(super) fn ModelEntryRow(state: ModelsPanelState, entry: CuratedModelEntryDto) -> impl IntoView {
    let is_custom = entry.source == ModelEntrySourceWire::Custom;
    let rename_key = (entry.harness.clone(), entry.id.clone());
    let is_renaming = Memo::new(move |_| {
        !is_custom
            && state
                .renaming_discovered()
                .with(|active| active.as_ref() == Some(&rename_key))
    });
    let controls_disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let harness_label = state.harness_short_label(&entry.harness);
    let source_label = if is_custom { "Custom" } else { "Discovered" };
    let metadata_line = format_model_metadata(&harness_label, &entry);
    let actions_entry = entry.clone();
    let rename_entry = entry.clone();
    let model_name = entry.name;
    let model_id = entry.id;
    let enabled = entry.enabled;

    view! {
        <div
            class="bs-rim-row bs-settings-row !flex-col !items-stretch gap-2"
            data-tone=if enabled { RimTone::Done } else { RimTone::Neutral }.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="flex items-center justify-between gap-3 flex-wrap">
                <div class="bs-settings-row-copy flex-1 min-w-[180px]">
                    <div class="flex items-center gap-2 min-w-0 flex-wrap">
                        <span class="text-[13px] font-[580] text-text-strong truncate">
                            {model_name}
                        </span>
                        <span class=if is_custom { "bs-gauge-pill is-info" } else { "bs-gauge-pill" }>
                            {source_label}
                        </span>
                    </div>
                    <div class="flex items-center gap-1.5 min-w-0 flex-wrap text-[11.4px] text-text-muted">
                        <span class="font-mono text-text-muted truncate max-w-full">
                            {model_id}
                        </span>
                        <span class="text-text-faint" aria-hidden="true">"·"</span>
                        <span class="text-text-faint truncate">{metadata_line}</span>
                    </div>
                </div>

                <ModelRowActions
                    state=state
                    entry=actions_entry
                    controls_disabled=controls_disabled
                />
            </div>

            <Show when=move || is_renaming.get()>
                <DiscoveredRenameBar
                    state=state
                    entry=rename_entry.clone()
                    controls_disabled=controls_disabled
                />
            </Show>
        </div>
    }
}

#[component]
fn ModelRowActions(
    state: ModelsPanelState,
    entry: CuratedModelEntryDto,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let is_custom = entry.source == ModelEntrySourceWire::Custom;
    let toggle_aria = format!("Enable {}", entry.name);
    let toggle_entry = entry.clone();

    view! {
        <div class="flex items-center gap-1.5 flex-none">
            {if is_custom {
                view! {
                    <CustomModelButtons
                        state=state
                        entry=entry.clone()
                        controls_disabled=controls_disabled
                    />
                }
                .into_any()
            } else {
                view! {
                    <DiscoveredModelButtons
                        state=state
                        entry=entry.clone()
                        controls_disabled=controls_disabled
                    />
                }
                .into_any()
            }}

            <div class="bs-seg-well" role="group" aria-label=toggle_aria>
                <button
                    type="button"
                    role="switch"
                    class="bs-seg-btn"
                    aria-checked=if entry.enabled { "true" } else { "false" }
                    disabled=move || controls_disabled.get()
                    on:click=move |_| {
                        if is_custom {
                            state.toggle_custom_enabled(&toggle_entry);
                        } else {
                            state.update_discovered(
                                toggle_entry.harness.clone(),
                                toggle_entry.id.clone(),
                                !toggle_entry.enabled,
                                toggle_entry.display_name_override.clone(),
                                false,
                            );
                        }
                    }
                >
                    {if entry.enabled { "Enabled" } else { "Hidden" }}
                </button>
            </div>
        </div>
    }
}

#[component]
fn CustomModelButtons(
    state: ModelsPanelState,
    entry: CuratedModelEntryDto,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let delete_key = (entry.harness.clone(), entry.id.clone());
    let is_confirming = Memo::new(move |_| {
        state
            .confirm_delete()
            .with(|active| active.as_ref() == Some(&delete_key))
    });
    let edit_entry = entry.clone();
    let delete_harness = entry.harness;
    let delete_model_id = entry.id;

    view! {
        <button
            type="button"
            class="bs-settings-icon-btn !w-7 !h-7"
            title="Edit custom model"
            aria-label="Edit custom model"
            disabled=move || controls_disabled.get()
            on:click=move |_| state.open_edit_form(&edit_entry)
        >
            <IconPencil class="!w-3.5 !h-3.5" />
        </button>
        <button
            type="button"
            class=move || {
                if is_confirming.get() {
                    "bs-ghost-danger is-confirming inline-flex items-center gap-1 h-7 px-2 rounded-lg text-[11.8px] font-[560]"
                } else {
                    "bs-ghost-danger inline-flex items-center justify-center w-7 h-7 rounded-lg"
                }
            }
            title=move || {
                if is_confirming.get() {
                    "Confirm remove custom model"
                } else {
                    "Remove custom model"
                }
            }
            aria-label=move || {
                if is_confirming.get() {
                    "Confirm remove custom model"
                } else {
                    "Remove custom model"
                }
            }
            disabled=move || controls_disabled.get()
            on:click=move |event| {
                event.stop_propagation();
                if is_confirming.get_untracked() {
                    state.delete_custom(delete_harness.clone(), delete_model_id.clone());
                } else {
                    state
                        .confirm_delete()
                        .set(Some((delete_harness.clone(), delete_model_id.clone())));
                }
            }
        >
            <IconTrash class="!w-3.5 !h-3.5" />
            <Show when=move || is_confirming.get()>
                <span>"Remove"</span>
            </Show>
        </button>
    }
}

#[component]
fn DiscoveredModelButtons(
    state: ModelsPanelState,
    entry: CuratedModelEntryDto,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let has_display_override = entry.display_name_override.is_some();
    let rename_entry = entry.clone();

    view! {
        <button
            type="button"
            class="bs-settings-icon-btn !w-7 !h-7"
            title="Override display name"
            aria-label="Override display name"
            disabled=move || controls_disabled.get()
            on:click=move |_| state.start_discovered_rename(&rename_entry)
        >
            <IconPencil class="!w-3.5 !h-3.5" />
        </button>
        {has_display_override.then(|| {
            let reset_harness = entry.harness;
            let reset_id = entry.id;
            let reset_enabled = entry.enabled;
            view! {
                <button
                    type="button"
                    class="bs-settings-icon-btn !w-7 !h-7"
                    title="Reset display name"
                    aria-label="Reset display name"
                    disabled=move || controls_disabled.get()
                    on:click=move |_| {
                        state.update_discovered(
                            reset_harness.clone(),
                            reset_id.clone(),
                            reset_enabled,
                            None,
                            true,
                        );
                    }
                >
                    <IconRotateCcw class="!w-3.5 !h-3.5" />
                </button>
            }
        })}
    }
}

#[component]
fn DiscoveredRenameBar(
    state: ModelsPanelState,
    entry: CuratedModelEntryDto,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let placeholder = entry
        .discovered_name
        .clone()
        .unwrap_or_else(|| entry.id.clone());
    let enter_entry = entry.clone();
    let save_entry = entry;

    view! {
        <div class="flex items-center gap-2 flex-wrap pt-1 border-t border-divider">
            <input
                type="text"
                class="bs-settings-field flex-1 min-w-[160px] !h-8 !text-[12.4px]"
                placeholder=placeholder
                aria-label="Display name override"
                disabled=move || controls_disabled.get()
                prop:value=move || state.rename_draft().get()
                on:input=move |event| state.rename_draft().set(event_target_value(&event))
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Enter" {
                        event.prevent_default();
                        commit_discovered_rename(state, &enter_entry);
                    } else if event.key() == "Escape" {
                        event.prevent_default();
                        state.cancel_discovered_rename();
                    }
                }
            />
            <button
                type="button"
                class="bs-settings-btn-primary !h-8"
                disabled=move || controls_disabled.get()
                on:click=move |_| commit_discovered_rename(state, &save_entry)
            >
                <IconCheck class="!w-3.5 !h-3.5" />
                <span>"Save"</span>
            </button>
            <button
                type="button"
                class="bs-settings-icon-btn !w-8 !h-8"
                aria-label="Cancel rename"
                disabled=move || state.mutating().get()
                on:click=move |_| state.cancel_discovered_rename()
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

fn commit_discovered_rename(state: ModelsPanelState, entry: &CuratedModelEntryDto) {
    let raw = state.rename_draft().get_untracked();
    let trimmed = raw.trim();
    let override_name = (!trimmed.is_empty() && entry.discovered_name.as_deref() != Some(trimmed))
        .then(|| trimmed.to_owned());
    state.update_discovered(
        entry.harness.clone(),
        entry.id.clone(),
        entry.enabled,
        override_name,
        true,
    );
}

fn format_model_metadata(harness_label: &str, entry: &CuratedModelEntryDto) -> String {
    let mut parts = vec![harness_label.to_owned()];
    if let Some(provider) = entry
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(provider.to_owned());
    }
    if let Some(context) = entry
        .context
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(context.to_owned());
    }
    parts.push(format!("Default: {}", effort_label(entry.default_effort)));
    parts.join(" · ")
}
