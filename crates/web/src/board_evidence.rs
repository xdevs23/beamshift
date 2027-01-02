// SPDX-License-Identifier: AGPL-3.0-only

mod actions;
mod copy;
mod focus;
mod modal;
mod resolve;
#[cfg(test)]
mod tests;
mod text_viewer;

use beamshift_contracts::{TaskEvidenceKindWire, TaskEvidenceRecord, TaskRecord};
use leptos::prelude::*;

use crate::board_form::AuthorBadge;
use crate::board_state::BoardCtx;
use crate::icons::{IconExternalLink, IconFile, IconFileText, IconLink, IconTerminal};
use crate::markdown::render_markdown;
use crate::sidepane::{SidepaneCtx, SidepaneTab};
use crate::staged_attachments::format_file_size;

use actions::render_evidence_actions;
use modal::EvidencePreviewModal;
use resolve::{
    EvidenceModalTarget, EvidencePreviewKind, EvidenceScopeOwned, ResolvedFileEvidence,
    ResolvedLinkEvidence, evidence_markdown_scope, resolve_file_evidence, resolve_link_evidence,
};

const TOUCH_HEIGHT: &str = "max-md:min-h-11 [@media(pointer:coarse)]:min-h-11";
const TOUCH_TARGET: &str = "max-md:min-h-11 max-md:min-w-11 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11";
const SCROLL_REGION_FOCUS: &str = "focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-accent";

const fn evidence_kind_label(kind: TaskEvidenceKindWire) -> &'static str {
    match kind {
        TaskEvidenceKindWire::Command => "Command",
        TaskEvidenceKindWire::File => "File",
        TaskEvidenceKindWire::Link => "Link",
        TaskEvidenceKindWire::Note => "Note",
        TaskEvidenceKindWire::Unknown => "Evidence",
    }
}

#[component]
fn EvidenceKindIcon(kind: TaskEvidenceKindWire) -> impl IntoView {
    match kind {
        TaskEvidenceKindWire::Command => {
            view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any()
        }
        TaskEvidenceKindWire::File => view! { <IconFile class="!w-3.5 !h-3.5" /> }.into_any(),
        TaskEvidenceKindWire::Link => view! { <IconLink class="!w-3.5 !h-3.5" /> }.into_any(),
        TaskEvidenceKindWire::Note | TaskEvidenceKindWire::Unknown => {
            view! { <IconFileText class="!w-3.5 !h-3.5" /> }.into_any()
        }
    }
}

#[component]
pub fn TaskEvidenceSection(
    ctx: BoardCtx,
    sidepane: SidepaneCtx,
    task_id: i64,
    task: Memo<Option<TaskRecord>>,
) -> impl IntoView {
    let items = ctx.task_items(task_id, |snapshot| &snapshot.evidence, |item| item.task_id);
    let preview_target = RwSignal::new(Option::<EvidenceModalTarget>::None);
    let pane_visible = Memo::new(move |_| {
        ctx.project_id.get().is_some_and(|project_id| {
            sidepane.is_tab_visible(&SidepaneTab::Task {
                project_id,
                task_id,
            })
        })
    });
    let scope = Memo::new(move |_| EvidenceScopeOwned {
        project_id: ctx.project_id.get().unwrap_or_default(),
        project_root: ctx.project_root.get().unwrap_or_default(),
        worktree_id: task.with(|current| {
            current
                .as_ref()
                .and_then(|record| record.checkout.as_ref())
                .map(|checkout| checkout.worktree_id.clone())
        }),
    });

    view! {
        <section class="flex flex-col gap-[9px]">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Evidence"</h3>
                <span class="text-[12px] text-text-muted tabular-nums">
                    {move || items.with(Vec::len)}
                </span>
            </div>
            <Show
                when=move || items.with(|list| !list.is_empty())
                fallback=|| view! {
                    <p class="text-[12.5px] text-text-muted">"No agent evidence yet."</p>
                }
            >
                <ul class="flex flex-col gap-2">
                    <For
                        each=move || items.get()
                        key=|item| (item.id, item.updated_at, item.has_content)
                        children=move |item| view! {
                            <EvidenceRow
                                item=item
                                scope=scope
                                preview_target=preview_target
                            />
                        }
                    />
                </ul>
            </Show>
            <EvidencePreviewModal target=preview_target owner_visible=pane_visible />
        </section>
    }
}

