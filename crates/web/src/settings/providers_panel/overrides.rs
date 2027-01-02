// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::Modality;
use leptos::prelude::*;

use crate::icons::{IconChevronDown, IconChevronRight};
use crate::settings::tw;

use super::state::ProvidersPanelState;

#[component]
pub(super) fn ProviderDeclaredOverrides(
    state: ProvidersPanelState,
    disabled: Memo<bool>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| {
        state
            .form()
            .with(|f| f.as_ref().is_some_and(|d| d.sections.declared_overrides))
    });
    view! {
        <div class="flex flex-col gap-2 pt-1 border-t border-divider">
            <button
                type="button"
                class="inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong cursor-pointer self-start max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11"
                aria-expanded=move || if expanded.get() { "true" } else { "false" }
                on:click=move |_| {
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut() {
                            d.sections.declared_overrides = !d.sections.declared_overrides;
                        }
                    });
                }
            >
                <Show
                    when=move || expanded.get()
                    fallback=|| view! { <IconChevronRight class="!w-3.5 !h-3.5" /> }
                >
                    <IconChevronDown class="!w-3.5 !h-3.5" />
                </Show>
                <span>"Capability overrides (optional)"</span>
            </button>

            <Show when=move || expanded.get()>
                <div class="flex flex-col gap-2.5 pl-1">
                    <div class="flex items-center gap-1.5 flex-wrap">
                        <DeclaredModalityToggles state=state disabled=disabled />
                        <DeclaredFeatureToggles state=state disabled=disabled />
                    </div>
                    <DeclaredLimitInputs state=state disabled=disabled />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn DeclaredModalityToggles(state: ProvidersPanelState, disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div class=tw::SEG_WELL role="group" aria-label="Declared input modalities">
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().is_some_and(|d| d.declared_modalities.contains(&Modality::Image))) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() { d.toggle_modality(Modality::Image); });
                }
            >
                "Vision"
            </button>
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().is_some_and(|d| d.declared_modalities.contains(&Modality::Document))) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() { d.toggle_modality(Modality::Document); });
                }
            >
                "PDF"
            </button>
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().is_some_and(|d| d.declared_modalities.contains(&Modality::Audio))) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() { d.toggle_modality(Modality::Audio); });
                }
            >
                "Audio"
            </button>
        </div>
    }
}

#[component]
fn DeclaredFeatureToggles(state: ProvidersPanelState, disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div class=tw::SEG_WELL role="group" aria-label="Declared features">
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().and_then(|d| d.declared_tool_calls) == Some(true)) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() {
                        d.declared_tool_calls = if d.declared_tool_calls == Some(true) { None } else { Some(true) };
                        d.declared_overrides_dirty = true;
                    });
                }
            >
                "Tool calls"
            </button>
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().and_then(|d| d.declared_structured_output) == Some(true)) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() {
                        d.declared_structured_output = if d.declared_structured_output == Some(true) { None } else { Some(true) };
                        d.declared_overrides_dirty = true;
                    });
                }
            >
                "Structured JSON"
            </button>
            <button
                type="button"
                class=tw::SEG_BTN
                disabled=move || disabled.get()
                aria-pressed=move || {
                    if state.form().with(|f| f.as_ref().and_then(|d| d.declared_reasoning) == Some(true)) { "true" } else { "false" }
                }
                on:click=move |_| {
                    state.form().update(|s| if let Some(d) = s.as_mut() {
                        d.declared_reasoning = if d.declared_reasoning == Some(true) { None } else { Some(true) };
                        d.declared_overrides_dirty = true;
                    });
                }
            >
                "Reasoning"
            </button>
        </div>
    }
}

#[component]
fn DeclaredLimitInputs(state: ProvidersPanelState, disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Context window tokens"</span>
                <input
                    type="text"
                    inputmode="numeric"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="128000"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.declared_context_window.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|s| if let Some(d) = s.as_mut() {
                            d.declared_context_window = val;
                            d.declared_overrides_dirty = true;
                        });
                    }
                />
            </label>
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Max images per request"</span>
                <input
                    type="text"
                    inputmode="numeric"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="8"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.declared_max_images.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|s| if let Some(d) = s.as_mut() {
                            d.declared_max_images = val;
                            d.declared_overrides_dirty = true;
                        });
                    }
                />
            </label>
        </div>
    }
}
