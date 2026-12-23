// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, ManagerCatalogResponse, MisfirePolicyWire,
    OverlapPolicyWire, ScheduleDto,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::harness_consent::HarnessConsentCtx;
use crate::manager::pickers::{effort_label, is_harness_locked_in_picker};
use crate::manager::schedules::form_request::{
    FormActionKind, FormSignals, FormTriggerKind, build_create_request, derive_override_options,
    parse_misfire_wire, parse_overlap_wire,
};
use crate::manager::schedules::format::{
    IntervalUnit, format_schedule_timestamp_utc, parse_local_datetime_millis,
};
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_PRIMARY, FIELD, SEGMENT_GROUP, SEGMENT_OPTION};

#[component]
pub(super) fn CreateScheduleForm(
    project_id: Memo<String>,
    target_conversation_id: Option<i64>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    on_created: Callback<ScheduleDto>,
    on_cancel: Callback<()>,
) -> impl IntoView {
    let form = FormSignals::new(target_conversation_id.is_some());

    let on_submit = move |event: web_sys::SubmitEvent| {
        event.prevent_default();
        if form.submitting.get_untracked() {
            return;
        }
        let pid = project_id.get_untracked();
        if pid.is_empty() {
            form.error.set(Some(String::from("No active project.")));
            return;
        }
        let req = match build_create_request(&form, target_conversation_id) {
            Ok(req) => req,
            Err(err) => {
                form.error.set(Some(err.to_string()));
                return;
            }
        };
        form.error.set(None);
        form.submitting.set(true);
        spawn_local(async move {
            let outcome = api::create_project_schedule(&pid, &req).await;
            if form.submitting.is_disposed() {
                return;
            }
            form.submitting.set(false);
            match outcome {
                Ok(created) => on_created.run(created),
                Err(err) => form.error.set(Some(err.to_string())),
            }
        });
    };

    view! {
        <form class="flex flex-col gap-2.5" on:submit=on_submit>
            <ActionSelector form=form target_conversation_id=target_conversation_id />
            <PromptFields form=form />
            <TriggerFields form=form />
            <Show when=move || form.action_kind.get() == FormActionKind::StartNewChat>
                <ModelOverrideFields form=form catalog=catalog />
            </Show>
            <PolicyFields form=form />
            {move || form.error.get().map(|err_text| view! {
                <p
                    class="px-2.5 py-1.5 rounded-[8px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11.5px] leading-[1.4] break-words"
                    role="alert"
                >
                    {err_text}
                </p>
            })}
            <div class="flex items-center justify-end gap-1.5 pt-1">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-8 !px-3 !text-[12px]")
                    disabled=move || form.submitting.get()
                    on:click=move |_| on_cancel.run(())
                >
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} !min-h-8 !px-3 !text-[12px]")
                    disabled=move || form.submitting.get()
                >
                    <Show when=move || form.submitting.get()>
                        <Spinner class="!w-3.5 !h-3.5" />
                    </Show>
                    <span>
                        {move || if form.submitting.get() { "Creating…" } else { "Create schedule" }}
                    </span>
                </button>
            </div>
        </form>
    }
}

#[component]
fn ActionSelector(form: FormSignals, target_conversation_id: Option<i64>) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1">
            <span class="text-[11px] font-semibold text-text-muted">"Action"</span>
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Schedule action">
                {target_conversation_id.is_some().then(|| view! {
                    <button
                        type="button"
                        role="radio"
                        aria-checked=move || if form.action_kind.get() == FormActionKind::WakeChat { "true" } else { "false" }
                        class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px]")
                        on:click=move |_| form.action_kind.set(FormActionKind::WakeChat)
                    >
                        "Wake this chat"
                    </button>
                })}
                <button
                    type="button"
                    role="radio"
                    aria-checked=move || if form.action_kind.get() == FormActionKind::StartNewChat { "true" } else { "false" }
                    class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px]")
                    on:click=move |_| form.action_kind.set(FormActionKind::StartNewChat)
                >
                    "Start new chat"
                </button>
            </div>
        </div>
    }
}

