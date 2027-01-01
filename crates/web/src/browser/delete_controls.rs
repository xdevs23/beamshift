// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use super::{BrowserState, DeleteConfirmState};
use crate::access::AccessCtx;
use crate::project_display::is_managed_git;
use crate::styles::{BTN, BTN_DANGER, BTN_DANGER_GHOST};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProjectDeleteAction {
    pub(super) delete_files: bool,
    pub(super) force: bool,
}

#[must_use]
pub(super) const fn project_delete_reassurance(
    has_managed_files: bool,
    is_managed_repo: bool,
    delete_files: bool,
) -> &'static str {
    match (has_managed_files, is_managed_repo, delete_files) {
        (false, _, _) => {
            "Removes this project from Beamshift. Your files on disk remain untouched."
        }
        (true, true, false) => {
            "Removes this project from Beamshift. The managed Git repository and worktrees stay on disk."
        }
        (true, true, true) => {
            "Permanently deletes the Beamshift-managed Git repository and its worktrees on disk."
        }
        (true, false, false) => {
            "Removes this project from Beamshift. Your local folder and managed worktrees stay on disk."
        }
        (true, false, true) => {
            "Deletes Beamshift-managed worktrees on disk. Your local project folder remains untouched."
        }
    }
}

#[component]
pub(super) fn ProjectDeleteBanner(st: BrowserState) -> impl IntoView {
    let project_flags = Memo::new(move |_| {
        st.editing_project.with(|project| {
            project.as_ref().map_or((false, false), |record| {
                (record.has_managed_files, is_managed_git(record))
            })
        })
    });

    move || {
        match st.delete_confirm.get() {
        DeleteConfirmState::Idle => ().into_any(),
        DeleteConfirmState::Confirm { delete_files } => {
            let (has_managed, is_managed_repo) = project_flags.get();
            let note = project_delete_reassurance(has_managed, is_managed_repo, delete_files);
            let card_cls = if delete_files {
                "px-3 py-2.5 rounded-lg bg-danger-bg text-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex flex-col gap-2"
            } else {
                "px-3 py-2.5 rounded-lg bg-well text-text shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-2"
            };
            view! {
                <div class=card_cls role="region" aria-label="Remove project options">
                    <Show when=move || has_managed>
                        <div class="flex flex-wrap gap-1.5" role="radiogroup" aria-label="Files on disk">
                            <button
                                type="button"
                                role="radio"
                                aria-checked=move || if delete_files { "false" } else { "true" }
                                disabled=move || st.submitting.get()
                                class=move || option_btn_class(!delete_files, false)
                                on:click=move |_| {
                                    st.form_error.set(None);
                                    st.delete_confirm.set(DeleteConfirmState::Confirm {
                                        delete_files: false,
                                    });
                                }
                            >
                                "Keep files on disk"
                            </button>
                            <button
                                type="button"
                                role="radio"
                                aria-checked=move || if delete_files { "true" } else { "false" }
                                disabled=move || st.submitting.get()
                                class=move || option_btn_class(delete_files, true)
                                on:click=move |_| {
                                    st.form_error.set(None);
                                    st.delete_confirm.set(DeleteConfirmState::Confirm {
                                        delete_files: true,
                                    });
                                }
                            >
                                "Delete Beamshift-managed files"
                            </button>
                        </div>
                    </Show>
                    <p class=if delete_files {
                        "text-[12.5px] leading-relaxed text-danger-text"
                    } else {
                        "text-[12.5px] leading-relaxed text-text-muted"
                    }>
                        {note}
                    </p>
                </div>
            }
            .into_any()
        }
        DeleteConfirmState::ConfirmForce => view! {
            <p
                class="px-3 py-2.5 rounded-lg bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-relaxed"
                role="alert"
            >
                "One or more managed worktrees have uncommitted changes. Force delete to remove Beamshift-managed files anyway, or keep files on disk."
            </p>
        }
        .into_any(),
    }
    }
}

