// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    TerminalSessionImportModeWire, TerminalSessionPreviewResponse, TerminalSessionPreviewRoleWire,
    TerminalSessionSummaryDto,
};
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{
    IconAlertCircle, IconArrowDown, IconArrowLeft, IconArrowUpRight, IconCheck, IconCircleCheck,
    IconClose, IconCopy, IconGitBranch, IconGitFork,
};
use crate::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};
use crate::session_import::logic::{
    PrimaryImportCta, format_turn_count_header, format_updated_phrase, import_mode_hint,
    primary_import_cta, session_display_title, short_session_id,
};
use crate::session_import::{BTN_QUIET_BASE, SEG_BTN, SEG_WELL};
use crate::styles::{RimTone, SCROLL_FADE, SCROLL_INNER, SCROLL_WELL};

const DETAIL_PANE: &str = "flex flex-col min-h-0";
const DETAIL_PANE_HIDDEN_MOBILE: &str = "flex flex-col min-h-0 max-md:hidden";
const MOBILE_BACK: &str =
    "hidden max-md:flex items-center gap-1.5 px-3 py-2 border-b border-divider flex-none";
const COPY_ID_BTN: &str = "inline-flex items-center gap-1 px-1.5 py-px rounded-[6px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11.2px] text-text-muted cursor-pointer hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 motion-safe:transition-[color,background-color] motion-safe:duration-[130ms]";
const TX_TURN: &str = "px-[11px] py-[9px] rounded-[9px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-1";
const DETAIL_FOOTER: &str = "px-[18px] py-[11px] max-md:pb-[max(11px,env(safe-area-inset-bottom,0px))] border-t border-divider flex items-center justify-between gap-2.5 flex-wrap flex-none bg-[color-mix(in_oklch,var(--dock-fill-solid)_65%,transparent)]";
const BTN_PRIMARY: &str = "h-8 max-md:min-h-11 max-md:h-auto px-[13px] rounded-[8.5px] inline-flex items-center gap-1.5 text-[12.6px] font-semibold bg-brand text-on-brand cursor-pointer hover:opacity-90 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:cursor-default disabled:opacity-45 motion-safe:transition-opacity motion-safe:duration-[140ms]";

#[derive(Clone, Copy)]
pub(super) struct DetailPaneProps {
    pub(super) selected_session: Memo<Option<TerminalSessionSummaryDto>>,
    pub(super) preview: RwSignal<Option<TerminalSessionPreviewResponse>>,
    pub(super) preview_loading: RwSignal<bool>,
    pub(super) import_mode: RwSignal<TerminalSessionImportModeWire>,
    pub(super) importing: RwSignal<bool>,
    pub(super) preview_error: RwSignal<Option<String>>,
    pub(super) import_error: RwSignal<Option<String>>,
    pub(super) copied_id: RwSignal<bool>,
    pub(super) mobile_detail: RwSignal<bool>,
    pub(super) now_ms: Memo<i64>,
    pub(super) on_mobile_back: Callback<()>,
    pub(super) on_open_existing: Callback<i64>,
    pub(super) on_import: Callback<(TerminalSessionSummaryDto, TerminalSessionImportModeWire)>,
}

