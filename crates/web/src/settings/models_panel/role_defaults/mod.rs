// SPDX-License-Identifier: AGPL-3.0-only

pub(super) mod catalog;
mod chain;
mod effort_picker;
pub(super) mod logic;
mod picker;
#[cfg(test)]
mod tests;
mod tw;

use beamshift_contracts::{ModelRoleDefaultDto, ModelRoleWire};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconBot, IconChevronDown, IconCode, IconCpu, IconFeather, IconLock, IconMessageSquare,
    IconPenTool, IconShield, IconZap,
};
use crate::settings::SettingsPopover;
use crate::styles::RimTone;

use super::state::ModelsPanelState;
use chain::RoleChainPanel;
use logic::format_role_entry;

pub(super) use chain::RoleDragState;
pub(super) use tw::{ROLE_SECTION_TITLE, ROLE_SECTION_TITLE_NEXT};

#[component]
pub(super) fn RoleDefaultsSection(state: ModelsPanelState) -> impl IntoView {
    view! {
        <div class=tw::ROLE_DEFAULTS>
            <For
                each=move || state.role_defaults().get()
                key=|item: &ModelRoleDefaultDto| item.role
                let:item
            >
                <RoleDefaultRow state=state role=item.role />
            </For>
            <div class="sr-only" role="status" aria-live="polite">
                {move || state.role_saved_hint().get().map_or("", |_| "Saved")}
            </div>
        </div>
    }
}

#[component]
fn RoleDefaultRow(state: ModelsPanelState, role: ModelRoleWire) -> impl IntoView {
    let live_role = Memo::new(move |_| state.find_role_default(role));
    let is_open = Memo::new(move |_| state.expanded_role().get() == Some(role));
    let is_saved = Memo::new(move |_| state.role_saved_hint().get() == Some(role));
    let primary_entry = Memo::new(move |_| {
        live_role.with(|item| {
            item.as_ref()
                .and_then(|dto| dto.entries.first())
                .map(|entry| {
                    state.models().with(|models| {
                        state
                            .harnesses()
                            .with(|harnesses| format_role_entry(entry, models, harnesses))
                    })
                })
        })
    });
    let fallback_more = Memo::new(move |_| {
        live_role.with(|item| {
            item.as_ref()
                .map_or(0, |dto| dto.entries.len().saturating_sub(1))
        })
    });
    let has_fallbacks = Memo::new(move |_| fallback_more.get() > 0);

    view! {
        <div class=move || {
            if is_open.get() {
                tw::ROLE_BLOCK_OPEN
            } else {
                tw::ROLE_BLOCK_CLOSED
            }
        }>
            <div
                class=tw::ROLE_BLOCK_RIM
                data-tone=RimTone::Neutral.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <button
                    type="button"
                    class=tw::ROLE_HEAD
                    aria-expanded=move || if is_open.get() { "true" } else { "false" }
                    on:click=move |_| {
                        state.ctx().open_popover().set(SettingsPopover::None);
                        state.expanded_role().update(|current| {
                            if *current == Some(role) {
                                *current = None;
                            } else {
                                *current = Some(role);
                            }
                        });
                    }
                >
                    <span class=tw::ROLE_HEAD_ICON>
                        {role_icon(role)}
                    </span>
                    <span class=tw::ROLE_HEAD_COPY>
                        <span class="flex items-baseline gap-2 min-w-0">
                            <span class="text-[13px] font-[580] text-text-strong truncate">
                                {move || {
                                    live_role.with(|item| {
                                        item.as_ref()
                                            .map(|dto| dto.label.clone())
                                            .unwrap_or_default()
                                    })
                                }}
                            </span>
                            <span
                                aria-hidden="true"
                                class=move || {
                                    if is_saved.get() {
                                        tw::ROLE_SAVED_ON
                                    } else {
                                        tw::ROLE_SAVED_OFF
                                    }
                                }
                            >
                                "Saved"
                            </span>
                        </span>
                        <span class=tw::ROLE_HEAD_DESC>
                            {move || {
                                live_role.with(|item| {
                                    item.as_ref()
                                        .map(|dto| dto.description.clone())
                                        .unwrap_or_default()
                                })
                            }}
                        </span>
                    </span>
                    <span class=tw::ROLE_SUMMARY>
                        {move || match primary_entry.get() {
                            Some(entry) => view! {
                                <span class="truncate">{entry.primary}</span>
                                {entry.hidden.then(|| view! {
                                    <span class=tw::ROLE_OPT_META>"Hidden"</span>
                                })}
                                {entry.effort.map(|eff| view! {
                                    <span class=tw::ROLE_EFFORT>{eff}</span>
                                })}
                            }
                            .into_any(),
                            None => view! {
                                <span class="text-text-muted truncate">"No enabled models"</span>
                            }
                            .into_any(),
                        }}
                        <Show when=move || has_fallbacks.get()>
                            <span class=tw::ROLE_FALLBACK_MORE>
                                {move || format!("+{}", fallback_more.get())}
                            </span>
                        </Show>
                        <IconChevronDown class=tw::ROLE_CARET />
                    </span>
                </button>
            </div>

            <Show when=move || is_open.get()>
                <RoleChainPanel state=state role=role />
            </Show>
        </div>
    }
}

fn role_icon(role: ModelRoleWire) -> AnyView {
    match role {
        ModelRoleWire::SessionOrchestrator => view! { <IconBot class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::Implementer => view! { <IconCode class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::LowLevelEngineering => view! { <IconCpu class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::CodeReviewer => view! { <IconShield class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::Security => view! { <IconLock class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::Designer => view! { <IconPenTool class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::Copywriter => view! { <IconFeather class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::QuickMechanical => view! { <IconZap class="!w-4 !h-4" /> }.into_any(),
        ModelRoleWire::TitleGeneration | ModelRoleWire::Unknown => {
            view! { <IconMessageSquare class="!w-4 !h-4" /> }.into_any()
        }
    }
}
