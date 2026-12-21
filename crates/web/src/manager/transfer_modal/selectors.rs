// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ProjectRecord;
use leptos::html::Button;
use leptos::prelude::*;

use super::a11y::{
    focus_radio_in_group, handle_radiogroup_keydown, radio_tabindex, step_radio_index,
};
use super::{DestinationKind, TransferFormState, TransferMode};
use crate::access::AccessCtx;
use crate::icons::{IconArrowRight, IconCheck, IconFolder, IconFolderPlus, IconGitFork};
use crate::project_display::{ProjectSubtitleRow, project_hover_title, project_subtitle};
use crate::styles::{ROW_BTN, SEGMENT_GROUP, SEGMENT_OPTION};
use crate::tiles::{TileSize, project_tile};

const MODES: [TransferMode; 2] = [TransferMode::Move, TransferMode::Fork];
const DESTINATIONS: [DestinationKind; 2] = [DestinationKind::Existing, DestinationKind::NewProject];

#[component]
pub(super) fn ModeSelector(st: TransferFormState, move_btn_ref: NodeRef<Button>) -> impl IntoView {
    let mode_summary = move || match st.mode.get() {
        TransferMode::Move => "Moves this chat to the target project and stops its current VM.",
        TransferMode::Fork => {
            "Copies chat history into the target project and keeps the original here."
        }
    };

    view! {
        <div class="flex flex-col gap-2">
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Transfer mode">
                <button
                    node_ref=move_btn_ref
                    type="button"
                    role="radio"
                    tabindex=move || radio_tabindex(st.mode.get() == TransferMode::Move)
                    aria-checked=move || {
                        if st.mode.get() == TransferMode::Move { "true" } else { "false" }
                    }
                    disabled=move || st.submitting.get()
                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2")
                    on:click=move |_| {
                        st.form_error.set(None);
                        st.mode.set(TransferMode::Move);
                    }
                    on:keydown=move |event| {
                        handle_radiogroup_keydown(
                            &event,
                            &MODES,
                            0,
                            |_| !st.submitting.get_untracked(),
                            |next| {
                                st.form_error.set(None);
                                st.mode.set(next);
                            },
                        );
                    }
                >
                    <IconArrowRight class="!w-3.5 !h-3.5" />
                    <span>"Move"</span>
                </button>
                <button
                    type="button"
                    role="radio"
                    tabindex=move || radio_tabindex(st.mode.get() == TransferMode::Fork)
                    aria-checked=move || {
                        if st.mode.get() == TransferMode::Fork { "true" } else { "false" }
                    }
                    disabled=move || st.submitting.get()
                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2")
                    on:click=move |_| {
                        st.form_error.set(None);
                        st.mode.set(TransferMode::Fork);
                    }
                    on:keydown=move |event| {
                        handle_radiogroup_keydown(
                            &event,
                            &MODES,
                            1,
                            |_| !st.submitting.get_untracked(),
                            |next| {
                                st.form_error.set(None);
                                st.mode.set(next);
                            },
                        );
                    }
                >
                    <IconGitFork class="!w-3.5 !h-3.5" />
                    <span>"Fork"</span>
                </button>
            </div>
            <p class="text-[12.5px] text-text-muted leading-snug">{mode_summary}</p>
        </div>
    }
}

