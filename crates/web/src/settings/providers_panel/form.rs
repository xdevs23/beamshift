// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderKind, WireFormat};
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconClose};
use crate::settings::tw;
use crate::styles::RimTone;

use super::headers::ProviderCustomHeaders;
use super::logic::ProviderFormMode;
use super::overrides::ProviderDeclaredOverrides;
use super::state::ProvidersPanelState;

#[component]
pub(super) fn ProviderForm(state: ProvidersPanelState) -> impl IntoView {
    let form_ref = NodeRef::<html::Form>::new();
    let display_name_ref = NodeRef::<html::Input>::new();
    let is_open = Memo::new(move |_| state.form().with(Option::is_some));
    let is_edit = Memo::new(move |_| {
        state
            .form()
            .with(|f| matches!(f.as_ref().map(|d| &d.mode), Some(ProviderFormMode::Edit(_))))
    });
    let disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let card_class = format!("{} gap-3 max-w-[740px]", tw::SETTINGS_ROW_COL);

    let focus_form = Effect::new(move |_| {
        let tick = state.form_focus_tick().get();
        if tick == 0 || !state.form().with_untracked(Option::is_some) {
            return;
        }
        request_animation_frame(move || {
            if let Some(card) = form_ref.try_get_untracked().flatten() {
                card.scroll_into_view();
            }
            if let Some(input) = display_name_ref.try_get_untracked().flatten()
                && let Err(err) = input.focus()
            {
                web_sys::console::warn_2(&"provider form focus failed".into(), &err);
            }
        });
    });
    on_cleanup(move || focus_form.stop());

    view! {
        <Show when=move || is_open.get()>
            <form
                node_ref=form_ref
                class=card_class.clone()
                data-tone=RimTone::Info.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
                on:submit=move |event| {
                    event.prevent_default();
                    state.submit_form();
                }
            >
                <div class="flex items-center justify-between gap-2">
                    <span class="text-[13.5px] font-[600] text-text-strong">
                        {move || if is_edit.get() { "Edit provider" } else { "Add provider" }}
                    </span>
                    <button
                        type="button"
                        class=tw::SETTINGS_ICON_BTN_SM
                        aria-label="Close provider form"
                        disabled=move || state.mutating().get()
                        on:click=move |_| state.form().set(None)
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>

                <ProviderTypeSelector state=state disabled=disabled is_edit=is_edit />
                <ProviderIdentityFields
                    state=state
                    disabled=disabled
                    is_edit=is_edit
                    display_name_ref=display_name_ref
                />
                <ProviderApiKeyField state=state disabled=disabled is_edit=is_edit />
                <ProviderWireFormatField state=state disabled=disabled />
                <ProviderCustomHeaders state=state disabled=disabled />
                <ProviderDeclaredOverrides state=state disabled=disabled />

                <div class="flex items-center justify-end gap-2 pt-1 border-t border-divider">
                    <button
                        type="button"
                        class=tw::SETTINGS_BTN
                        disabled=move || state.mutating().get()
                        on:click=move |_| state.form().set(None)
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class=tw::SETTINGS_BTN_PRIMARY
                        disabled=move || disabled.get()
                    >
                        <IconCheck class="!w-3.5 !h-3.5" />
                        <span>{move || if is_edit.get() { "Save provider" } else { "Create provider" }}</span>
                    </button>
                </div>
            </form>
        </Show>
    }
}

#[component]
fn ProviderTypeSelector(
    state: ProvidersPanelState,
    disabled: Memo<bool>,
    is_edit: Memo<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || !is_edit.get()>
            <div class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Provider type"</span>
                <div class=tw::SEG_WELL role="radiogroup" aria-label="Provider type">
                    <button
                        type="button"
                        role="radio"
                        class=tw::SEG_BTN
                        disabled=move || disabled.get()
                        aria-checked=move || {
                            if state.form().with(|f| f.as_ref().is_some_and(|d| d.kind == ProviderKind::OpenRouter)) {
                                "true"
                            } else {
                                "false"
                            }
                        }
                        on:click=move |_| {
                            state.form().update(|slot| {
                                if let Some(d) = slot.as_mut() {
                                    d.set_kind(ProviderKind::OpenRouter);
                                }
                            });
                        }
                    >
                        "OpenRouter"
                    </button>
                    <button
                        type="button"
                        role="radio"
                        class=tw::SEG_BTN
                        disabled=move || disabled.get()
                        aria-checked=move || {
                            if state.form().with(|f| f.as_ref().is_some_and(|d| d.kind == ProviderKind::OpenAiCompatible)) {
                                "true"
                            } else {
                                "false"
                            }
                        }
                        on:click=move |_| {
                            state.form().update(|slot| {
                                if let Some(d) = slot.as_mut() {
                                    d.set_kind(ProviderKind::OpenAiCompatible);
                                }
                            });
                        }
                    >
                        "OpenAI-compatible"
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn ProviderIdentityFields(
    state: ProvidersPanelState,
    disabled: Memo<bool>,
    is_edit: Memo<bool>,
    display_name_ref: NodeRef<html::Input>,
) -> impl IntoView {
    view! {
        <div class="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Display name"</span>
                <input
                    node_ref=display_name_ref
                    type="text"
                    class=tw::SETTINGS_FIELD
                    placeholder="OpenRouter"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.display_name.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|slot| {
                            if let Some(d) = slot.as_mut() {
                                d.display_name = val;
                            }
                        });
                    }
                />
            </label>
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Instance ID (optional)"</span>
                <input
                    type="text"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="openrouter"
                    disabled=move || disabled.get() || is_edit.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.id.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|slot| {
                            if let Some(d) = slot.as_mut() {
                                d.id = val;
                            }
                        });
                    }
                />
            </label>
        </div>

        <label class="flex flex-col gap-1">
            <span class="text-[11.5px] font-medium text-text-muted">"Base URL"</span>
            <input
                type="url"
                class=tw::SETTINGS_FIELD_MONO
                placeholder="https://openrouter.ai/api/v1"
                disabled=move || disabled.get()
                prop:value=move || {
                    state.form().with(|f| f.as_ref().map(|d| d.base_url.clone()).unwrap_or_default())
                }
                on:input=move |event| {
                    let val = event_target_value(&event);
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut() {
                            d.base_url = val;
                        }
                    });
                }
            />
        </label>
    }
}

