// SPDX-License-Identifier: AGPL-3.0-only

mod conflict;

use leptos::ev::KeyboardEvent;
use leptos::html;
use leptos::prelude::*;

use crate::icons::IconClose;
use crate::styles::{BTN, BTN_DANGER};

pub(crate) use self::conflict::{
    WorktreeConflictPrompt, WorktreeConflictResolution, WorktreeConflictState,
};

pub(super) const TOUCH_H: &str = "max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11";
pub(super) const CLOSE_BTN_CLS: &str = "w-7 h-7 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 flex-none rounded-[7px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeleteBusyAction {
    Keep,
    Delete,
    ForceDelete,
}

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

pub(super) fn focus_dialog_node(node_ref: NodeRef<html::Div>) {
    request_animation_frame(move || {
        if let Some(el) = node_ref.try_get_untracked().flatten() {
            drop(el.focus());
        }
    });
}

#[component]
pub(crate) fn WorktreeDeletePrompt(
    state: RwSignal<Option<WorktreeDeletePromptState>>,
    busy_action: Memo<Option<DeleteBusyAction>>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Div>::new();
    let is_open = Memo::new(move |_| state.with(Option::is_some));
    let focus_fx = Effect::new(move |prev: Option<bool>| {
        let open = is_open.get();
        if open && !prev.unwrap_or(false) {
            focus_dialog_node(dialog_ref);
        }
        open
    });
    on_cleanup(move || focus_fx.stop());

    let any_busy = Memo::new(move |_| busy_action.with(Option::is_some));

    move || {
        let current = state.get()?;
        let target = current.target.clone();
        let target_path_title = target.path.clone();
        let delete_files = current.delete_files;
        let dirty_conflict = current.dirty_conflict.clone();

        Some(view! {
            <div
                node_ref=dialog_ref
                tabindex="-1"
                class="p-2.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-2 focus:outline-none focus-visible:outline-2 focus-visible:outline-focus"
                role="alertdialog"
                aria-label="Remove worktree"
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Escape" && !any_busy.get_untracked() {
                        event.stop_propagation();
                        event.prevent_default();
                        state.set(None);
                    }
                }
            >
                <div class="flex items-start justify-between gap-2 min-w-0">
                    <div class="min-w-0">
                        <div class="text-[12.5px] font-semibold text-text-strong truncate">
                            {format!("Remove {}", target.branch_label)}
                        </div>
                        <div class="font-mono text-[11px] text-text-muted truncate" title=target_path_title>
                            {target.path.clone()}
                        </div>
                    </div>
                    <button
                        type="button"
                        class=CLOSE_BTN_CLS
                        aria-label="Cancel worktree removal"
                        disabled=move || any_busy.get()
                        on:click=move |_| state.set(None)
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>

                {if let Some(conflict_msg) = dirty_conflict {
                    render_dirty_conflict_body(target, conflict_msg, busy_action, on_confirm)
                        .into_any()
                } else {
                    render_delete_choice_body(state, target, delete_files, busy_action, on_confirm)
                        .into_any()
                }}
            </div>
        })
    }
}

fn render_dirty_conflict_body(
    target: WorktreeDeleteTarget,
    conflict_msg: String,
    busy_action: Memo<Option<DeleteBusyAction>>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    let branch_for_keep = target.branch_label.clone();
    let id_for_keep = target.worktree_id.clone();
    let branch_for_force = target.branch_label;
    let id_for_force = target.worktree_id;
    let any_busy = move || busy_action.with(Option::is_some);
    view! {
        <div class="flex flex-col gap-2">
            <p class="text-[12px] text-danger-text leading-snug" role="alert">
                {conflict_msg}
            </p>
            <div class="flex flex-wrap items-center justify-end gap-1.5">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    disabled=any_busy
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_keep.clone(),
                            branch_label: branch_for_keep.clone(),
                            delete_files: false,
                            force: false,
                        });
                    }
                >
                    {move || if busy_action.get() == Some(DeleteBusyAction::Keep) {
                        "Removing…"
                    } else {
                        "Keep files instead"
                    }}
                </button>
                <button
                    type="button"
                    class=format!("{BTN_DANGER} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    disabled=any_busy
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_force.clone(),
                            branch_label: branch_for_force.clone(),
                            delete_files: true,
                            force: true,
                        });
                    }
                >
                    {move || if busy_action.get() == Some(DeleteBusyAction::ForceDelete) {
                        "Deleting…"
                    } else {
                        "Force delete files"
                    }}
                </button>
            </div>
        </div>
    }
}

fn render_delete_choice_body(
    state: RwSignal<Option<WorktreeDeletePromptState>>,
    target: WorktreeDeleteTarget,
    delete_files: bool,
    busy_action: Memo<Option<DeleteBusyAction>>,
    on_confirm: Callback<WorktreeDeleteConfirmAction>,
) -> impl IntoView {
    let is_dirty = target.is_dirty;
    let id_for_confirm = target.worktree_id;
    let branch_for_confirm = target.branch_label;
    let any_busy = move || busy_action.with(Option::is_some);
    let confirm_btn_cls = if delete_files {
        format!("{BTN_DANGER} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
    } else {
        format!("{BTN} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
    };
    view! {
        <div class="flex flex-col gap-2">
            <div class="flex flex-wrap gap-1.5" role="radiogroup" aria-label="Worktree files on disk">
                <button
                    type="button"
                    role="radio"
                    aria-checked=if delete_files { "false" } else { "true" }
                    disabled=any_busy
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
                    disabled=any_busy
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
                    class=format!("{BTN} !min-h-8 {TOUCH_H} !px-2.5 !text-xs")
                    disabled=any_busy
                    on:click=move |_| state.set(None)
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=confirm_btn_cls
                    disabled=any_busy
                    on:click=move |_| {
                        on_confirm.run(WorktreeDeleteConfirmAction {
                            worktree_id: id_for_confirm.clone(),
                            branch_label: branch_for_confirm.clone(),
                            delete_files,
                            force: false,
                        });
                    }
                >
                    {move || match (busy_action.get(), delete_files) {
                        (Some(DeleteBusyAction::Delete), _) => "Deleting…",
                        (Some(DeleteBusyAction::Keep), _) => "Removing…",
                        (_, true) => "Delete files",
                        (_, false) => "Remove worktree",
                    }}
                </button>
            </div>
        </div>
    }
}

const fn choice_btn_class(selected: bool, destructive: bool) -> &'static str {
    match (selected, destructive) {
        (true, true) => {
            "min-h-8 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[7px] bg-danger text-on-tile text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (true, false) => {
            "min-h-8 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[7px] bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border)] text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (false, _) => {
            "min-h-8 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[7px] bg-surface-hi hover:bg-hover text-text-muted hover:text-text shadow-[inset_0_0_0_1px_var(--border)] text-xs font-medium transition-colors cursor-pointer disabled:opacity-45"
        }
    }
}