#[component]
fn EvidenceRow(
    item: TaskEvidenceRecord,
    scope: Memo<EvidenceScopeOwned>,
    preview_target: RwSignal<Option<EvidenceModalTarget>>,
) -> impl IntoView {
    let kind_label = evidence_kind_label(item.kind);
    let item_store = StoredValue::new(item.clone());
    let title = item.title.clone();
    let title_tooltip = item.title.clone();
    let summary = item.summary.trim().to_owned();
    let size_label = item.size_bytes.map(format_file_size);

    view! {
        <li class="flex items-start gap-2.5 p-2.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)]">
            <span
                class="w-7 h-7 rounded-[7px] bg-surface-hi text-text-muted shadow-[inset_0_0_0_1px_var(--border)] grid place-items-center flex-none mt-px"
                role="img"
                title=kind_label
                aria-label=kind_label
            >
                <EvidenceKindIcon kind=item.kind />
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-1.5">
                <div class="flex items-center gap-1.5 min-w-0">
                    <span
                        class="text-[13px] font-[560] text-text-strong overflow-hidden text-ellipsis whitespace-nowrap flex-1 min-w-0"
                        title=title_tooltip
                    >
                        {title}
                    </span>
                    {size_label.map(|label| view! {
                        <span class="text-[11px] text-text-muted tabular-nums whitespace-nowrap flex-none">
                            {label}
                        </span>
                    })}
                    <AuthorBadge kind=item.author_kind label=item.author_label />
                </div>
                {move || {
                    let current_scope = scope.get();
                    item_store.with_value(|record| {
                        render_evidence_reference(record, &current_scope, preview_target)
                    })
                }}
                {(!summary.is_empty()).then(|| {
                    let summary_store = StoredValue::new(summary);
                    view! {
                        {move || {
                            let current_scope = scope.get();
                            summary_store.with_value(|text| {
                                let md_scope = evidence_markdown_scope(
                                    &current_scope.project_id,
                                    &current_scope.project_root,
                                    current_scope.worktree_id.as_deref(),
                                );
                                render_markdown(
                                    text,
                                    md_scope,
                                    "mt-0.5 text-[12.2px] leading-[1.45] text-text-muted gap-1.5",
                                )
                            })
                        }}
                    }
                })}
                {move || {
                    let current_scope = scope.get();
                    item_store.with_value(|record| {
                        render_evidence_actions(record, &current_scope, preview_target)
                    })
                }}
            </div>
        </li>
    }
}