#[component]
fn ProviderApiKeyField(
    state: ProvidersPanelState,
    disabled: Memo<bool>,
    is_edit: Memo<bool>,
) -> impl IntoView {
    let has_existing_key = Memo::new(move |_| {
        state
            .form()
            .with(|f| f.as_ref().is_some_and(|d| d.api_key_state.has_saved_key()))
    });
    let clear_api_key = Memo::new(move |_| {
        state
            .form()
            .with(|f| f.as_ref().is_some_and(|d| d.api_key_state.is_clearing()))
    });
    let placeholder = Memo::new(move |_| {
        state.form().with(|f| {
            f.as_ref().map_or_else(
                || String::from("Enter API key"),
                |d| d.api_key_state.placeholder(),
            )
        })
    });

    view! {
        <div class="flex flex-col gap-1">
            <div class="flex items-center justify-between gap-2">
                <span class="text-[11.5px] font-medium text-text-muted">"API key (write-only)"</span>
                <Show when=move || is_edit.get() && has_existing_key.get()>
                    <button
                        type="button"
                        class="inline-flex items-center justify-center px-1.5 rounded-md max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 text-[11.5px] font-medium text-text-muted hover:text-danger-text focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none cursor-pointer"
                        disabled=move || disabled.get()
                        on:click=move |_| {
                            state.form().update(|slot| {
                                if let Some(d) = slot.as_mut() {
                                    d.api_key_state.toggle_clear();
                                    if d.api_key_state.is_clearing() {
                                        d.api_key_input.clear();
                                    }
                                }
                            });
                        }
                    >
                        {move || if clear_api_key.get() { "Keep saved key" } else { "Remove saved key" }}
                    </button>
                </Show>
            </div>
            <input
                type="password"
                autocomplete="new-password"
                class=tw::SETTINGS_FIELD_MONO
                placeholder=move || placeholder.get()
                disabled=move || disabled.get() || clear_api_key.get()
                prop:value=move || {
                    state.form().with(|f| f.as_ref().map(|d| d.api_key_input.clone()).unwrap_or_default())
                }
                on:input=move |event| {
                    let val = event_target_value(&event);
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut() {
                            d.api_key_input = val;
                        }
                    });
                }
            />
        </div>
    }
}

#[component]
fn ProviderWireFormatField(state: ProvidersPanelState, disabled: Memo<bool>) -> impl IntoView {
    let selected = Memo::new(move |_| {
        state
            .form()
            .with(|f| f.as_ref().and_then(|d| d.default_wire_format))
    });
    view! {
        <div class="flex flex-col gap-1">
            <span class="text-[11.5px] font-medium text-text-muted">"Preferred wire format"</span>
            <div class=tw::SEG_WELL role="radiogroup" aria-label="Preferred wire format">
                <button
                    type="button"
                    role="radio"
                    class=tw::SEG_BTN
                    disabled=move || disabled.get()
                    aria-checked=move || if selected.get().is_none() { "true" } else { "false" }
                    on:click=move |_| set_wire_format(state, None)
                >
                    "Auto"
                </button>
                <button
                    type="button"
                    role="radio"
                    class=tw::SEG_BTN
                    disabled=move || disabled.get()
                    aria-checked=move || if selected.get() == Some(WireFormat::ChatCompletions) { "true" } else { "false" }
                    on:click=move |_| set_wire_format(state, Some(WireFormat::ChatCompletions))
                >
                    "Chat"
                </button>
                <button
                    type="button"
                    role="radio"
                    class=tw::SEG_BTN
                    disabled=move || disabled.get()
                    aria-checked=move || if selected.get() == Some(WireFormat::Responses) { "true" } else { "false" }
                    on:click=move |_| set_wire_format(state, Some(WireFormat::Responses))
                >
                    "Responses"
                </button>
            </div>
        </div>
    }
}

fn set_wire_format(state: ProvidersPanelState, wire: Option<WireFormat>) {
    state.form().update(|slot| {
        if let Some(d) = slot.as_mut() {
            d.default_wire_format = wire;
        }
    });
}
