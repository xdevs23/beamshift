// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{CuratedModelEntryDto, HarnessId, ModelEntrySourceWire};
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconClose, IconPencil, IconRotateCcw, IconTrash};
use crate::settings::tw;
use crate::styles::RimTone;

use super::badges::ModelCapabilityBadges;
use super::logic::effort_label;
use super::state::ModelsPanelState;

const GHOST_DANGER_IDLE: &str = "inline-flex items-center justify-center w-7 h-7 rounded-lg text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none),(pointer:coarse)]:min-h-[30px] [@media(hover:none),(pointer:coarse)]:text-danger-text [@media(hover:none),(pointer:coarse)]:opacity-100";

const GHOST_DANGER_CONFIRM: &str = "inline-flex items-center gap-1 h-7 px-2 rounded-lg text-[11.8px] font-semibold text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none),(pointer:coarse)]:min-h-[30px] [@media(hover:none),(pointer:coarse)]:px-2.5 [@media(hover:none),(pointer:coarse)]:opacity-100";

#[component]
pub(super) fn ModelEntryRow(
    state: ModelsPanelState,
    harness: HarnessId,
    model_id: String,
) -> impl IntoView {
    let harness_stored = StoredValue::new(harness);
    let model_id_stored = StoredValue::new(model_id);

    let live_entry = Memo::new(move |_| {
        harness_stored.with_value(|hid| model_id_stored.with_value(|id| state.find_model(hid, id)))
    });
    let is_custom = Memo::new(move |_| {
        live_entry.with(|entry| {
            entry
                .as_ref()
                .is_some_and(|item| item.source == ModelEntrySourceWire::Custom)
        })
    });
    let is_undiscovered = Memo::new(move |_| {
        live_entry.with(|entry| entry.as_ref().is_some_and(|item| item.undiscovered))
    });
    let is_enabled = Memo::new(move |_| {
        live_entry.with(|entry| entry.as_ref().is_some_and(|item| item.enabled))
    });
    let is_renaming = Memo::new(move |_| {
        !is_custom.get()
            && harness_stored.with_value(|hid| {
                model_id_stored.with_value(|id| {
                    state
                        .renaming_discovered()
                        .with(|active| active.as_ref().is_some_and(|(h, m)| h == hid && m == id))
                })
            })
    });
    let controls_disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let metadata_line = Memo::new(move |_| {
        let harness_label = harness_stored.with_value(|hid| state.harness_short_label(hid));
        live_entry.with(|entry| {
            entry
                .as_ref()
                .map(|item| format_model_metadata(&harness_label, item))
                .unwrap_or_default()
        })
    });

    let row_class = format!("{} gap-2", tw::SETTINGS_ROW_COL);

    view! {
        <div
            class=row_class
            data-tone=move || {
                if is_undiscovered.get() {
                    RimTone::Warn
                } else if is_enabled.get() {
                    RimTone::Done
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="flex items-center justify-between gap-3 flex-wrap">
                <ModelRowSummary
                    model_id=model_id_stored
                    live_entry=live_entry
                    is_custom=is_custom
                    is_undiscovered=is_undiscovered
                    metadata_line=metadata_line
                />

                <ModelRowActions
                    state=state
                    harness=harness_stored
                    model_id=model_id_stored
                    live_entry=live_entry
                    is_custom=is_custom
                    is_enabled=is_enabled
                    controls_disabled=controls_disabled
                />
            </div>

            <Show when=move || is_renaming.get()>
                <DiscoveredRenameBar
                    state=state
                    harness=harness_stored
                    model_id=model_id_stored
                    live_entry=live_entry
                    controls_disabled=controls_disabled
                />
            </Show>
        </div>
    }
}

#[component]
fn ModelRowSummary(
    model_id: StoredValue<String>,
    live_entry: Memo<Option<CuratedModelEntryDto>>,
    is_custom: Memo<bool>,
    is_undiscovered: Memo<bool>,
    metadata_line: Memo<String>,
) -> impl IntoView {
    let copy_class = format!("{} flex-1 min-w-[180px]", tw::SETTINGS_ROW_COPY);
    view! {
        <div class=copy_class>
            <div class="flex items-center gap-2 min-w-0 flex-wrap">
                <span class="text-[13px] font-[580] text-text-strong truncate">
                    {move || {
                        live_entry.with(|entry| {
                            entry
                                .as_ref()
                                .map(|item| item.name.clone())
                                .unwrap_or_default()
                        })
                    }}
                </span>
                <span class=move || {
                    if is_custom.get() {
                        tw::GAUGE_PILL_INFO
                    } else {
                        tw::GAUGE_PILL
                    }
                }>
                    {move || if is_custom.get() { "Custom" } else { "Discovered" }}
                </span>
                <Show when=move || is_undiscovered.get()>
                    <span class=tw::GAUGE_PILL>"Not currently discovered"</span>
                </Show>
            </div>
            <div class="flex items-center gap-1.5 min-w-0 flex-wrap text-[11.4px] text-text-muted">
                <span class="font-mono text-text-muted truncate max-w-full">
                    {move || model_id.get_value()}
                </span>
                <span class="text-text-faint" aria-hidden="true">"·"</span>
                <span class="text-text-faint truncate">{move || metadata_line.get()}</span>
            </div>
            <ModelCapabilityBadges live_entry=live_entry />
        </div>
    }
}

#[component]
fn ModelRowActions(
    state: ModelsPanelState,
    harness: StoredValue<HarnessId>,
    model_id: StoredValue<String>,
    live_entry: Memo<Option<CuratedModelEntryDto>>,
    is_custom: Memo<bool>,
    is_enabled: Memo<bool>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let toggle_aria = Memo::new(move |_| {
        live_entry.with(|entry| {
            let name = entry.as_ref().map_or("", |item| item.name.as_str());
            format!("Enable {name}")
        })
    });

    view! {
        <div class="flex items-center gap-1.5 flex-none">
            <Show
                when=move || is_custom.get()
                fallback=move || {
                    view! {
                        <DiscoveredModelButtons
                            state=state
                            harness=harness
                            model_id=model_id
                            live_entry=live_entry
                            controls_disabled=controls_disabled
                        />
                    }
                }
            >
                <CustomModelButtons
                    state=state
                    harness=harness
                    model_id=model_id
                    controls_disabled=controls_disabled
                />
            </Show>

            <div class=tw::SEG_WELL role="group" aria-label=move || toggle_aria.get()>
                <button
                    type="button"
                    role="switch"
                    class=tw::SEG_BTN
                    aria-checked=move || if is_enabled.get() { "true" } else { "false" }
                    disabled=move || controls_disabled.get()
                    on:click=move |_| {
                        let current = harness.with_value(|hid| {
                            model_id.with_value(|id| state.find_model_untracked(hid, id))
                        });
                        let Some(entry) = current else {
                            return;
                        };
                        if entry.source == ModelEntrySourceWire::Custom {
                            state.toggle_custom_enabled(&entry);
                        } else {
                            state.update_discovered(
                                entry.harness,
                                entry.id,
                                Some(!entry.enabled),
                                entry.display_name_override,
                                false,
                            );
                        }
                    }
                >
                    {move || if is_enabled.get() { "Enabled" } else { "Hidden" }}
                </button>
            </div>
        </div>
    }
}

#[component]
fn CustomModelButtons(
    state: ModelsPanelState,
    harness: StoredValue<HarnessId>,
    model_id: StoredValue<String>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let is_confirming = Memo::new(move |_| {
        harness.with_value(|hid| {
            model_id.with_value(|id| {
                state
                    .confirm_delete()
                    .with(|active| active.as_ref().is_some_and(|(h, m)| h == hid && m == id))
            })
        })
    });

    view! {
        <button
            type="button"
            class=tw::SETTINGS_ICON_BTN_SM
            title="Edit custom model"
            aria-label="Edit custom model"
            disabled=move || controls_disabled.get()
            on:click=move |_| {
                let current = harness.with_value(|hid| {
                    model_id.with_value(|id| state.find_model_untracked(hid, id))
                });
                if let Some(entry) = current {
                    state.open_edit_form(&entry);
                }
            }
        >
            <IconPencil class="!w-3.5 !h-3.5" />
        </button>
        <button
            type="button"
            class=move || {
                if is_confirming.get() {
                    GHOST_DANGER_CONFIRM
                } else {
                    GHOST_DANGER_IDLE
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
                let hid = harness.get_value();
                let id = model_id.get_value();
                if is_confirming.get_untracked() {
                    state.delete_custom(hid, id);
                } else {
                    state.confirm_delete().set(Some((hid, id)));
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
    harness: StoredValue<HarnessId>,
    model_id: StoredValue<String>,
    live_entry: Memo<Option<CuratedModelEntryDto>>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let has_override = Memo::new(move |_| {
        live_entry.with(|entry| entry.as_ref().is_some_and(|item| item.has_override))
    });
    let is_undiscovered = Memo::new(move |_| {
        live_entry.with(|entry| entry.as_ref().is_some_and(|item| item.undiscovered))
    });

    view! {
        <button
            type="button"
            class=tw::SETTINGS_ICON_BTN_SM
            title="Override display name"
            aria-label="Override display name"
            disabled=move || controls_disabled.get()
            on:click=move |_| {
                let current = harness.with_value(|hid| {
                    model_id.with_value(|id| state.find_model_untracked(hid, id))
                });
                if let Some(entry) = current {
                    state.start_discovered_rename(&entry);
                }
            }
        >
            <IconPencil class="!w-3.5 !h-3.5" />
        </button>
        <Show when=move || has_override.get()>
            <button
                type="button"
                class=tw::SETTINGS_ICON_BTN_SM
                title=move || {
                    if is_undiscovered.get() {
                        "Remove override"
                    } else {
                        "Reset to policy default"
                    }
                }
                aria-label=move || {
                    if is_undiscovered.get() {
                        "Remove override"
                    } else {
                        "Reset to policy default"
                    }
                }
                disabled=move || controls_disabled.get()
                on:click=move |_| {
                    state.reset_discovered_override(harness.get_value(), model_id.get_value());
                }
            >
                <Show
                    when=move || is_undiscovered.get()
                    fallback=|| view! { <IconRotateCcw class="!w-3.5 !h-3.5" /> }
                >
                    <IconTrash class="!w-3.5 !h-3.5" />
                </Show>
            </button>
        </Show>
    }
}

#[component]
fn DiscoveredRenameBar(
    state: ModelsPanelState,
    harness: StoredValue<HarnessId>,
    model_id: StoredValue<String>,
    live_entry: Memo<Option<CuratedModelEntryDto>>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    let placeholder = Memo::new(move |_| {
        live_entry.with(|entry| {
            entry
                .as_ref()
                .and_then(|item| item.discovered_name.clone())
                .unwrap_or_else(|| model_id.get_value())
        })
    });

    view! {
        <div class="flex items-center gap-2 flex-wrap pt-1 border-t border-divider">
            <input
                type="text"
                class=tw::SETTINGS_FIELD_INLINE_RENAME
                placeholder=move || placeholder.get()
                aria-label="Display name override"
                disabled=move || controls_disabled.get()
                prop:value=move || state.rename_draft().get()
                on:input=move |event| state.rename_draft().set(event_target_value(&event))
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Enter" {
                        event.prevent_default();
                        commit_discovered_rename(state, harness, model_id);
                    } else if event.key() == "Escape" {
                        event.prevent_default();
                        event.stop_propagation();
                        state.cancel_discovered_rename();
                    }
                }
            />
            <button
                type="button"
                class=tw::SETTINGS_BTN_PRIMARY_SM
                disabled=move || controls_disabled.get()
                on:click=move |_| commit_discovered_rename(state, harness, model_id)
            >
                <IconCheck class="!w-3.5 !h-3.5" />
                <span>"Save"</span>
            </button>
            <button
                type="button"
                class=tw::SETTINGS_ICON_BTN_MD
                aria-label="Cancel rename"
                disabled=move || state.mutating().get()
                on:click=move |_| state.cancel_discovered_rename()
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

fn commit_discovered_rename(
    state: ModelsPanelState,
    harness: StoredValue<HarnessId>,
    model_id: StoredValue<String>,
) {
    let current =
        harness.with_value(|hid| model_id.with_value(|id| state.find_model_untracked(hid, id)));
    let Some(entry) = current else {
        return;
    };
    let raw = state.rename_draft().get_untracked();
    let trimmed = raw.trim();
    let override_name = (!trimmed.is_empty() && entry.discovered_name.as_deref() != Some(trimmed))
        .then(|| trimmed.to_owned());
    state.update_discovered(
        entry.harness,
        entry.id,
        entry.enabled_override,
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
    if !entry.undiscovered {
        parts.push(format!("Default: {}", effort_label(entry.default_effort)));
    }
    parts.join(" · ")
}