#[component]
fn PromptFields(form: FormSignals) -> impl IntoView {
    let input_cls = format!("{FIELD} w-full h-8 px-2.5 rounded-[8px] !text-[12.5px]");
    let textarea_cls =
        format!("{FIELD} w-full min-h-[68px] px-2.5 py-1.5 rounded-[8px] !text-[12.5px] resize-y");

    view! {
        <div class="flex flex-col gap-2">
            <label class="flex flex-col gap-1">
                <span class="text-[11px] font-semibold text-text-muted">"Label (optional)"</span>
                <input
                    type="text"
                    placeholder="e.g. Morning CI check"
                    class=input_cls
                    prop:value=move || form.label.get()
                    on:input=move |event| form.label.set(event_target_value(&event))
                />
            </label>
            <label class="flex flex-col gap-1">
                <span class="text-[11px] font-semibold text-text-muted">"Prompt"</span>
                <textarea
                    placeholder="What should the manager do when this schedule fires?"
                    class=textarea_cls
                    prop:value=move || form.prompt.get()
                    on:input=move |event| form.prompt.set(event_target_value(&event))
                />
            </label>
        </div>
    }
}

#[component]
fn TriggerFields(form: FormSignals) -> impl IntoView {
    let input_cls = format!("{FIELD} w-full h-8 px-2.5 rounded-[8px] !text-[12.5px]");
    let select_cls = format!("{FIELD} h-8 px-2 rounded-[8px] !text-[12.5px] cursor-pointer");

    let once_utc_preview = Memo::new(move |_| {
        form.once_datetime
            .with(|raw| parse_local_datetime_millis(raw).and_then(format_schedule_timestamp_utc))
    });

    view! {
        <div class="flex flex-col gap-1.5">
            <span class="text-[11px] font-semibold text-text-muted">"Trigger"</span>
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Trigger type">
                <button
                    type="button"
                    role="radio"
                    aria-checked=move || if form.trigger_kind.get() == FormTriggerKind::Interval { "true" } else { "false" }
                    class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px]")
                    on:click=move |_| form.trigger_kind.set(FormTriggerKind::Interval)
                >
                    "Interval"
                </button>
                <button
                    type="button"
                    role="radio"
                    aria-checked=move || if form.trigger_kind.get() == FormTriggerKind::Cron { "true" } else { "false" }
                    class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px]")
                    on:click=move |_| form.trigger_kind.set(FormTriggerKind::Cron)
                >
                    "Cron"
                </button>
                <button
                    type="button"
                    role="radio"
                    aria-checked=move || if form.trigger_kind.get() == FormTriggerKind::Once { "true" } else { "false" }
                    class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px]")
                    on:click=move |_| form.trigger_kind.set(FormTriggerKind::Once)
                >
                    "Once"
                </button>
            </div>

            {move || match form.trigger_kind.get() {
                FormTriggerKind::Interval => view! {
                    <div class="flex flex-col gap-1">
                        <div class="flex items-center gap-1.5">
                            <input
                                type="number"
                                min="1"
                                step="1"
                                aria-label="Interval amount"
                                class=input_cls.clone()
                                prop:value=move || form.interval_value.get()
                                on:input=move |event| form.interval_value.set(event_target_value(&event))
                            />
                            <select
                                aria-label="Interval unit"
                                class=select_cls.clone()
                                prop:value=move || form.interval_unit.get().wire_value()
                                on:change=move |event| {
                                    match IntervalUnit::from_wire(&event_target_value(&event)) {
                                        Some(unit) => form.interval_unit.set(unit),
                                        None => {
                                            form.error.set(Some(String::from("Invalid interval unit.")));
                                        }
                                    }
                                }
                            >
                                <option value="minutes">"Minutes"</option>
                                <option value="seconds">"Seconds"</option>
                                <option value="hours">"Hours"</option>
                            </select>
                        </div>
                        <span class="text-[10.5px] text-text-muted">
                            {format!("Minimum interval is {MIN_RECURRING_INTERVAL_SECS} seconds.")}
                        </span>
                    </div>
                }
                .into_any(),
                FormTriggerKind::Cron => view! {
                    <div class="grid grid-cols-[1fr_116px] gap-1.5">
                        <input
                            type="text"
                            placeholder="0 9 * * *"
                            aria-label="5-field cron expression"
                            class=format!("{input_cls} font-mono")
                            prop:value=move || form.cron_expr.get()
                            on:input=move |event| form.cron_expr.set(event_target_value(&event))
                        />
                        <input
                            type="text"
                            placeholder=DEFAULT_VM_TIMEZONE
                            aria-label="IANA timezone"
                            class=format!("{input_cls} font-mono")
                            prop:value=move || form.cron_tz.get()
                            on:input=move |event| form.cron_tz.set(event_target_value(&event))
                        />
                    </div>
                }
                .into_any(),
                FormTriggerKind::Once => view! {
                    <div class="flex flex-col gap-1">
                        <label class="flex flex-col gap-1">
                            <span class="text-[11px] font-medium text-text-muted">
                                "Run at (local time)"
                            </span>
                            <input
                                type="datetime-local"
                                class=input_cls.clone()
                                prop:value=move || form.once_datetime.get()
                                on:input=move |event| form.once_datetime.set(event_target_value(&event))
                            />
                        </label>
                        {move || once_utc_preview.get().map(|utc| view! {
                            <span class="text-[10.5px] font-mono tabular-nums text-text-muted">
                                {format!("= {utc}")}
                            </span>
                        })}
                    </div>
                }
                .into_any(),
            }}
        </div>
    }
}