#[component]
pub(super) fn SessionImportDetailPane(props: DetailPaneProps) -> impl IntoView {
    view! {
        <div class=move || {
            if props.mobile_detail.get() {
                DETAIL_PANE
            } else {
                DETAIL_PANE_HIDDEN_MOBILE
            }
        }>
            {move || {
                let Some(session) = props.selected_session.get() else {
                    return view! {
                        <div class="flex-1 grid place-items-center text-[13px] text-text-muted px-6 text-center">
                            "Select a session to preview and import."
                        </div>
                    }
                    .into_any();
                };
                view! {
                    <SelectedSessionDetail props=props session=session />
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn SelectedSessionDetail(
    props: DetailPaneProps,
    session: TerminalSessionSummaryDto,
) -> impl IntoView {
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();
    let title = session_display_title(&session).to_owned();
    let harness_label = session.harness_label.clone();
    let model = session.model.clone();
    let branch = session.git_branch.clone();
    let full_id = session.session_id.clone();
    let short_id = short_session_id(&session.session_id);
    let updated_phrase = format_updated_phrase(session.updated_at_ms, props.now_ms.get_untracked());
    let imported_chat_id = session.imported_conversation_id;
    let supports_fork = session.supports_fork;
    let fallback_turn_count = session.turn_count;

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        props.preview.track();
        props.preview_loading.track();
        props.preview_error.track();
        props.import_error.track();
    });

    let effective_mode = Memo::new(move |_| {
        if supports_fork {
            props.import_mode.get()
        } else {
            TerminalSessionImportModeWire::Resume
        }
    });

    let session_for_primary = session.clone();
    let session_for_fork = session.clone();
    let session_for_cta = session.clone();
    let harness_for_turns = harness_label.clone();

    view! {
        <div class=MOBILE_BACK>
            <button
                type="button"
                class=format!("{BTN_QUIET_BASE} h-[28px] px-[9px] max-md:min-h-11 max-md:h-auto")
                on:click=move |_| props.on_mobile_back.run(())
            >
                <IconArrowLeft class="!w-3.5 !h-3.5" />
                <span>"Sessions"</span>
            </button>
        </div>

        <div class="px-[18px] pt-[14px] pb-3 border-b border-divider flex flex-col gap-1.5 flex-none">
            <div class="font-display text-[15.5px] font-[620] leading-[1.32] text-text-strong">
                {title}
            </div>
            <div class="flex items-center flex-wrap gap-1.5 text-[12px] text-text-muted">
                <span class="text-text font-[540]">{harness_label}</span>
                {model.map(|m| {
                    view! {
                        <>
                            <span>"·"</span>
                            <span>{m}</span>
                        </>
                    }
                })}
                {branch.clone().map(|br| {
                    view! {
                        <>
                            <span>"·"</span>
                            <span class="font-mono">{br}</span>
                        </>
                    }
                })}
                {updated_phrase.map(|phrase| {
                    view! {
                        <>
                            <span>"·"</span>
                            <span class="tabular-nums">{phrase}</span>
                        </>
                    }
                })}
                <span>"·"</span>
                <button
                    type="button"
                    class=COPY_ID_BTN
                    title="Copy session ID"
                    on:click=move |_| {
                        trigger_copy_with_feedback(props.copied_id, full_id.clone());
                    }
                >
                    <span>
                        {move || {
                            if props.copied_id.get() {
                                String::from("Copied")
                            } else {
                                short_id.clone()
                            }
                        }}
                    </span>
                    <Show
                        when=move || props.copied_id.get()
                        fallback=|| view! { <IconCopy class="!w-3 !h-3" /> }
                    >
                        <IconCheck class="!w-3 !h-3 text-done" />
                    </Show>
                </button>
            </div>
        </div>

        <div node_ref=well_ref class=SCROLL_WELL data-scroll-fade="false">
            <div
                node_ref=scroller_ref
                class=SCROLL_INNER
                data-scroll-inner="true"
                on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
            >
                <div class="px-[18px] pt-[14px] pb-6 flex flex-col gap-[14px]">
                    <InlineErrorCallout
                        error=props.import_error
                        dismiss_label="Dismiss import error"
                    />
                    <InlineErrorCallout
                        error=props.preview_error
                        dismiss_label="Dismiss preview error"
                    />

                    {if let Some(cid) = imported_chat_id {
                        view! {
                            <div
                                class="bs-rim-card px-3 py-2.5 flex items-start gap-2 text-[12.4px] leading-[1.45] text-text"
                                data-tone=RimTone::Done.as_data_tone()
                                on:pointermove=move |event| update_rim_pointer(&event)
                            >
                                <IconCircleCheck class="!w-3.5 !h-3.5 text-done flex-none mt-0.5" />
                                <span>
                                    "Already imported into headless chat "
                                    <strong class="font-mono text-text-strong">{format!("#{cid}")}</strong>
                                    ". Open it directly or fork a separate copy."
                                </span>
                            </div>
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="flex items-center justify-between gap-2.5 flex-wrap">
                                <div class=SEG_WELL role="group" aria-label="Import mode">
                                    <button
                                        type="button"
                                        class=SEG_BTN
                                        aria-pressed=move || {
                                            if effective_mode.get() == TerminalSessionImportModeWire::Resume {
                                                "true"
                                            } else {
                                                "false"
                                            }
                                        }
                                        disabled=move || props.importing.get()
                                        on:click=move |_| {
                                            props.import_mode.set(TerminalSessionImportModeWire::Resume);
                                        }
                                    >
                                        "Resume session"
                                    </button>
                                    {supports_fork.then(|| {
                                        view! {
                                            <button
                                                type="button"
                                                class=SEG_BTN
                                                aria-pressed=move || {
                                                    if effective_mode.get() == TerminalSessionImportModeWire::Fork {
                                                        "true"
                                                    } else {
                                                        "false"
                                                    }
                                                }
                                                disabled=move || props.importing.get()
                                                on:click=move |_| {
                                                    props.import_mode.set(TerminalSessionImportModeWire::Fork);
                                                }
                                            >
                                                <IconGitFork class="!w-3 !h-3" />
                                                <span>"Fork copy"</span>
                                            </button>
                                        }
                                    })}
                                </div>
                                <span class="text-[11.8px] text-text-muted">
                                    {move || import_mode_hint(effective_mode.get())}
                                </span>
                            </div>
                        }
                        .into_any()
                    }}

                    <div class="text-[12px] font-[560] text-text-muted flex items-center justify-between">
                        <span>"Recent transcript"</span>
                        <span class="tabular-nums">
                            {move || {
                                props.preview.with(|maybe_preview| {
                                    if let Some(resp) = maybe_preview {
                                        let count = u32::try_from(resp.turns.len())
                                            .unwrap_or(fallback_turn_count);
                                        format_turn_count_header(count, resp.truncated)
                                    } else {
                                        format_turn_count_header(fallback_turn_count, false)
                                    }
                                })
                            }}
                        </span>
                    </div>

                    <TranscriptPreviewList
                        preview=props.preview
                        preview_loading=props.preview_loading
                        preview_error=props.preview_error
                        harness_label=harness_for_turns
                    />
                </div>
            </div>
            <div class=SCROLL_FADE aria-hidden="true"></div>
        </div>

        <footer class=DETAIL_FOOTER>
            <div class="inline-flex items-center gap-1.5 text-[12px] text-text-muted min-w-0">
                {branch.map(|br| {
                    view! {
                        <>
                            <IconGitBranch class="!w-3.5 !h-3.5 flex-none" />
                            <span class="font-mono truncate">{br}</span>
                        </>
                    }
                })}
            </div>
            <div class="inline-flex items-center gap-2 ml-auto">
                {(imported_chat_id.is_some() && supports_fork).then(move || {
                    let fork_target = session_for_fork.clone();
                    view! {
                        <button
                            type="button"
                            class=format!("{BTN_QUIET_BASE} h-8 px-[11px] max-md:min-h-11 max-md:h-auto")
                            disabled=move || props.importing.get()
                            on:click=move |_| {
                                props
                                    .on_import
                                    .run((fork_target.clone(), TerminalSessionImportModeWire::Fork));
                            }
                        >
                            <IconGitFork class="!w-3.5 !h-3.5" />
                            <span>"Fork as new chat"</span>
                        </button>
                    }
                })}
                <button
                    type="button"
                    class=BTN_PRIMARY
                    disabled=move || props.importing.get()
                    on:click=move |_| {
                        if let Some(cid) = imported_chat_id {
                            props.on_open_existing.run(cid);
                        } else {
                            props
                                .on_import
                                .run((session_for_primary.clone(), effective_mode.get_untracked()));
                        }
                    }
                >
                    {move || {
                        let cta = primary_import_cta(
                            &session_for_cta,
                            effective_mode.get(),
                            props.importing.get(),
                        );
                        let label = cta.label();
                        match cta {
                            PrimaryImportCta::Importing => view! { <span>{label}</span> }.into_any(),
                            PrimaryImportCta::OpenExisting { .. } => view! {
                                <>
                                    <IconArrowUpRight class="!w-3.5 !h-3.5" />
                                    <span>{label}</span>
                                </>
                            }
                            .into_any(),
                            PrimaryImportCta::ForkAndResume => view! {
                                <>
                                    <IconGitFork class="!w-3.5 !h-3.5" />
                                    <span>{label}</span>
                                </>
                            }
                            .into_any(),
                            PrimaryImportCta::ImportAndResume => view! {
                                <>
                                    <IconArrowDown class="!w-3.5 !h-3.5" />
                                    <span>{label}</span>
                                </>
                            }
                            .into_any(),
                        }
                    }}
                </button>
            </div>
        </footer>
    }
}

#[component]
fn InlineErrorCallout(
    error: RwSignal<Option<String>>,
    dismiss_label: &'static str,
) -> impl IntoView {
    view! {
        <Show when=move || error.with(Option::is_some)>
            <div
                class="bs-rim-left px-3 py-2.5 flex items-start gap-2 text-[12.4px] text-text"
                data-tone=RimTone::Failed.as_data_tone()
                role="alert"
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none mt-0.5" />
                <span class="flex-1 min-w-0 break-words">
                    {move || error.get().unwrap_or_default()}
                </span>
                <button
                    type="button"
                    class="w-5 h-5 rounded grid place-items-center text-text-muted hover:text-text-strong flex-none cursor-pointer"
                    aria-label=dismiss_label
                    on:click=move |_| error.set(None)
                >
                    <IconClose class="!w-3 !h-3" />
                </button>
            </div>
        </Show>
    }
}

#[component]
fn TranscriptPreviewList(
    preview: RwSignal<Option<TerminalSessionPreviewResponse>>,
    preview_loading: RwSignal<bool>,
    preview_error: RwSignal<Option<String>>,
    harness_label: String,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-2.5">
            {move || {
                if preview_loading.get() && preview.with(Option::is_none) {
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "Loading transcript preview…"
                        </div>
                    }
                    .into_any();
                }
                let Some(resp) = preview.get() else {
                    if preview_error.with(Option::is_some) {
                        return ().into_any();
                    }
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "No transcript preview available for this session."
                        </div>
                    }
                    .into_any();
                };
                if resp.turns.is_empty() {
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "No readable messages found in this session store."
                        </div>
                    }
                    .into_any();
                }
                let assistant_label = harness_label.clone();
                view! {
                    <>
                        {resp.truncated.then(|| {
                            view! {
                                <div class="text-[11.5px] text-text-faint">
                                    "Showing most recent turns · full context resumes in harness"
                                </div>
                            }
                        })}
                        {resp
                            .turns
                            .into_iter()
                            .map(|turn| {
                                let role_label = match turn.role {
                                    TerminalSessionPreviewRoleWire::User => String::from("You"),
                                    TerminalSessionPreviewRoleWire::Assistant
                                    | TerminalSessionPreviewRoleWire::Unknown => assistant_label.clone(),
                                };
                                view! {
                                    <div class=TX_TURN>
                                        <div class="text-[11.2px] font-semibold text-text-muted">
                                            {role_label}
                                        </div>
                                        <div class="text-[12.5px] leading-[1.5] text-text whitespace-pre-wrap break-words">
                                            {turn.text}
                                        </div>
                                    </div>
                                }
                            })
                            .collect_view()}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}
