// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerSubagentDetailResponse;
use leptos::prelude::*;

use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{IconCheck, IconChevronRight, IconCopy, IconLock};

use super::invocation_model::{
    GlanceTone, InvocationGlanceChip, InvocationParamRow, InvocationParamValue,
    InvocationViewModel, build_invocation_view_model,
};
use super::json_tokens::{JsonTokenKind, tokenize_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InvocationMode {
    Parameters,
    RawJson,
}

const SEG_BTN_CLASS: &str = "h-5 max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2 max-md:px-2.5 rounded-[5px] text-[11px] max-md:text-[12px] font-[520] text-text-muted hover:text-text-strong whitespace-nowrap cursor-pointer transition-colors aria-pressed:bg-active aria-pressed:text-text-strong aria-pressed:shadow-[inset_0_0_0_1px_var(--border-strong)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-0";

const COPY_BTN_CLASS: &str = "h-6 max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2 rounded-[6px] text-[11px] max-md:text-[12px] font-[520] text-text-muted hover:bg-hover hover:text-text-strong inline-flex items-center gap-1 whitespace-nowrap cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

const CHIP_CLASS: &str = "h-[19px] px-1.5 rounded-[4.5px] bg-surface shadow-[inset_0_0_0_1px_var(--border-strong)] font-mono text-[11px] text-text-strong inline-flex items-center";

const TASK_CHIP_BTN_CLASS: &str = "h-[19px] max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-1.5 max-md:px-2.5 rounded-[4.5px] bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] font-mono text-[11px] max-md:text-[12px] inline-flex items-center hover:opacity-90 cursor-pointer transition-opacity focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

fn glance_chip_class(tone: GlanceTone) -> &'static str {
    match tone {
        GlanceTone::Neutral => {
            "h-5 px-1.5 rounded-[5px] text-[11px] font-[540] bg-active text-text inline-flex items-center gap-1 whitespace-nowrap flex-none max-sm:hidden"
        }
        GlanceTone::Info => {
            "h-5 px-1.5 rounded-[5px] text-[11px] font-[540] bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] inline-flex items-center gap-1 whitespace-nowrap flex-none max-sm:hidden"
        }
        GlanceTone::Review => {
            "h-5 px-1.5 rounded-[5px] text-[11px] font-[540] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] inline-flex items-center gap-1 whitespace-nowrap flex-none max-sm:hidden"
        }
    }
}

fn json_token_class(kind: JsonTokenKind) -> &'static str {
    match kind {
        JsonTokenKind::Key => "text-info",
        JsonTokenKind::String => "text-text-strong",
        JsonTokenKind::Bool => "text-done",
        JsonTokenKind::Number => "text-warn",
        JsonTokenKind::Null => "text-text-faint",
        JsonTokenKind::Punct => "text-text-muted",
    }
}

fn render_glance_chip(chip: InvocationGlanceChip) -> impl IntoView {
    let cls = glance_chip_class(chip.tone);
    view! {
        <span class=cls>
            {chip.has_lock.then(|| view! { <IconLock class="!w-2.5 !h-2.5 flex-none" /> })}
            <span>{chip.label}</span>
        </span>
    }
}