fn render_evidence_reference(
    item: &TaskEvidenceRecord,
    scope: &EvidenceScopeOwned,
    preview_target: RwSignal<Option<EvidenceModalTarget>>,
) -> AnyView {
    let reference = item.reference.trim();
    match item.kind {
        TaskEvidenceKindWire::File => {
            let resolved = resolve_file_evidence(
                item,
                &scope.project_id,
                &scope.project_root,
                scope.worktree_id.as_deref(),
            );
            render_file_reference_body(item, reference, resolved.as_ref(), scope, preview_target)
        }
        TaskEvidenceKindWire::Link => {
            if reference.is_empty() {
                return ().into_any();
            }
            match resolve_link_evidence(
                reference,
                &scope.project_id,
                &scope.project_root,
                scope.worktree_id.as_deref(),
            ) {
                ResolvedLinkEvidence::External(url) => {
                    let tooltip = url.clone();
                    let label = url.clone();
                    view! {
                        <a
                            href=url
                            target="_blank"
                            rel="noopener noreferrer"
                            title=tooltip
                            class="inline-flex items-center gap-1 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[5px] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 font-mono text-[11.5px] text-text underline decoration-border-strong underline-offset-2 hover:decoration-text-muted max-w-full overflow-hidden"
                        >
                            <span class="overflow-hidden text-ellipsis whitespace-nowrap">{label}</span>
                            <IconExternalLink class="!w-3 !h-3 flex-none text-text-muted" />
                        </a>
                    }
                    .into_any()
                }
                ResolvedLinkEvidence::ProjectFile(resolved) => render_file_reference_body(
                    item,
                    reference,
                    Some(&resolved),
                    scope,
                    preview_target,
                ),
                ResolvedLinkEvidence::Plain => {
                    let text = reference.to_owned();
                    let tooltip = text.clone();
                    view! {
                        <div
                            class="font-mono text-[11.5px] text-text-muted overflow-hidden text-ellipsis whitespace-nowrap"
                            title=tooltip
                        >
                            {text}
                        </div>
                    }
                    .into_any()
                }
            }
        }
        TaskEvidenceKindWire::Command => {
            if reference.is_empty() {
                return ().into_any();
            }
            let shown = format!("$ {reference}");
            let tooltip = reference.to_owned();
            view! {
                <div
                    class="font-mono text-[11.5px] text-text-muted overflow-hidden text-ellipsis whitespace-nowrap"
                    title=tooltip
                >
                    {shown}
                </div>
            }
            .into_any()
        }
        TaskEvidenceKindWire::Note | TaskEvidenceKindWire::Unknown => {
            if reference.is_empty() {
                return ().into_any();
            }
            let text = reference.to_owned();
            let tooltip = text.clone();
            view! {
                <div
                    class="font-mono text-[11.5px] text-text-muted overflow-hidden text-ellipsis whitespace-nowrap"
                    title=tooltip
                >
                    {text}
                </div>
            }
            .into_any()
        }
    }
}

fn render_file_reference_body(
    item: &TaskEvidenceRecord,
    reference: &str,
    resolved: Option<&ResolvedFileEvidence>,
    scope: &EvidenceScopeOwned,
    preview_target: RwSignal<Option<EvidenceModalTarget>>,
) -> AnyView {
    let thumbnail = resolved.and_then(|file| {
        (file.preview_kind == EvidencePreviewKind::Image).then(|| {
            let src = file.inline_url.clone();
            let alt = item.title.clone();
            let target = EvidenceModalTarget::File {
                title: item.title.clone(),
                summary: item.summary.clone(),
                reference: item.reference.clone(),
                resolved: file.clone(),
                scope: scope.clone(),
            };
            let aria = format!("Preview {}", file.filename);
            view! {
                <button
                    type="button"
                    aria-label=aria
                    class="group/thumb relative block w-full max-w-[260px] h-[132px] rounded-[8px] overflow-hidden bg-canvas cursor-pointer text-left focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| preview_target.set(Some(target.clone()))
                >
                    <img
                        src=src
                        alt=alt
                        loading="lazy"
                        class="w-full h-full object-cover block motion-safe:group-hover/thumb:scale-[1.02] motion-safe:transition-transform motion-safe:duration-150"
                    />
                    <span
                        aria-hidden="true"
                        class="pointer-events-none absolute inset-0 rounded-[inherit] shadow-[inset_0_0_0_1px_var(--border-strong)] group-hover/thumb:shadow-[inset_0_0_0_1px_var(--focus)]"
                    ></span>
                </button>
            }
        })
    });

    let display_ref = if reference.is_empty() {
        resolved.map(|file| file.filename.clone())
    } else {
        Some(reference.to_owned())
    };

    view! {
        <div class="flex flex-col gap-1.5 min-w-0">
            {thumbnail}
            {display_ref.map(|path| {
                let tooltip = path.clone();
                view! {
                    <div
                        class="font-mono text-[11.5px] text-text-muted overflow-hidden text-ellipsis whitespace-nowrap"
                        title=tooltip
                    >
                        {path}
                    </div>
                }
            })}
        </div>
    }
    .into_any()
}
