// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{TaskEvidenceKindWire, TaskEvidenceRecord};
use leptos::prelude::*;

use crate::icons::{IconDownload, IconExternalLink, IconEye};

use super::copy::EvidenceCopyButton;
use super::resolve::{
    EvidenceModalTarget, EvidenceScopeOwned, ResolvedFileEvidence, ResolvedLinkEvidence,
    resolve_file_evidence, resolve_link_evidence, should_offer_expand,
};

const ACTION_BTN: &str = "inline-flex items-center gap-1.5 min-h-7 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 max-md:px-3 rounded-[7px] text-[12px] font-medium text-text bg-surface-hi hover:bg-active hover:text-text-strong shadow-[inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(super) fn render_evidence_actions(
    item: &TaskEvidenceRecord,
    scope: &EvidenceScopeOwned,
    preview_target: RwSignal<Option<EvidenceModalTarget>>,
) -> AnyView {
    match item.kind {
        TaskEvidenceKindWire::File => {
            let Some(resolved) = resolve_file_evidence(
                item,
                &scope.project_id,
                &scope.project_root,
                scope.worktree_id.as_deref(),
            ) else {
                return ().into_any();
            };
            render_file_action_row(item, resolved, scope, preview_target)
        }
        TaskEvidenceKindWire::Link => {
            let reference = item.reference.trim();
            match resolve_link_evidence(
                reference,
                &scope.project_id,
                &scope.project_root,
                scope.worktree_id.as_deref(),
            ) {
                ResolvedLinkEvidence::External(url) => view! {
                    <div class="flex flex-wrap items-center gap-1.5 pt-0.5">
                        <a
                            href=url
                            target="_blank"
                            rel="noopener noreferrer"
                            class=ACTION_BTN
                        >
                            <IconExternalLink class="!w-3.5 !h-3.5" />
                            <span>"Open in new tab"</span>
                        </a>
                    </div>
                }
                .into_any(),
                ResolvedLinkEvidence::ProjectFile(resolved) => {
                    render_file_action_row(item, resolved, scope, preview_target)
                }
                ResolvedLinkEvidence::Plain => ().into_any(),
            }
        }
        TaskEvidenceKindWire::Command | TaskEvidenceKindWire::Note => {
            let reference = item.reference.trim().to_owned();
            let can_copy = !reference.is_empty();
            let can_expand = should_offer_expand(item);
            if !can_copy && !can_expand {
                return ().into_any();
            }
            let detail_target = EvidenceModalTarget::Detail {
                kind: item.kind,
                title: item.title.clone(),
                summary: item.summary.clone(),
                reference: item.reference.clone(),
                scope: scope.clone(),
            };
            let copy_label = if item.kind == TaskEvidenceKindWire::Command {
                "Copy command"
            } else {
                "Copy"
            };
            view! {
                <div class="flex flex-wrap items-center gap-1.5 pt-0.5">
                    {can_copy.then(|| view! {
                        <EvidenceCopyButton text=reference label=copy_label class=ACTION_BTN />
                    })}
                    {can_expand.then(|| view! {
                        <button
                            type="button"
                            class=ACTION_BTN
                            on:click=move |_| preview_target.set(Some(detail_target.clone()))
                        >
                            <IconEye class="!w-3.5 !h-3.5" />
                            <span>"View full"</span>
                        </button>
                    })}
                </div>
            }
            .into_any()
        }
        TaskEvidenceKindWire::Unknown => ().into_any(),
    }
}

fn render_file_action_row(
    item: &TaskEvidenceRecord,
    resolved: ResolvedFileEvidence,
    scope: &EvidenceScopeOwned,
    preview_target: RwSignal<Option<EvidenceModalTarget>>,
) -> AnyView {
    let can_preview = resolved.supports_in_app_preview();
    let inline_url = resolved.inline_url.clone();
    let download_url = resolved.download_url.clone();
    let filename = resolved.filename.clone();
    let modal_target = EvidenceModalTarget::File {
        title: item.title.clone(),
        summary: item.summary.clone(),
        reference: item.reference.clone(),
        resolved,
        scope: scope.clone(),
    };

    view! {
        <div class="flex flex-wrap items-center gap-1.5 pt-0.5">
            {can_preview.then(|| view! {
                <button
                    type="button"
                    class=ACTION_BTN
                    on:click=move |_| preview_target.set(Some(modal_target.clone()))
                >
                    <IconEye class="!w-3.5 !h-3.5" />
                    <span>"Preview"</span>
                </button>
            })}
            <a
                href=inline_url
                target="_blank"
                rel="noopener noreferrer"
                class=ACTION_BTN
            >
                <IconExternalLink class="!w-3.5 !h-3.5" />
                <span>"Open in new tab"</span>
            </a>
            <a
                href=download_url
                download=filename
                class=ACTION_BTN
            >
                <IconDownload class="!w-3.5 !h-3.5" />
                <span>"Download"</span>
            </a>
        </div>
    }
    .into_any()
}
