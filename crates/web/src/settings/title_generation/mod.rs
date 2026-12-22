// SPDX-License-Identifier: AGPL-3.0-only

mod logic;
mod pickers;
mod state;
#[cfg(test)]
mod tests;

use beamshift_contracts::{HarnessConsentEntryDto, SetTitleGenerationSettingsRequest};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::settings::{SettingsCtx, SettingsErrorBanner, SettingsPopover};
use crate::styles::RimTone;

use logic::{TitleGenDraftError, TitleGenMode};
use pickers::{TitleHarnessPickerRow, TitleModelPickerRows};
use state::TitleGenState;

#[component]
pub(super) fn TitleGenerationSection(
    ctx: SettingsCtx,
    can_manage: Memo<bool>,
    entries: Memo<Vec<HarnessConsentEntryDto>>,
    busy_signal: RwSignal<bool>,
) -> impl IntoView {
    let state = TitleGenState::new(ctx, can_manage, entries, busy_signal);
    state.setup_loader(RwSignal::new(0_u64));

    let is_dirty = Memo::new(move |_| state.is_dirty());
    let validation = Memo::new(move |_| state.validation());
    let is_specific = Memo::new(move |_| {
        state
            .draft()
            .with(|d| d.mode == TitleGenMode::SpecificModel)
    });
    let controls_disabled = Memo::new(move |_| {
        !can_manage.get()
            || !state.has_loaded().get()
            || state.loading().get()
            || state.saving().get()
    });

    view! {
        <div class="flex flex-col gap-2 max-w-[620px] pt-3">
            <TitleGenerationHeader state=state />
            <SettingsErrorBanner error=state.error() />
            <TitleGenerationRetryRow state=state />

            <Show when=move || state.has_loaded().get()>
                <div class="flex flex-col gap-1">
                    <TitleModelSourceRow
                        state=state
                        is_specific=is_specific
                        controls_disabled=controls_disabled
                    />
                    <Show when=move || is_specific.get()>
                        <TitleHarnessPickerRow state=state controls_disabled=controls_disabled />
                        <TitleModelPickerRows state=state controls_disabled=controls_disabled />
                    </Show>
                </div>

                <TitleGenerationActions
                    state=state
                    can_manage=can_manage
                    is_specific=is_specific
                    is_dirty=is_dirty
                    validation=validation
                    controls_disabled=controls_disabled
                />
            </Show>
        </div>
    }
}

#[component]
fn TitleGenerationHeader(state: TitleGenState) -> impl IntoView {
    view! {
        <div class="flex items-baseline justify-between gap-2 px-0.5">
            <div class="flex flex-col gap-0.5 min-w-0">
                <div class="flex items-center gap-2">
                    <h3 class="font-display m-0 text-[14px] font-[640] text-text-strong">
                        "Title generation"
                    </h3>
                    <Show when=move || state.loading().get()>
                        <span class="bs-shimmer-live text-[11.5px]">"Loading…"</span>
                    </Show>
                    <Show when=move || state.saved_hint().with(Option::is_some)>
                        <span class="text-[11.5px] font-[540] text-done">"Saved"</span>
                    </Show>
                </div>
                <span class="text-[11.8px] text-text-muted">
                    "Automatic titles run inside the active VM; manual regeneration uses the selected model."
                </span>
            </div>
        </div>
    }
}

#[component]
fn TitleGenerationRetryRow(state: TitleGenState) -> impl IntoView {
    view! {
        <Show when=move || !state.has_loaded().get() && !state.loading().get()>
            <div
                class="bs-rim-row bs-settings-row flex-wrap"
                data-tone=RimTone::Failed.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class="bs-settings-row-copy">
                    <span class="text-[13px] font-[580] text-text-strong">
                        "Couldn’t load title generation settings"
                    </span>
                    <span class="text-[11.6px] text-text-muted">
                        "Retry to view or update the saved preference."
                    </span>
                </div>
                <button
                    type="button"
                    class="bs-settings-btn"
                    on:click=move |_| state.retry()
                >
                    "Retry"
                </button>
            </div>
        </Show>
    }
}

#[component]
fn TitleGenerationActions(
    state: TitleGenState,
    can_manage: Memo<bool>,
    is_specific: Memo<bool>,
    is_dirty: Memo<bool>,
    validation: Memo<Result<SetTitleGenerationSettingsRequest, TitleGenDraftError>>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || {
            is_specific.get()
                && matches!(
                    validation.get(),
                    Err(TitleGenDraftError::HarnessNotAllowed | TitleGenDraftError::InvalidCustomModel)
                )
        }>
            <span class="text-[11.8px] text-warn px-0.5">
                {move || match validation.get() {
                    Err(err) => err.message(),
                    Ok(_) => "",
                }}
            </span>
        </Show>

        <Show when=move || can_manage.get()>
            <div class="flex items-center gap-2 pt-1">
                <button
                    type="button"
                    class="bs-settings-btn-primary"
                    disabled=move || {
                        controls_disabled.get()
                            || !is_dirty.get()
                            || validation.with(Result::is_err)
                    }
                    on:click=move |_| state.save()
                >
                    {move || if state.saving().get() { "Saving…" } else { "Save" }}
                </button>
                <Show when=move || is_dirty.get()>
                    <button
                        type="button"
                        class="bs-settings-btn"
                        disabled=move || state.saving().get()
                        on:click=move |_| state.reset_draft()
                    >
                        "Reset"
                    </button>
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn TitleModelSourceRow(
    state: TitleGenState,
    is_specific: Memo<bool>,
    controls_disabled: Memo<bool>,
) -> impl IntoView {
    view! {
        <div
            class="bs-rim-row bs-settings-row flex-wrap"
            data-tone=RimTone::Neutral.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="bs-settings-row-copy">
                <span class="text-[13px] font-[580] text-text-strong">"Model source"</span>
                <span class="text-[11.6px] text-text-muted">
                    "Falls back to the conversation model if the override harness is blocked"
                </span>
            </div>
            <div class="bs-seg-well" role="radiogroup" aria-label="Title generation model source">
                <button
                    type="button"
                    role="radio"
                    class="bs-seg-btn"
                    disabled=move || controls_disabled.get()
                    aria-checked=move || if is_specific.get() { "false" } else { "true" }
                    on:click=move |_| {
                        state.ctx().open_popover().set(SettingsPopover::None);
                        state.error().set(None);
                        state.draft().update(|d| d.mode = TitleGenMode::SameAsConversation);
                    }
                >
                    "Same as conversation"
                </button>
                <button
                    type="button"
                    role="radio"
                    class="bs-seg-btn"
                    disabled=move || controls_disabled.get()
                    aria-checked=move || if is_specific.get() { "true" } else { "false" }
                    on:click=move |_| {
                        state.error().set(None);
                        let allowed = state.allowed_harnesses().get_untracked();
                        let models = state.catalog_models().get_untracked();
                        let catalog_loaded = state.catalog_loaded().get_untracked();
                        state.draft().update(|d| {
                            d.switch_to_specific_model(&allowed, &models, catalog_loaded);
                        });
                    }
                >
                    "Specific model"
                </button>
            </div>
        </div>
    }
}