#[component]
fn ModelOverrideFields(
    form: FormSignals,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
) -> impl IntoView {
    let select_cls = format!("{FIELD} w-full h-8 px-2 rounded-[8px] !text-[12px] cursor-pointer");
    let consent = use_context::<HarnessConsentCtx>();

    let options = Memo::new(move |_| {
        let wanted_harness = form.selected_harness.get();
        let wanted_model = form.selected_model.get();
        catalog.with(|cat| {
            derive_override_options(
                cat.as_ref(),
                |entry| {
                    !is_harness_locked_in_picker(entry.nonfree, entry.allowed, &entry.id, consent)
                },
                &wanted_harness,
                &wanted_model,
            )
        })
    });

    let prune_invalid_selection = Effect::new(move |_| {
        options.with(|opts| {
            let cur_harness = form.selected_harness.get_untracked();
            if !cur_harness.is_empty()
                && !opts
                    .allowed_harnesses
                    .iter()
                    .any(|item| item.id.as_str() == cur_harness)
            {
                form.selected_harness.set(String::new());
                form.selected_model.set(String::new());
                form.selected_effort.set(String::new());
                return;
            }
            let cur_model = form.selected_model.get_untracked();
            if !cur_model.is_empty()
                && !opts
                    .available_models
                    .iter()
                    .any(|item| item.id == cur_model)
            {
                form.selected_model.set(String::new());
                form.selected_effort.set(String::new());
                return;
            }
            let cur_effort = form.selected_effort.get_untracked();
            if !cur_effort.is_empty()
                && !opts
                    .supported_efforts
                    .iter()
                    .any(|entry| entry.1 == cur_effort)
            {
                form.selected_effort.set(String::new());
            }
        });
    });
    on_cleanup(move || prune_invalid_selection.stop());

    view! {
        <div class="flex flex-col gap-1.5">
            <span class="text-[11px] font-semibold text-text-muted">"Model override (optional)"</span>
            <div class="grid grid-cols-3 gap-1.5 max-sm:grid-cols-1">
                <select
                    aria-label="Harness"
                    class=select_cls.clone()
                    prop:value=move || form.selected_harness.get()
                    on:change=move |event| {
                        form.selected_harness.set(event_target_value(&event));
                        form.selected_model.set(String::new());
                        form.selected_effort.set(String::new());
                    }
                >
                    <option value="">"Default harness"</option>
                    <For
                        each=move || options.with(|opts| opts.allowed_harnesses.clone())
                        key=|h| h.id.as_str().to_owned()
                        let:harness
                    >
                        <option value=harness.id.as_str().to_owned()>{harness.display_name}</option>
                    </For>
                </select>
                <select
                    aria-label="Model"
                    class=select_cls.clone()
                    prop:value=move || form.selected_model.get()
                    on:change=move |event| {
                        form.selected_model.set(event_target_value(&event));
                        form.selected_effort.set(String::new());
                    }
                >
                    <option value="">"Default model"</option>
                    <For
                        each=move || options.with(|opts| opts.available_models.clone())
                        key=|m| format!("{}:{}", m.harness, m.id)
                        let:model
                    >
                        <option value=model.id.clone()>
                            {match model
                                .provider
                                .as_deref()
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                            {
                                Some(provider) => format!("{} ({provider})", model.name),
                                None => model.name,
                            }}
                        </option>
                    </For>
                </select>
                <select
                    aria-label="Reasoning effort"
                    class=select_cls
                    prop:value=move || form.selected_effort.get()
                    on:change=move |event| form.selected_effort.set(event_target_value(&event))
                >
                    <option value="">"Default effort"</option>
                    <For
                        each=move || options.with(|opts| opts.supported_efforts.clone())
                        key=|entry| entry.1
                        let:entry
                    >
                        <option value=entry.1>{effort_label(entry.0)}</option>
                    </For>
                </select>
            </div>
        </div>
    }
}

