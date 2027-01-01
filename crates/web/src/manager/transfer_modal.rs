// SPDX-License-Identifier: AGPL-3.0-only

mod a11y;
mod new_project;
mod selectors;
mod submit;

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerAttachmentUploadResponse, ManagerConversationDto, ManagerTransferModeWire, ProjectRecord,
};
use leptos::html::{Button, Div};
use leptos::prelude::*;
use web_sys::HtmlElement;

use self::a11y::{attach_transfer_dialog_keydown, capture_active_html_element, focus_html_element};
use self::new_project::NewProjectSection;
use self::selectors::{DestinationSelector, ExistingProjectList, ModeSelector};
use self::submit::submit_transfer;
use crate::access::AccessCtx;
use crate::icons::IconClose;
use crate::project_create_fields::ProjectCreateDraft;
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_PRIMARY, ICON_BTN};
use crate::url_state::{UrlState, UrlTransferOverlay};

pub(super) use self::a11y::focus_manager_post_transfer;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TransferMode {
    #[default]
    Move,
    Fork,
}

impl From<TransferMode> for ManagerTransferModeWire {
    fn from(mode: TransferMode) -> Self {
        match mode {
            TransferMode::Move => Self::Move,
            TransferMode::Fork => Self::Fork,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct TransferCompleted {
    pub mode: TransferMode,
    pub source_project_id: String,
    pub source_conv_id: i64,
    pub target_project_id: String,
    pub target_project_name: String,
    pub conversation: ManagerConversationDto,
    pub demoted_messages: Vec<String>,
    pub demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
    pub should_navigate: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DestinationKind {
    #[default]
    Existing,
    NewProject,
}

#[derive(Clone, Copy)]
pub(super) struct TransferFormState {
    pub(super) mode: RwSignal<TransferMode>,
    pub(super) destination: RwSignal<DestinationKind>,
    pub(super) selected_project_id: RwSignal<Option<String>>,
    pub(super) new_project: RwSignal<ProjectCreateDraft>,
    pub(super) form_error: RwSignal<Option<String>>,
    pub(super) submitting: RwSignal<bool>,
    pub(super) transfer_attempt_id: RwSignal<u64>,
}

impl TransferFormState {
    fn from_url(initial: Option<&UrlTransferOverlay>) -> Self {
        Self {
            mode: RwSignal::new(initial.map_or(TransferMode::Move, |item| item.mode)),
            destination: RwSignal::new(
                initial.map_or(DestinationKind::Existing, |item| item.destination),
            ),
            selected_project_id: RwSignal::new(
                initial.and_then(|item| item.target_project_id.clone()),
            ),
            new_project: RwSignal::new(ProjectCreateDraft::default()),
            form_error: RwSignal::new(None),
            submitting: RwSignal::new(false),
            transfer_attempt_id: RwSignal::new(0),
        }
    }

    fn reset_for_open(
        self,
        projects: &[ProjectRecord],
        source_project_id: &str,
        can_create_project: bool,
    ) {
        self.mode.set(TransferMode::Move);
        let first_other = filter_target_projects(projects, source_project_id)
            .into_iter()
            .next()
            .map(|project| project.id);
        if let Some(id) = first_other {
            self.destination.set(DestinationKind::Existing);
            self.selected_project_id.set(Some(id));
        } else if can_create_project {
            self.destination.set(DestinationKind::NewProject);
            self.selected_project_id.set(None);
        } else {
            self.destination.set(DestinationKind::Existing);
            self.selected_project_id.set(None);
        }
        self.new_project.set(ProjectCreateDraft::default());
        self.form_error.set(None);
        self.submitting.set(false);
        self.transfer_attempt_id
            .update(|seq| *seq = seq.wrapping_add(1));
    }

    fn can_submit(self, selectable_projects: &[ProjectRecord], can_create_project: bool) -> bool {
        if self.submitting.get() {
            return false;
        }
        match self.destination.get() {
            DestinationKind::Existing => self.selected_project_id.with(|selected| {
                selected
                    .as_deref()
                    .is_some_and(|id| selectable_projects.iter().any(|project| project.id == id))
            }),
            DestinationKind::NewProject => {
                can_create_project && self.new_project.with(ProjectCreateDraft::is_valid)
            }
        }
    }
}

pub(super) fn filter_target_projects(
    projects: &[ProjectRecord],
    source_project_id: &str,
) -> Vec<ProjectRecord> {
    projects
        .iter()
        .filter(|project| project.id != source_project_id)
        .cloned()
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct TransferModalCtx {
    pub modal_conv_id: RwSignal<Option<i64>>,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub source_project_id: Memo<String>,
    pub projects: Memo<Vec<ProjectRecord>>,
    pub transferring_targets: RwSignal<HashSet<(String, i64)>>,
    pub on_register_project: Callback<ProjectRecord>,
    pub on_transferred: Callback<TransferCompleted>,
}

#[derive(Clone, Copy)]
struct TransferEffectsDeps {
    ctx: TransferModalCtx,
    st: TransferFormState,
    selectable_projects: Memo<Vec<ProjectRecord>>,
    can_create_project: Memo<bool>,
    dialog_ref: NodeRef<Div>,
    move_btn_ref: NodeRef<Button>,
    return_focus: StoredValue<Option<HtmlElement>, LocalStorage>,
    close_dialog: Callback<()>,
}

fn wire_transfer_modal_effects(deps: TransferEffectsDeps) {
    let TransferEffectsDeps {
        ctx,
        st,
        selectable_projects,
        can_create_project,
        dialog_ref,
        move_btn_ref,
        return_focus,
        close_dialog,
    } = deps;
    let keydown_holder = StoredValue::new_local(attach_transfer_dialog_keydown(
        ctx.modal_conv_id,
        dialog_ref,
        close_dialog,
    ));

    let on_open_effect = Effect::new(move |prev: Option<Option<i64>>| {
        let current = ctx.modal_conv_id.get();
        if current.is_some() && prev.flatten() != current {
            return_focus.set_value(capture_active_html_element());
            if prev.is_some() {
                let pid = ctx.source_project_id.get_untracked();
                let allow_create = can_create_project.get_untracked();
                ctx.projects
                    .with_untracked(|list| st.reset_for_open(list, &pid, allow_create));
            }
            request_animation_frame(move || {
                if let Some(button) = move_btn_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = button.as_ref();
                    focus_html_element(html_el);
                }
            });
        } else if current.is_none() && prev.flatten().is_some() {
            st.submitting.set(false);
            st.transfer_attempt_id
                .update(|seq| *seq = seq.wrapping_add(1));
        }
        current
    });

    let reconcile_selection = Effect::new(move |_| {
        if ctx.modal_conv_id.get().is_none() {
            return;
        }
        if ctx.projects.with(Vec::is_empty) {
            return;
        }
        let allow_create = can_create_project.get();
        let available = selectable_projects.get();
        if !allow_create && st.destination.get_untracked() == DestinationKind::NewProject {
            st.destination.set(DestinationKind::Existing);
        }
        if available.is_empty() {
            st.selected_project_id.set(None);
            if allow_create && st.destination.get_untracked() == DestinationKind::Existing {
                st.destination.set(DestinationKind::NewProject);
            }
            return;
        }
        let still_valid = st.selected_project_id.with_untracked(|selected| {
            selected
                .as_deref()
                .is_some_and(|id| available.iter().any(|project| project.id == id))
        });
        if !still_valid {
            st.selected_project_id
                .set(available.first().map(|project| project.id.clone()));
        }
    });

    wire_transfer_url_sync(ctx, st);

    on_cleanup(move || {
        on_open_effect.stop();
        reconcile_selection.stop();
        keydown_holder.update_value(|slot| *slot = None);
    });
}

fn wire_transfer_url_sync(ctx: TransferModalCtx, st: TransferFormState) {
    let inbound_url_sync = Effect::new(move |prev: Option<Option<UrlTransferOverlay>>| {
        let current = ctx.url_state.with(|state| state.overlays.transfer.clone());
        if prev.as_ref().is_some_and(|previous| previous != &current) {
            if let Some(overlay) = &current {
                if ctx.modal_conv_id.get_untracked() != Some(overlay.conversation_id) {
                    ctx.modal_conv_id.set(Some(overlay.conversation_id));
                }
                if st.mode.get_untracked() != overlay.mode {
                    st.mode.set(overlay.mode);
                }
                if st.destination.get_untracked() != overlay.destination {
                    st.destination.set(overlay.destination);
                }
                if st.selected_project_id.get_untracked() != overlay.target_project_id {
                    st.selected_project_id
                        .set(overlay.target_project_id.clone());
                }
            } else if ctx.modal_conv_id.get_untracked().is_some() {
                ctx.modal_conv_id.set(None);
            }
        }
        current
    });

    let outbound_url_sync = Effect::new(move |prev: Option<Option<UrlTransferOverlay>>| {
        let current = ctx.modal_conv_id.get().map(|conversation_id| {
            let destination = st.destination.get();
            let target_project_id = if destination == DestinationKind::Existing {
                st.selected_project_id.get()
            } else {
                None
            };
            UrlTransferOverlay {
                conversation_id,
                mode: st.mode.get(),
                destination,
                target_project_id,
            }
        });
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && ctx
                .url_state
                .with_untracked(|state| state.overlays.transfer != current)
        {
            ctx.set_url_state
                .update(|state| state.overlays.transfer.clone_from(&current));
        }
        current
    });

    on_cleanup(move || {
        inbound_url_sync.stop();
        outbound_url_sync.stop();
    });
}

#[component]
pub(super) fn ConversationTransferModal(ctx: TransferModalCtx) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let can_create_project = Memo::new(move |_| access.can_projects_create());
    let st = ctx
        .url_state
        .with_untracked(|state| TransferFormState::from_url(state.overlays.transfer.as_ref()));
    let dialog_ref = NodeRef::<Div>::new();
    let move_btn_ref = NodeRef::<Button>::new();
    let return_focus = StoredValue::new_local(Option::<HtmlElement>::None);

    let selectable_projects = Memo::new(move |_| {
        let current_pid = ctx.source_project_id.get();
        ctx.projects
            .with(|list| filter_target_projects(list, &current_pid))
    });

    let close_dialog = Callback::new(move |()| {
        if st.submitting.get_untracked() {
            return;
        }
        ctx.modal_conv_id.set(None);
        if let Some(previous) = return_focus.try_update_value(Option::take).flatten()
            && previous.is_connected()
        {
            focus_html_element(&previous);
        } else {
            focus_manager_post_transfer();
        }
    });

    wire_transfer_modal_effects(TransferEffectsDeps {
        ctx,
        st,
        selectable_projects,
        can_create_project,
        dialog_ref,
        move_btn_ref,
        return_focus,
        close_dialog,
    });

    view! {
        <Show when=move || ctx.modal_conv_id.with(Option::is_some)>
            {move || {
                let conv_id = ctx.modal_conv_id.get()?;
                Some(view! {
                    <TransferModalDialog
                        ctx=ctx
                        st=st
                        conv_id=conv_id
                        selectable_projects=selectable_projects
                        can_create_project=can_create_project
                        dialog_ref=dialog_ref
                        move_btn_ref=move_btn_ref
                        return_focus=return_focus
                        close_dialog=close_dialog
                    />
                })
            }}
        </Show>
    }
}

#[component]
fn TransferModalDialog(
    ctx: TransferModalCtx,
    st: TransferFormState,
    conv_id: i64,
    selectable_projects: Memo<Vec<ProjectRecord>>,
    can_create_project: Memo<bool>,
    dialog_ref: NodeRef<Div>,
    move_btn_ref: NodeRef<Button>,
    return_focus: StoredValue<Option<HtmlElement>, LocalStorage>,
    close_dialog: Callback<()>,
) -> impl IntoView {
    view! {
        <div
            class="fixed inset-0 z-[110] bg-[color-mix(in_oklch,var(--canvas)_64%,transparent)] backdrop-blur-sm flex items-center justify-center p-5 max-sm:p-3"
            role="dialog"
            aria-modal="true"
            aria-labelledby="transfer-chat-title"
            on:click=move |_| close_dialog.run(())
        >
            <div
                node_ref=dialog_ref
                class="w-[min(500px,100%)] max-h-[min(680px,calc(100vh-40px))] rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_68px_-18px_var(--shade)] overflow-hidden flex flex-col motion-safe:animate-rise"
                on:click=move |event| event.stop_propagation()
            >
                <form
                    class="flex-1 min-h-0 flex flex-col"
                    on:submit=move |event| {
                        event.prevent_default();
                        submit_transfer(ctx, st, conv_id, return_focus);
                    }
                >
                    <header class="flex-none px-5 pt-4 pb-3 flex items-center justify-between gap-2 shadow-[inset_0_-1px_0_0_var(--divider)]">
                        <h2
                            id="transfer-chat-title"
                            class="font-display text-[17px] font-bold text-text-strong truncate"
                        >
                            {format!("Move or fork Chat #{conv_id}")}
                        </h2>
                        <button
                            type="button"
                            class=ICON_BTN
                            aria-label="Close dialog"
                            disabled=move || st.submitting.get()
                            on:click=move |_| close_dialog.run(())
                        >
                            <IconClose class="!w-4 !h-4" />
                        </button>
                    </header>

                    <div class="flex-1 min-h-0 overflow-y-auto px-5 py-4 flex flex-col gap-4">
                        <ModeSelector st=st move_btn_ref=move_btn_ref />
                        <DestinationSelector
                            st=st
                            selectable_projects=selectable_projects
                        />
                        <Show
                            when=move || st.destination.get() == DestinationKind::Existing
                            fallback=move || view! {
                                <NewProjectSection
                                    draft=st.new_project
                                    submitting=st.submitting
                                    form_error=st.form_error
                                />
                            }
                        >
                            <ExistingProjectList
                                st=st
                                selectable_projects=selectable_projects
                            />
                        </Show>
                        <Show when=move || st.form_error.get().is_some()>
                            <p
                                class="px-3 py-2 rounded-lg bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-relaxed"
                                role="alert"
                            >
                                {move || st.form_error.get().unwrap_or_default()}
                            </p>
                        </Show>
                    </div>

                    <TransferModalFooter
                        st=st
                        selectable_projects=selectable_projects
                        can_create_project=can_create_project
                        on_close=close_dialog
                    />
                </form>
            </div>
        </div>
    }
}

#[component]
fn TransferModalFooter(
    st: TransferFormState,
    selectable_projects: Memo<Vec<ProjectRecord>>,
    can_create_project: Memo<bool>,
    on_close: Callback<()>,
) -> impl IntoView {
    let submit_label = move || match (st.submitting.get(), st.destination.get(), st.mode.get()) {
        (true, DestinationKind::NewProject, TransferMode::Move) => "Creating & moving…",
        (true, DestinationKind::NewProject, TransferMode::Fork) => "Creating & forking…",
        (true, DestinationKind::Existing, TransferMode::Move) => "Moving…",
        (true, DestinationKind::Existing, TransferMode::Fork) => "Forking…",
        (false, DestinationKind::NewProject, TransferMode::Move) => "Create project & move",
        (false, DestinationKind::NewProject, TransferMode::Fork) => "Create project & fork",
        (false, DestinationKind::Existing, TransferMode::Move) => "Move chat",
        (false, DestinationKind::Existing, TransferMode::Fork) => "Fork chat",
    };

    view! {
        <footer class="flex-none px-5 pt-3.5 pb-4 bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 max-sm:flex-col-reverse max-sm:items-stretch">
            <button
                type="button"
                class=format!("{BTN} max-sm:min-h-11 max-sm:w-full")
                disabled=move || st.submitting.get()
                on:click=move |_| on_close.run(())
            >
                "Cancel"
            </button>
            <button
                type="submit"
                class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:w-full font-semibold")
                disabled=move || {
                    let allow_create = can_create_project.get();
                    selectable_projects.with(|available| !st.can_submit(available, allow_create))
                }
            >
                <Show when=move || st.submitting.get()>
                    <Spinner class="!w-3.5 !h-3.5" />
                </Show>
                <span>{submit_label}</span>
            </button>
        </footer>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{ProjectRecord, ProjectSourceKindWire};

    use super::a11y::step_radio_index;
    use super::filter_target_projects;

    fn sample_project(id: &str, name: &str) -> ProjectRecord {
        ProjectRecord {
            id: id.to_owned(),
            name: name.to_owned(),
            root_path: format!("/srv/{id}"),
            source_kind: ProjectSourceKindWire::Local,
            remote_url: None,
            git_backed: false,
            has_managed_files: false,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn filter_target_projects_always_excludes_source_project() {
        let projects = vec![
            sample_project("proj-a", "Alpha"),
            sample_project("proj-b", "Beta"),
            sample_project("proj-c", "Gamma"),
        ];
        let filtered: Vec<_> = filter_target_projects(&projects, "proj-b")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(
            filtered,
            vec![String::from("proj-a"), String::from("proj-c")]
        );
        assert!(filter_target_projects(&projects[..1], "proj-a").is_empty());
    }

    #[test]
    fn step_radio_index_wraps_and_skips_disabled_options() {
        assert_eq!(step_radio_index(3, 0, "ArrowRight", |_| true), Some(1));
        assert_eq!(step_radio_index(3, 2, "ArrowDown", |_| true), Some(0));
        assert_eq!(step_radio_index(3, 0, "ArrowLeft", |_| true), Some(2));
        assert_eq!(step_radio_index(3, 1, "ArrowUp", |_| true), Some(0));
        assert_eq!(step_radio_index(2, 1, "ArrowLeft", |idx| idx != 0), Some(1));
        assert_eq!(step_radio_index(3, 0, "End", |idx| idx != 2), Some(1));
        assert_eq!(step_radio_index(3, 2, "Home", |idx| idx != 0), Some(1));
        assert_eq!(step_radio_index(3, 0, "Enter", |_| true), None);
    }
}