fn render_param_row(
    row: InvocationParamRow,
    muted: bool,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let is_prose = matches!(row.value, InvocationParamValue::Prose(_));
    let val_class = if is_prose {
        "min-w-0 flex items-center gap-1.5 flex-wrap font-sans text-[12.2px] text-text [overflow-wrap:anywhere]"
    } else if muted {
        "min-w-0 flex items-center gap-1.5 flex-wrap font-mono text-[11.8px] text-text-muted [overflow-wrap:anywhere]"
    } else {
        "min-w-0 flex items-center gap-1.5 flex-wrap font-mono text-[11.8px] text-text-strong [overflow-wrap:anywhere]"
    };
    let row_pad = if muted { "py-[5px]" } else { "py-1.5" };
    let row_class = format!(
        "grid grid-cols-[170px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-y-0.5 items-baseline gap-x-2.5 px-2.5 {row_pad} border-b border-divider/70 last:border-b-0 text-[12px]"
    );

    let value_view = match row.value {
        InvocationParamValue::Text(text) | InvocationParamValue::Prose(text) => {
            view! { <span>{text}</span> }.into_any()
        }
        InvocationParamValue::Chip(label) => {
            view! { <span class=CHIP_CLASS>{label}</span> }.into_any()
        }
        InvocationParamValue::Chips(items) => view! {
            <>
                {items
                    .into_iter()
                    .map(|item| view! { <span class=CHIP_CLASS>{item}</span> })
                    .collect_view()}
            </>
        }
        .into_any(),
        InvocationParamValue::Bool(flag) => {
            let cls = if flag {
                "text-done"
            } else {
                "text-text-muted"
            };
            let text = if flag { "true" } else { "false" };
            view! { <span class=cls>{text}</span> }.into_any()
        }
        InvocationParamValue::LockTrue => view! {
            <span class="h-5 px-1.5 rounded-[5px] text-[11px] font-[540] bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] inline-flex items-center gap-1 whitespace-nowrap">
                <IconLock class="!w-2.5 !h-2.5 flex-none" />
                <span>"true"</span>
            </span>
        }
        .into_any(),
        InvocationParamValue::TaskLink(task_id) => view! {
            <button
                type="button"
                aria-label=format!("Open task #{task_id}")
                class=TASK_CHIP_BTN_CLASS
                on:click=move |_| on_open_task.run(task_id)
            >
                {format!("#{task_id}")}
            </button>
        }
        .into_any(),
    };

    view! {
        <div class=row_class>
            <span class="font-mono text-[11.5px] text-text-muted truncate">{row.key}</span>
            <span class=val_class>
                {value_view}
                {row.note.map(|note| view! {
                    <span class="font-sans text-[11px] text-text-muted">{format!("({note})")}</span>
                })}
            </span>
        </div>
    }
}

#[component]
fn InvocationPromptWell(prompt: String) -> impl IntoView {
    let copied = RwSignal::new(false);
    let copy_text = StoredValue::new(prompt.clone());
    view! {
        <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            <div class="px-2.5 py-1.5 border-b border-divider/70 flex items-center justify-between gap-2">
                <span class="font-mono text-[11.2px] text-text-muted">"prompt"</span>
                <button
                    type="button"
                    aria-label="Copy task prompt"
                    class=COPY_BTN_CLASS
                    on:click=move |_| trigger_copy_with_feedback(copied, copy_text.get_value())
                >
                    <Show
                        when=move || copied.get()
                        fallback=|| view! {
                            <IconCopy class="!w-3 !h-3 flex-none" />
                            <span>"Copy prompt"</span>
                        }
                    >
                        <IconCheck class="!w-3 !h-3 text-done flex-none" />
                        <span class="text-done">"Copied"</span>
                    </Show>
                </button>
            </div>
            <div class="px-2.5 py-2 max-h-[150px] overflow-y-auto text-[12.2px] leading-[1.55] text-text whitespace-pre-wrap [overflow-wrap:anywhere]">
                {prompt}
            </div>
        </div>
    }
}

#[component]
fn InvocationRawJsonWell(pretty_json: String) -> impl IntoView {
    let tokens = tokenize_json(&pretty_json);
    view! {
        <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            <pre class="m-0 px-3 py-2.5 max-h-[360px] overflow-auto font-mono text-[11.5px] leading-[1.58] text-text whitespace-pre-wrap [overflow-wrap:anywhere]">
                {tokens
                    .into_iter()
                    .map(|token| {
                        let cls = json_token_class(token.kind);
                        view! { <span class=cls>{token.text}</span> }
                    })
                    .collect_view()}
            </pre>
        </div>
    }
}