#[component]
fn PolicyFields(form: FormSignals) -> impl IntoView {
    let select_cls = format!("{FIELD} w-full h-8 px-2 rounded-[8px] !text-[12px] cursor-pointer");
    let input_cls = format!("{FIELD} w-full h-8 px-2.5 rounded-[8px] !text-[12px]");

    view! {
        <div class="grid grid-cols-3 gap-1.5 max-sm:grid-cols-1">
            <label class="flex flex-col gap-1">
                <span class="text-[11px] font-semibold text-text-muted">"Misfire"</span>
                <select
                    class=select_cls.clone()
                    prop:value=move || match form.misfire_policy.get() {
                        MisfirePolicyWire::Skip => "skip",
                        MisfirePolicyWire::FireOnce => "fire_once",
                        MisfirePolicyWire::Unknown => "",
                    }
                    on:change=move |event| {
                        match parse_misfire_wire(&event_target_value(&event)) {
                            Ok(policy) => form.misfire_policy.set(policy),
                            Err(err) => {
                                form.misfire_policy.set(MisfirePolicyWire::Unknown);
                                form.error.set(Some(err.to_string()));
                            }
                        }
                    }
                >
                    <option value="fire_once">"Fire once"</option>
                    <option value="skip">"Skip"</option>
                </select>
            </label>

            <Show when=move || form.action_kind.get() == FormActionKind::WakeChat>
                <label class="flex flex-col gap-1">
                    <span class="text-[11px] font-semibold text-text-muted">"Overlap"</span>
                    <select
                        class=select_cls.clone()
                        prop:value=move || match form.overlap_policy.get() {
                            OverlapPolicyWire::SkipIfBusy => "skip_if_busy",
                            OverlapPolicyWire::Queue => "queue",
                            OverlapPolicyWire::Coalesce => "coalesce",
                            OverlapPolicyWire::Unknown => "",
                        }
                        on:change=move |event| {
                            match parse_overlap_wire(&event_target_value(&event)) {
                                Ok(policy) => form.overlap_policy.set(policy),
                                Err(err) => {
                                    form.overlap_policy.set(OverlapPolicyWire::Unknown);
                                    form.error.set(Some(err.to_string()));
                                }
                            }
                        }
                    >
                        <option value="coalesce">"Coalesce"</option>
                        <option value="skip_if_busy">"Skip if busy"</option>
                        <option value="queue">"Queue"</option>
                    </select>
                </label>
            </Show>

            <label class="flex flex-col gap-1">
                <span class="text-[11px] font-semibold text-text-muted">"Max fires"</span>
                <input
                    type="number"
                    min="1"
                    step="1"
                    placeholder="Unlimited"
                    class=input_cls
                    prop:value=move || form.max_fires.get()
                    on:input=move |event| form.max_fires.set(event_target_value(&event))
                />
            </label>
        </div>
    }
}
