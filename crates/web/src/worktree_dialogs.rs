// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{PathConflictActionWire, PathConflictDetails, PathConflictKindWire};
use leptos::prelude::*;

use crate::icons::{IconAlertCircle, IconClose, IconFolder};
use crate::styles::{BTN, BTN_DANGER};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeDeleteTarget {
    pub(crate) worktree_id: String,
    pub(crate) branch_label: String,
    pub(crate) path: String,
    pub(crate) is_dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeDeletePromptState {
    pub(crate) target: WorktreeDeleteTarget,
    pub(crate) delete_files: bool,
    pub(crate) dirty_conflict: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeDeleteConfirmAction {
    pub(crate) worktree_id: String,
    pub(crate) branch_label: String,
    pub(crate) delete_files: bool,
    pub(crate) force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeConflictState {
    pub(crate) branch: Option<String>,
    pub(crate) details: PathConflictDetails,
}

#[must_use]
pub(crate) const fn conflict_action_label(action: PathConflictActionWire) -> Option<&'static str> {
    match action {
        PathConflictActionWire::Reuse => Some("Reuse existing"),
        PathConflictActionWire::Convert => Some("Convert folder"),
        PathConflictActionWire::MoveAside => Some("Move aside"),
        PathConflictActionWire::Delete => Some("Delete and replace"),
        PathConflictActionWire::Unknown => None,
    }
}

#[must_use]
pub(crate) const fn conflict_kind_summary(kind: PathConflictKindWire) -> &'static str {
    match kind {
        PathConflictKindWire::ManagedWorktree => "Kept worktree checkout found on disk",
        PathConflictKindWire::ExistingGitRepo => "Existing Git repository found on disk",
        PathConflictKindWire::NonEmptyDirectory => "Non-empty folder found on disk",
        PathConflictKindWire::EmptyDirectory => "Empty folder found on disk",
        PathConflictKindWire::ManagedRepo => "Managed repository folder found on disk",
        PathConflictKindWire::Unknown => "Existing folder found on disk",
    }
}

#[component]
pub(crate) fn WorktreeDeletePrompt(
    state: RwSignal<Option<WorktreeDeletePromptState>>,
    deleting: Memo<bool>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    move || {
        let current = state.get()?;
        let target = current.target.clone();
        let target_path_title = target.path.clone();
        let delete_files = current.delete_files;
        let dirty_conflict = current.dirty_conflict.clone();

        Some(view! {
            <div
                class="p-2.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-2"
                role="alertdialog"
                aria-label="Remove worktree"
            >
                <div class="flex items-start justify-between gap-2 min-w-0">
                    <div class="min-w-0">
                        <div class="text-[12.5px] font-semibold text-text-strong truncate">
                            {format!("Remove {}", target.branch_label)}
                        </div>
                        <div class="font-mono text-[11px] text-text-faint truncate" title=target_path_title>
                            {target.path.clone()}
                        </div>
                    </div>
                    <button
                        type="button"
                        class="w-7 h-7 max-md:w-11 max-md:h-11 flex-none rounded-[7px] grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong cursor-pointer"
                        aria-label="Cancel worktree removal"
                        disabled=move || deleting.get()
                        on:click=move |_| state.set(None)
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>

                {if let Some(conflict_msg) = dirty_conflict {
                    render_dirty_conflict_body(target, conflict_msg, deleting, on_confirm).into_any()
                } else {
                    render_delete_choice_body(state, target, delete_files, deleting, on_confirm)
                        .into_any()
                }}
            </div>
        })
    }
}

fn render_dirty_conflict_body(
    target: WorktreeDeleteTarget,
    conflict_msg: String,
    deleting: Memo<bool>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    let branch_for_keep = target.branch_label.clone();
    let id_for_keep = target.worktree_id.clone();
    let branch_for_force = target.branch_label;
    let id_for_force = target.worktree_id;
    view! {
        <div class="flex flex-col gap-2">
            <p class="text-[12px] text-danger-text leading-snug" role="alert">
                {conflict_msg}
            </p>
            <div class="flex flex-wrap items-center justify-end gap-1.5">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                    disabled=move || deleting.get()
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_keep.clone(),
                            branch_label: branch_for_keep.clone(),
                            delete_files: false,
                            force: false,
                        });
                    }
                >
                    "Keep files instead"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_DANGER} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                    disabled=move || deleting.get()
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_force.clone(),
                            branch_label: branch_for_force.clone(),
                            delete_files: true,
                            force: true,
                        });
                    }
                >
                    {move || if deleting.get() { "Deleting…" } else { "Force delete files" }}
                </button>
            </div>
        </div>
    }
}

