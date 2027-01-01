// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{PathConflictActionWire, PathConflictDetails, PathConflictKindWire};
use leptos::ev::KeyboardEvent;
use leptos::html;
use leptos::prelude::*;

use super::{CLOSE_BTN_CLS, TOUCH_H, focus_dialog_node};
use crate::icons::{IconAlertCircle, IconClose, IconFolder};
use crate::styles::{BTN, BTN_DANGER};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeConflictState {
    pub(crate) branch: Option<String>,
    pub(crate) details: PathConflictDetails,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorktreeConflictResolution {
    pub(crate) action: PathConflictActionWire,
    pub(crate) force: bool,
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
pub(crate) fn WorktreeConflictPrompt(
    conflict: RwSignal<Option<WorktreeConflictState>>,
    busy: RwSignal<bool>,
    on_resolve: Callback<WorktreeConflictResolution>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Div>::new();
    let confirm_dirty_delete = RwSignal::new(false);
    let reset_and_focus = Effect::new(move |prev: Option<Option<WorktreeConflictState>>| {
        let current = conflict.get();
        if prev.as_ref() != Some(&current) {
            confirm_dirty_delete.set(false);
            if current.is_some() {
                focus_dialog_node(dialog_ref);
            }
        }
        current
    });
    on_cleanup(move || reset_and_focus.stop());

    move || {
        let current = conflict.get()?;
        let details = current.details;
        let is_dirty = details.is_dirty;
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
                node_ref=dialog_ref
                tabindex="-1"
                class="p-2.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--warn-ring)] flex flex-col gap-2 focus:outline-none focus-visible:outline-2 focus-visible:outline-focus"
                role="alertdialog"
                aria-label="Worktree folder already exists"
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Escape" && !busy.get_untracked() {
                        event.stop_propagation();
                        event.prevent_default();
                        if confirm_dirty_delete.get_untracked() {
                            confirm_dirty_delete.set(false);
                        } else {
                            conflict.set(None);
                        }
                    }
                }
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
                        class=CLOSE_BTN_CLS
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

                {is_dirty.then(|| view! {
                    <p class="text-[11.5px] leading-snug text-danger-text" role="alert">
                        "Uncommitted changes exist in this folder. Deleting it permanently discards those changes."
                    </p>
                })}

                {move || render_conflict_actions(
                    is_dirty,
                    confirm_dirty_delete,
                    &actions,
                    busy,
                    on_resolve,
                )}
            </div>
        })
    }
}

fn render_conflict_actions(
    is_dirty: bool,
    confirm_dirty_delete: RwSignal<bool>,
    actions: &[(PathConflictActionWire, &'static str)],
    busy: RwSignal<bool>,
    on_resolve: Callback<WorktreeConflictResolution>,
) -> AnyView {
    if is_dirty && confirm_dirty_delete.get() {
        return view! {
            <div class="flex flex-wrap items-center justify-end gap-1.5">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    disabled=move || busy.get()
                    on:click=move |_| confirm_dirty_delete.set(false)
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_DANGER} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    disabled=move || busy.get()
                    on:click=move |_| {
                        on_resolve.run(WorktreeConflictResolution {
                            action: PathConflictActionWire::Delete,
                            force: true,
                        });
                    }
                >
                    {move || if busy.get() { "Deleting…" } else { "Force delete and replace" }}
                </button>
            </div>
        }
        .into_any();
    }
    let action_list = actions.to_vec();
    view! {
        <div class="flex flex-wrap items-center gap-1.5">
            {action_list
                .into_iter()
                .map(|(action, label)| {
                    let cls = if action == PathConflictActionWire::Delete {
                        format!("{BTN_DANGER} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    } else {
                        format!("{BTN} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    };
                    view! {
                        <button
                            type="button"
                            class=cls
                            disabled=move || busy.get()
                            on:click=move |_| {
                                if is_dirty && action == PathConflictActionWire::Delete {
                                    confirm_dirty_delete.set(true);
                                } else {
                                    on_resolve.run(WorktreeConflictResolution {
                                        action,
                                        force: false,
                                    });
                                }
                            }
                        >
                            {label}
                        </button>
                    }
                })
                .collect_view()}
        </div>
    }
    .into_any()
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