#[component]
pub(super) fn DestinationSelector(
    st: TransferFormState,
    selectable_projects: Memo<Vec<ProjectRecord>>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_create_project = Memo::new(move |_| access.is_some_and(AccessCtx::can_projects_create));
    let has_existing = Memo::new(move |_| !selectable_projects.with(Vec::is_empty));

    view! {
        <div class="flex flex-col gap-1.5">
            <span class="text-[12px] font-medium text-text-muted">"Destination project"</span>
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Destination">
                <button
                    type="button"
                    role="radio"
                    tabindex=move || radio_tabindex(st.destination.get() == DestinationKind::Existing)
                    aria-checked=move || {
                        if st.destination.get() == DestinationKind::Existing {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    disabled=move || st.submitting.get() || !has_existing.get()
                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2 disabled:opacity-45 disabled:cursor-default")
                    on:click=move |_| {
                        st.form_error.set(None);
                        st.destination.set(DestinationKind::Existing);
                    }
                    on:keydown=move |event| {
                        let submitting = st.submitting.get_untracked();
                        let existing_ok = has_existing.get_untracked();
                        let create_ok = can_create_project.get_untracked();
                        handle_radiogroup_keydown(
                            &event,
                            &DESTINATIONS,
                            0,
                            |idx| !submitting && (idx != 0 || existing_ok) && (idx != 1 || create_ok),
                            |next| {
                                st.form_error.set(None);
                                st.destination.set(next);
                            },
                        );
                    }
                >
                    <IconFolder class="!w-3.5 !h-3.5" />
                    <span>"Existing project"</span>
                </button>
                <Show when=move || can_create_project.get()>
                    <button
                        type="button"
                        role="radio"
                        tabindex=move || {
                            radio_tabindex(st.destination.get() == DestinationKind::NewProject)
                        }
                        aria-checked=move || {
                            if st.destination.get() == DestinationKind::NewProject {
                                "true"
                            } else {
                                "false"
                            }
                        }
                        disabled=move || st.submitting.get()
                        class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2")
                        on:click=move |_| {
                            st.form_error.set(None);
                            st.destination.set(DestinationKind::NewProject);
                        }
                        on:keydown=move |event| {
                            let submitting = st.submitting.get_untracked();
                            let existing_ok = has_existing.get_untracked();
                            handle_radiogroup_keydown(
                                &event,
                                &DESTINATIONS,
                                1,
                                |idx| !submitting && (idx != 0 || existing_ok),
                                |next| {
                                    st.form_error.set(None);
                                    st.destination.set(next);
                                },
                            );
                        }
                    >
                        <IconFolderPlus class="!w-3.5 !h-3.5" />
                        <span>"New project"</span>
                    </button>
                </Show>
            </div>
        </div>
    }
}

#[component]
pub(super) fn ExistingProjectList(
    st: TransferFormState,
    selectable_projects: Memo<Vec<ProjectRecord>>,
) -> impl IntoView {
    view! {
        <div
            class="max-h-[220px] overflow-y-auto rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] p-1.5 flex flex-col gap-0.5"
            role="radiogroup"
            aria-label="Target project"
        >
            <Show when=move || selectable_projects.with(Vec::is_empty)>
                <p class="px-2.5 py-3 text-[12.5px] text-text-muted text-center">
                    "No other projects available."
                </p>
            </Show>
            <For each=move || selectable_projects.get() key=|project| project.id.clone() let:project>
                {
                    let pid = project.id.clone();
                    let pid_click = pid.clone();
                    let pid_keydown = pid.clone();
                    let pid_tab = pid.clone();
                    let hover = project_hover_title(&project);
                    let subtitle = project_subtitle(&project);
                    let is_selected = Memo::new(move |_| {
                        st.selected_project_id
                            .with(|selected| selected.as_deref() == Some(pid.as_str()))
                    });
                    let is_tab_stop = Memo::new(move |_| {
                        if is_selected.get() {
                            return true;
                        }
                        let none_selected = st.selected_project_id.with(Option::is_none);
                        none_selected
                            && selectable_projects
                                .with(|list| list.first().is_some_and(|first| first.id == pid_tab))
                    });
                    view! {
                        <button
                            type="button"
                            role="radio"
                            tabindex=move || radio_tabindex(is_tab_stop.get())
                            aria-checked=move || if is_selected.get() { "true" } else { "false" }
                            class=ROW_BTN
                            title=hover
                            disabled=move || st.submitting.get()
                            on:click=move |_| {
                                st.form_error.set(None);
                                st.selected_project_id.set(Some(pid_click.clone()));
                            }
                            on:keydown=move |event| {
                                if st.submitting.get_untracked() {
                                    return;
                                }
                                let key = event.key();
                                let next = selectable_projects.with_untracked(|list| {
                                    let current_idx = list
                                        .iter()
                                        .position(|item| item.id == pid_keydown)?;
                                    let next_idx = step_radio_index(
                                        list.len(),
                                        current_idx,
                                        &key,
                                        |_| true,
                                    )?;
                                    list.get(next_idx)
                                        .map(|item| (next_idx, item.id.clone()))
                                });
                                if let Some((next_idx, next_pid)) = next {
                                    event.prevent_default();
                                    st.form_error.set(None);
                                    st.selected_project_id.set(Some(next_pid));
                                    focus_radio_in_group(&event, next_idx);
                                }
                            }
                        >
                            {project_tile(&project.id, &project.name, TileSize::Regular)}
                            <span class="flex-1 min-w-0 flex flex-col">
                                <span class="text-[13px] leading-[18px] font-medium text-text-strong truncate">
                                    {project.name}
                                </span>
                                <ProjectSubtitleRow subtitle=subtitle />
                            </span>
                            <Show when=move || is_selected.get()>
                                <span class="w-4 h-4 grid place-items-center text-brand-text flex-none">
                                    <IconCheck class="!w-3.5 !h-3.5" />
                                </span>
                            </Show>
                        </button>
                    }
                }
            </For>
        </div>
    }
}