fn render_delete_choice_body(
    state: RwSignal<Option<WorktreeDeletePromptState>>,
    target: WorktreeDeleteTarget,
    delete_files: bool,
    deleting: Memo<bool>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    let is_dirty = target.is_dirty;
    let id_for_confirm = target.worktree_id;
    let branch_for_confirm = target.branch_label;
    view! {
        <div class="flex flex-col gap-2">
            <div class="flex flex-wrap gap-1.5" role="radiogroup" aria-label="Worktree files on disk">
                <button
                    type="button"
                    role="radio"
                    aria-checked=if delete_files { "false" } else { "true" }
                    disabled=move || deleting.get()
                    class=choice_btn_class(!delete_files, false)
                    on:click=move |_| {
                        state.update(|slot| {
                            if let Some(s) = slot.as_mut() {
                                s.delete_files = false;
                                s.dirty_conflict = None;
                            }
                        });
                    }
                >
                    "Keep files on disk"
                </button>
                <button
                    type="button"
                    role="radio"
                    aria-checked=if delete_files { "true" } else { "false" }
                    disabled=move || deleting.get()
                    class=choice_btn_class(delete_files, true)
                    on:click=move |_| {
                        state.update(|slot| {
                            if let Some(s) = slot.as_mut() {
                                s.delete_files = true;
                                s.dirty_conflict = None;
                            }
                        });
                    }
                >
                    "Delete files on disk"
                </button>
            </div>
            <p class=if delete_files {
                "text-[11.5px] leading-snug text-danger-text"
            } else {
                "text-[11.5px] leading-snug text-text-muted"
            }>
                {match (delete_files, is_dirty) {
                    (false, _) => "Removes this worktree from Beamshift. Files stay on disk.",
                    (true, false) => "Permanently deletes this worktree folder from disk.",
                    (true, true) => "This worktree has uncommitted changes. Deleting files checks for changes before removing the folder.",
                }}
            </p>
            <div class="flex items-center justify-end gap-1.5">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                    disabled=move || deleting.get()
                    on:click=move |_| state.set(None)
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_DANGER} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                    disabled=move || deleting.get()
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_confirm.clone(),
                            branch_label: branch_for_confirm.clone(),
                            delete_files,
                            force: false,
                        });
                    }
                >
                    {move || match (deleting.get(), delete_files) {
                        (true, true) => "Deleting…",
                        (true, false) => "Removing…",
                        (false, true) => "Delete files",
                        (false, false) => "Remove worktree",
                    }}
                </button>
            </div>
        </div>
    }
}