#[component]
fn InvocationBody(
    model: InvocationViewModel,
    mode: RwSignal<InvocationMode>,
    defaults_open: RwSignal<bool>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let has_raw_json = model.raw_json_pretty.is_some();
    let raw_json = model.raw_json_pretty.clone();
    let params = model.params;
    let defaults = model.defaults;
    let prompt = model.prompt;
    let defaults_count = defaults.len();

    view! {
        <div class="border-t border-border p-[5px] flex flex-col gap-[5px]">
            {move || {
                if has_raw_json && mode.get() == InvocationMode::RawJson {
                    let pretty = raw_json.clone().unwrap_or_default();
                    view! { <InvocationRawJsonWell pretty_json=pretty /> }.into_any()
                } else {
                    let params_list = params.clone();
                    let defaults_list = defaults.clone();
                    let prompt_opt = prompt.clone();
                    view! {
                        <>
                            {(!params_list.is_empty()).then(|| view! {
                                <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
                                    {params_list
                                        .into_iter()
                                        .map(|row| render_param_row(row, false, on_open_task))
                                        .collect_view()}
                                </div>
                            })}
                            {prompt_opt.map(|text| view! { <InvocationPromptWell prompt=text /> })}
                            {(defaults_count > 0).then(move || {
                                let rows = defaults_list.clone();
                                view! {
                                    <div class="px-1 pt-0.5">
                                        <button
                                            type="button"
                                            aria-expanded=move || if defaults_open.get() { "true" } else { "false" }
                                            class="inline-flex items-center gap-1.5 text-[11.2px] text-text-faint hover:text-text-muted hover:bg-hover px-1 py-0.5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[5px] cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                            on:click=move |_| defaults_open.update(|open| *open = !*open)
                                        >
                                            <span class=move || {
                                                if defaults_open.get() {
                                                    "inline-flex flex-none rotate-90 motion-safe:transition-transform motion-safe:duration-150"
                                                } else {
                                                    "inline-flex flex-none motion-safe:transition-transform motion-safe:duration-150"
                                                }
                                            }>
                                                <IconChevronRight class="!w-2.5 !h-2.5 flex-none" />
                                            </span>
                                            <span>{format!("Resolved defaults ({defaults_count})")}</span>
                                        </button>
                                        <Show when=move || defaults_open.get()>
                                            <div class="mt-1 rounded-[7px] bg-well/70 shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
                                                {rows
                                                    .clone()
                                                    .into_iter()
                                                    .map(|row| render_param_row(row, true, on_open_task))
                                                    .collect_view()}
                                            </div>
                                        </Show>
                                    </div>
                                }
                            })}
                        </>
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

#[component]
fn InvocationHeaderControls(
    inv_open: RwSignal<bool>,
    mode: RwSignal<InvocationMode>,
    copied_json: RwSignal<bool>,
    copy_store: StoredValue<String>,
) -> impl IntoView {
    view! {
        <div class="inline-flex items-center gap-1.5 flex-none">
            <div
                class="inline-flex items-center gap-0.5 p-0.5 rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)]"
                role="group"
                aria-label="Invocation format"
            >
                <button
                    type="button"
                    aria-pressed=move || if mode.get() == InvocationMode::Parameters { "true" } else { "false" }
                    class=SEG_BTN_CLASS
                    on:click=move |_| {
                        mode.set(InvocationMode::Parameters);
                        inv_open.set(true);
                    }
                >
                    "Parameters"
                </button>
                <button
                    type="button"
                    aria-pressed=move || if mode.get() == InvocationMode::RawJson { "true" } else { "false" }
                    class=SEG_BTN_CLASS
                    on:click=move |_| {
                        mode.set(InvocationMode::RawJson);
                        inv_open.set(true);
                    }
                >
                    "Raw JSON"
                </button>
            </div>
            <button
                type="button"
                aria-label="Copy exact invocation JSON"
                title="Copy exact invocation JSON"
                class=COPY_BTN_CLASS
                on:click=move |_| trigger_copy_with_feedback(copied_json, copy_store.get_value())
            >
                <Show
                    when=move || copied_json.get()
                    fallback=|| view! {
                        <IconCopy class="!w-3 !h-3 flex-none" />
                        <span>"Copy JSON"</span>
                    }
                >
                    <IconCheck class="!w-3 !h-3 text-done flex-none" />
                    <span class="text-done">"Copied"</span>
                </Show>
            </button>
        </div>
    }
}

#[component]
pub(super) fn DrawerInvocationSection(
    detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let inv_open = RwSignal::new(true);
    let mode = RwSignal::new(InvocationMode::Parameters);
    let defaults_open = RwSignal::new(false);
    let copied_json = RwSignal::new(false);

    let view_model =
        Memo::new(move |_| detail.with(|item| item.as_ref().map(build_invocation_view_model)));

    let reset_on_subagent_switch = Effect::new(move |prev_id: Option<Option<i64>>| {
        let current_id = view_model.with(|item| item.as_ref().map(|vm| vm.subagent_id));
        if prev_id.flatten() != current_id {
            defaults_open.set(false);
            copied_json.set(false);
            if view_model
                .with_untracked(|item| item.as_ref().is_some_and(|vm| vm.raw_json_pretty.is_none()))
            {
                mode.set(InvocationMode::Parameters);
            }
        }
        current_id
    });
    on_cleanup(move || reset_on_subagent_switch.stop());

    view! {
        {move || {
            view_model.get().map(|model| {
                let source_tool = model.source_tool_label;
                let glance = model.glance_chips.clone();
                let copy_json_payload = model.raw_json_pretty.clone();
                let has_raw_json = copy_json_payload.is_some();
                let copy_store = StoredValue::new(copy_json_payload.unwrap_or_default());

                view! {
                    <section
                        class="rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong)] overflow-hidden min-w-0 flex-none"
                        aria-label="Exact invocation parameters"
                    >
                        <div class="min-h-9 px-2.5 py-1.5 flex items-center gap-2 flex-wrap min-w-0">
                            <button
                                type="button"
                                aria-expanded=move || if inv_open.get() { "true" } else { "false" }
                                class="flex items-center gap-1.5 min-w-0 flex-1 text-left py-0.5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[6px] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                on:click=move |_| inv_open.update(|open| *open = !*open)
                            >
                                <span class=move || {
                                    if inv_open.get() {
                                        "inline-flex text-text-muted flex-none rotate-90 motion-safe:transition-transform motion-safe:duration-150"
                                    } else {
                                        "inline-flex text-text-muted flex-none motion-safe:transition-transform motion-safe:duration-150"
                                    }
                                }>
                                    <IconChevronRight class="!w-3 !h-3 flex-none" />
                                </span>
                                <span class="text-[12.5px] font-semibold text-text-strong flex-none">
                                    "Invocation"
                                </span>
                                {source_tool.map(|tool| view! {
                                    <span class="h-5 px-[6.5px] rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border-strong)] font-mono text-[11px] text-info inline-flex items-center whitespace-nowrap flex-none">
                                        {tool}
                                    </span>
                                })}
                                {glance.into_iter().map(render_glance_chip).collect_view()}
                            </button>

                            {has_raw_json.then(|| view! {
                                <InvocationHeaderControls
                                    inv_open=inv_open
                                    mode=mode
                                    copied_json=copied_json
                                    copy_store=copy_store
                                />
                            })}
                        </div>

                        <Show when=move || inv_open.get()>
                            <InvocationBody
                                model=model.clone()
                                mode=mode
                                defaults_open=defaults_open
                                on_open_task=on_open_task
                            />
                        </Show>
                    </section>
                }
            })
        }}
    }
}
