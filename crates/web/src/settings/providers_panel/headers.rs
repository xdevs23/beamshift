// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::icons::{IconChevronDown, IconChevronRight, IconPlus, IconTrash};
use crate::settings::tw;

use super::logic::mask_header_preview;
use super::state::ProvidersPanelState;

#[component]
pub(super) fn ProviderCustomHeaders(
    state: ProvidersPanelState,
    disabled: Memo<bool>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| {
        state
            .form()
            .with(|f| f.as_ref().is_some_and(|d| d.sections.custom_headers))
    });
    let saved_headers = Memo::new(move |_| {
        state.form().with(|f| {
            f.as_ref()
                .map(|d| d.saved_headers.clone())
                .unwrap_or_default()
        })
    });
    let added_headers = Memo::new(move |_| {
        state.form().with(|f| {
            f.as_ref()
                .map(|d| {
                    d.added_headers
                        .iter()
                        .map(|h| (h.name.clone(), mask_header_preview(&h.value)))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });
    let total_count =
        Memo::new(move |_| saved_headers.with(Vec::len) + added_headers.with(Vec::len));

    view! {
        <div class="flex flex-col gap-2 pt-1 border-t border-divider">
            <button
                type="button"
                class="inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong cursor-pointer self-start max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-md"
                aria-expanded=move || if expanded.get() { "true" } else { "false" }
                on:click=move |_| {
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut() {
                            d.sections.custom_headers = !d.sections.custom_headers;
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
                <span>"Custom headers (optional)"</span>
                <Show when=move || total_count.get() != 0>
                    <span class=tw::GAUGE_PILL>{move || total_count.get()}</span>
                </Show>
            </button>

            <Show when=move || expanded.get()>
                <div class="flex flex-col gap-2 pl-1">
                    <For
                        each=move || saved_headers.get()
                        key=|h| format!("saved:{}", h.name.to_ascii_lowercase())
                        let:header
                    >
                        <CustomHeaderRow
                            name=header.name
                            preview=header.value_preview
                            is_new=false
                            disabled=disabled
                            state=state
                        />
                    </For>
                    <For
                        each=move || added_headers.get()
                        key=|(name, _)| format!("added:{}", name.to_ascii_lowercase())
                        let:entry
                    >
                        <CustomHeaderRow
                            name=entry.0
                            preview=entry.1
                            is_new=true
                            disabled=disabled
                            state=state
                        />
                    </For>
                    <AddHeaderInputs state=state disabled=disabled />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn CustomHeaderRow(
    name: String,
    preview: String,
    is_new: bool,
    disabled: Memo<bool>,
    state: ProvidersPanelState,
) -> impl IntoView {
    let remove_name = name.clone();
    let aria_remove = format!("Remove header {name}");
    view! {
        <div class="flex items-center justify-between gap-2 px-2.5 py-1.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)]">
            <div class="flex items-center gap-2 min-w-0 flex-wrap">
                <span class="font-mono text-[12px] font-medium text-text-strong truncate">
                    {name}
                </span>
                <span class="font-mono text-[11.5px] text-text-muted">
                    {preview}
                </span>
                <Show when=move || is_new>
                    <span class=tw::GAUGE_PILL_INFO>"New"</span>
                </Show>
            </div>
            <button
                type="button"
                class=tw::SETTINGS_ICON_BTN_SM
                aria-label=aria_remove
                title="Remove header"
                disabled=move || disabled.get()
                on:click=move |_| {
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut() {
                            if is_new {
                                d.remove_added_header(&remove_name);
                            } else {
                                d.remove_saved_header(&remove_name);
                            }
                        }
                    });
                }
            >
                <IconTrash class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

#[component]
fn AddHeaderInputs(state: ProvidersPanelState, disabled: Memo<bool>) -> impl IntoView {
    view! {
        <div class="grid grid-cols-1 sm:grid-cols-[1fr_1fr_auto] gap-2 items-end">
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Header name"</span>
                <input
                    type="text"
                    autocomplete="off"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="X-Title"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.new_header_name.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|slot| {
                            if let Some(d) = slot.as_mut() {
                                d.new_header_name = val;
                            }
                        });
                    }
                />
            </label>
            <label class="flex flex-col gap-1">
                <span class="text-[11.5px] font-medium text-text-muted">"Value (write-only)"</span>
                <input
                    type="password"
                    autocomplete="off"
                    class=tw::SETTINGS_FIELD_MONO
                    placeholder="Header value"
                    disabled=move || disabled.get()
                    prop:value=move || {
                        state.form().with(|f| f.as_ref().map(|d| d.new_header_value.clone()).unwrap_or_default())
                    }
                    on:input=move |event| {
                        let val = event_target_value(&event);
                        state.form().update(|slot| {
                            if let Some(d) = slot.as_mut() {
                                d.new_header_value = val;
                            }
                        });
                    }
                />
            </label>
            <button
                type="button"
                class=tw::SETTINGS_BTN
                disabled=move || disabled.get()
                on:click=move |_| {
                    let mut err_msg: Option<String> = None;
                    state.form().update(|slot| {
                        if let Some(d) = slot.as_mut()
                            && let Err(msg) = d.add_pending_header()
                        {
                            err_msg = Some(msg);
                        }
                    });
                    state.error().set(err_msg);
                }
            >
                <IconPlus class="!w-3.5 !h-3.5" />
                <span>"Add"</span>
            </button>
        </div>
    }
}