#[component]
pub(crate) fn WorktreeConflictPrompt(
    conflict: RwSignal<Option<WorktreeConflictState>>,
    busy: RwSignal<bool>,
    on_resolve: Callback<PathConflictActionWire>,
) -> impl IntoView {
    move || {
        let current = conflict.get()?;
        let details = current.details;
        let kind_text = conflict_kind_summary(details.kind);
        let hint_text = details.hint.clone();
        let existing_path = details.existing_path.clone();
        let existing_path_title = details.existing_path;
        let actions: Vec<(PathConflictActionWire, &'static str)> = details
            .allowed_actions
            .into_iter()
            .filter_map(|action| conflict_action_label(action).map(|label| (action, label)))
            .collect();

        Some(view! {
            <div
                class="p-2.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--warn-ring)] flex flex-col gap-2"
                role="alertdialog"
                aria-label="Worktree folder already exists"
            >
                <div class="flex items-start justify-between gap-2 min-w-0">
                    <div class="flex items-start gap-2 min-w-0">
                        <IconAlertCircle class="!w-4 !h-4 text-warn flex-none mt-0.5" />
                        <div class="min-w-0 flex flex-col gap-0.5">
                            <span class="text-[12.5px] font-semibold text-text-strong">
                                "Folder already exists"
                            </span>
                            <span class="text-[11.5px] text-text-muted">
                                {kind_text}
                            </span>
                        </div>
                    </div>
                    <button
                        type="button"
                        class="w-7 h-7 max-md:w-11 max-md:h-11 flex-none rounded-[7px] grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong cursor-pointer"
                        aria-label="Dismiss folder conflict"
                        disabled=move || busy.get()
                        on:click=move |_| conflict.set(None)
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>

                <div class="flex items-center gap-1.5 px-2 py-1.5 rounded-md bg-surface text-[11px] font-mono text-text min-w-0">
                    <IconFolder class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                    <span class="truncate" title=existing_path_title>{existing_path}</span>
                </div>

                {hint_text.map(|hint| view! {
                    <p class="text-[11.5px] leading-snug text-text-muted">{hint}</p>
                })}

                <div class="flex flex-wrap items-center gap-1.5">
                    {actions
                        .into_iter()
                        .map(|(action, label)| {
                            let cls = if action == PathConflictActionWire::Delete {
                                format!("{BTN_DANGER} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                            } else {
                                format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-xs")
                            };
                            view! {
                                <button
                                    type="button"
                                    class=cls
                                    disabled=move || busy.get()
                                    on:click=move |_| on_resolve.run(action)
                                >
                                    {label}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>
        })
    }
}

const fn choice_btn_class(selected: bool, destructive: bool) -> &'static str {
    match (selected, destructive) {
        (true, true) => {
            "min-h-8 max-md:min-h-11 px-2.5 rounded-[7px] bg-danger text-on-tile text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (true, false) => {
            "min-h-8 max-md:min-h-11 px-2.5 rounded-[7px] bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border)] text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (false, _) => {
            "min-h-8 max-md:min-h-11 px-2.5 rounded-[7px] bg-surface-hi hover:bg-hover text-text-muted hover:text-text shadow-[inset_0_0_0_1px_var(--border)] text-xs font-medium transition-colors cursor-pointer disabled:opacity-45"
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{PathConflictActionWire, PathConflictKindWire};

    use super::{conflict_action_label, conflict_kind_summary};

    #[test]
    fn conflict_labels_cover_all_known_actions_and_kinds_without_forbidden_punctuation() {
        for action in [
            PathConflictActionWire::Reuse,
            PathConflictActionWire::Convert,
            PathConflictActionWire::MoveAside,
            PathConflictActionWire::Delete,
        ] {
            let label = conflict_action_label(action);
            assert!(label.is_some());
            if let Some(text) = label {
                assert!(!text.contains('—'));
                assert!(!text.contains(';'));
            }
        }
        assert_eq!(conflict_action_label(PathConflictActionWire::Unknown), None);

        for kind in [
            PathConflictKindWire::ManagedWorktree,
            PathConflictKindWire::ExistingGitRepo,
            PathConflictKindWire::NonEmptyDirectory,
            PathConflictKindWire::EmptyDirectory,
            PathConflictKindWire::ManagedRepo,
            PathConflictKindWire::Unknown,
        ] {
            let summary = conflict_kind_summary(kind);
            assert!(!summary.is_empty());
            assert!(!summary.contains('—'));
            assert!(!summary.contains(';'));
        }
    }
}