#[component]
pub(super) fn ProjectDeleteControls(
    st: BrowserState,
    on_delete: Callback<ProjectDeleteAction>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_delete = Memo::new(move |_| {
        st.url_state.with(|state| {
            state
                .edit_project
                .as_deref()
                .is_some_and(|id| access.is_some_and(|a| a.can_project_delete(id)))
        })
    });
    move || {
        if !can_delete.get() {
            return ().into_any();
        }
        match st.delete_confirm.get() {
            DeleteConfirmState::Idle => view! {
                <button
                    type="button"
                    class=format!("{BTN_DANGER_GHOST} max-sm:min-h-11")
                    disabled=move || st.submitting.get()
                    on:click=move |_| {
                        st.form_error.set(None);
                        st.delete_confirm.set(DeleteConfirmState::Confirm {
                            delete_files: false,
                        });
                    }
                >
                    "Remove project"
                </button>
            }
            .into_any(),
            DeleteConfirmState::Confirm { delete_files } => view! {
                <span class="inline-flex flex-wrap items-center gap-1.5">
                    <button
                        type="button"
                        class=format!("{BTN} max-sm:min-h-11")
                        disabled=move || st.submitting.get()
                        on:click=move |_| {
                            st.form_error.set(None);
                            st.delete_confirm.set(DeleteConfirmState::Idle);
                        }
                    >
                        "Cancel"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN_DANGER} max-sm:min-h-11")
                        disabled=move || st.submitting.get()
                        on:click=move |_| {
                            on_delete.run(ProjectDeleteAction {
                                delete_files,
                                force: false,
                            });
                        }
                    >
                        {move || match (st.submitting.get(), delete_files) {
                            (true, true) => "Deleting…",
                            (true, false) => "Removing…",
                            (false, true) => "Delete project and files",
                            (false, false) => "Remove project",
                        }}
                    </button>
                </span>
            }
            .into_any(),
            DeleteConfirmState::ConfirmForce => {
                render_force_delete_controls(st, on_delete).into_any()
            }
        }
    }
}

fn render_force_delete_controls(
    st: BrowserState,
    on_delete: Callback<ProjectDeleteAction>,
) -> impl IntoView {
    view! {
        <span class="inline-flex flex-wrap items-center gap-1.5">
            <button
                type="button"
                class=format!("{BTN} max-sm:min-h-11")
                disabled=move || st.submitting.get()
                on:click=move |_| {
                    st.form_error.set(None);
                    st.delete_confirm.set(DeleteConfirmState::Idle);
                }
            >
                "Cancel"
            </button>
            <button
                type="button"
                class=format!("{BTN} max-sm:min-h-11")
                disabled=move || st.submitting.get()
                on:click=move |_| {
                    on_delete.run(ProjectDeleteAction {
                        delete_files: false,
                        force: false,
                    });
                }
            >
                "Keep files instead"
            </button>
            <button
                type="button"
                class=format!("{BTN_DANGER} max-sm:min-h-11")
                disabled=move || st.submitting.get()
                on:click=move |_| {
                    on_delete.run(ProjectDeleteAction {
                        delete_files: true,
                        force: true,
                    });
                }
            >
                {move || if st.submitting.get() { "Deleting…" } else { "Force delete files" }}
            </button>
        </span>
    }
}

const fn option_btn_class(selected: bool, destructive: bool) -> &'static str {
    match (selected, destructive) {
        (true, true) => {
            "min-h-8 max-sm:min-h-11 px-2.5 rounded-[7px] bg-danger text-on-tile text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (true, false) => {
            "min-h-8 max-sm:min-h-11 px-2.5 rounded-[7px] bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border)] text-xs font-semibold transition-colors cursor-pointer disabled:opacity-45"
        }
        (false, _) => {
            "min-h-8 max-sm:min-h-11 px-2.5 rounded-[7px] bg-surface-hi hover:bg-hover text-text-muted hover:text-text shadow-[inset_0_0_0_1px_var(--border)] text-xs font-medium transition-colors cursor-pointer disabled:opacity-45"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::project_delete_reassurance;

    #[test]
    fn reassurance_copy_keeps_local_files_untouched_and_explains_managed_choices() {
        let local_plain = project_delete_reassurance(false, false, false);
        assert!(local_plain.contains("remain untouched"));
        assert!(!local_plain.contains('—'));
        assert!(!local_plain.contains(';'));

        let managed_keep = project_delete_reassurance(true, true, false);
        assert!(managed_keep.contains("stay on disk"));

        let managed_delete = project_delete_reassurance(true, true, true);
        assert!(managed_delete.contains("Permanently deletes"));

        let local_wt_delete = project_delete_reassurance(true, false, true);
        assert!(local_wt_delete.contains("local project folder remains untouched"));
    }
}
