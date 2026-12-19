// SPDX-License-Identifier: AGPL-3.0-only

mod attachments;
mod boot_status;
mod chain_summary;
mod composer;
mod dictate;
mod exploration;
mod model_selection;
mod new_chat;
mod owning_vm;
mod pickers;
mod railbar;
mod rich_copy;
mod schedules;
mod spine;
mod spine_chains;
mod subagents;
mod time_format;
mod tool_view;
mod transfer_modal;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    CreateManagerConversationRequest, ForkManagerContinuationKind, ForkManagerContinuationRequest,
    HarnessId, ManagerBlockDto, ManagerCatalogResponse, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerModelDto,
    ManagerOwningVmDto, ManagerQueuedMessageDto, ManagerRunStatusDto, ManagerStreamingTailDto,
    ManagerSubagentDetailResponse, ManagerSubagentDto, ManagerTurnRecoveryDto, ProjectRecord,
    ReasoningEffortLevel, RecoverManagerTurnMode, RecoverManagerTurnRequest,
    SendManagerMessageRequest, UpdateManagerSettingsRequest,
};
use leptos::html::Div;
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, Event, EventTarget, Node, ResizeObserver};

use crate::api::{self, ClientApiError};
use crate::attachment_blocks::QueuedAttachmentBadges;
use crate::client_state::{
    ManagerModelPrefs, PersistedManagerTarget, ProjectUiState, load_manager_draft,
    save_manager_draft,
};
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{IconChevronsDown, IconClose, IconMessageSquare, IconPencil, IconQuote};
use crate::manager::attachments::new_manager_attachments;
use crate::manager::composer::{
    ComposerActions, ComposerActivity, ComposerPopover, ComposerSignals, ManagerComposer,
};
use crate::manager::dictate::ManagerDictation;
use crate::manager::model_selection::{
    pick_allowed_catalog_fallback, plan_snapshot_selection, reconcile_catalog_selection,
    resolve_candidate_selection, resolve_new_chat_selection, snapshot_fallback_for_project,
};
pub use crate::manager::new_chat::ManagerMaterializerCtx;
use crate::manager::new_chat::{
    ComposerDraftContent, ComposerFocusTransition, MaterializationCompletion,
    MaterializationOutcome, MaterializationOwner, NewChatActivityBlock,
    append_conversation_to_snapshot, apply_materialized_conversation_to_snapshot,
    merge_failed_send_draft, migrate_new_chat_draft_storage, plan_materialization_completion,
    plan_unmounted_send_persistence, should_materialize_on_blur,
};
use crate::manager::owning_vm::OwningVmControlCtx;
use crate::manager::railbar::{
    RailbarActions, RailbarCtx, RailbarDockAndDrawer, RailbarState, RailbarTitleCtx,
    StageUtilityBar,
};
use crate::manager::schedules::SchedulesControlCtx;
use crate::manager::spine::{
    BranchIntoDraftRequest, ManagerThreadView, SpineCallbacks, SpineUiState,
    build_branch_into_draft_kind, build_rerun_fork_kind,
};
use crate::manager::subagents::{
    SubagentDrawerCtx, SubagentInspectDrawer, SubagentSpineContext, format_background_work_label,
};
use crate::manager::transfer_modal::{
    ConversationTransferModal, TransferCompleted, TransferModalCtx, TransferMode,
    focus_manager_post_transfer,
};
use crate::staged_attachments::{
    StagedAttachmentController, StagedSendAttachments, send_block_reason,
};
use crate::styles::{BTN, POP_SHEET};
use crate::url_state::{BoardItem, Stage, UrlState};
use crate::voice_model_status::VoiceModelStatus;

const SCROLL_PIN_THRESHOLD_PX: i32 = 48;
const QUOTE_FLIP_TOP_THRESHOLD_PX: f64 = 110.0;
pub(crate) const COPY_FEEDBACK_MS: i32 = 1_600;

#[derive(Debug, Clone, PartialEq)]
struct QuoteSelection {
    text: String,
    left_px: f64,
    top_px: f64,
    place_below: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ThreadTarget {
    Latest,
    Selected(i64),
    NewChat,
}

impl ThreadTarget {
    const fn from_persisted(target: PersistedManagerTarget) -> Self {
        match target {
            PersistedManagerTarget::Latest => Self::Latest,
            PersistedManagerTarget::Selected(id) => Self::Selected(id),
            PersistedManagerTarget::NewChat => Self::NewChat,
        }
    }

    const fn to_persisted(self) -> PersistedManagerTarget {
        match self {
            Self::Latest => PersistedManagerTarget::Latest,
            Self::Selected(id) => PersistedManagerTarget::Selected(id),
            Self::NewChat => PersistedManagerTarget::NewChat,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DraftKey {
    project_id: String,
    conversation_id: Option<i64>,
}

struct SelectionListenerGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for SelectionListenerGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback(
            "selectionchange",
            self.callback.as_ref().unchecked_ref(),
        ) {
            web_sys::console::warn_2(&"selectionchange removal failed".into(), &err);
        }
    }
}

#[derive(Clone, Copy)]
struct ManagerModelState {
    harness: ReadSignal<Option<HarnessId>>,
    set_harness: WriteSignal<Option<HarnessId>>,
    model_id: ReadSignal<String>,
    set_model_id: WriteSignal<String>,
    effort: ReadSignal<ReasoningEffortLevel>,
    set_effort: WriteSignal<ReasoningEffortLevel>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    prefs: RwSignal<ManagerModelPrefs>,
}

#[derive(Clone, Copy)]
struct ThreadSignals {
    project_id: Memo<String>,
    active_conversation: Memo<Option<ManagerConversationDto>>,
    conversations: Memo<Vec<ManagerConversationDto>>,
    blocks: Memo<Vec<ManagerBlockDto>>,
    streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    queued_messages: Memo<Vec<ManagerQueuedMessageDto>>,
    queued_parked_by_stop: Memo<bool>,
    activity: Memo<ComposerActivity>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    subagents: Memo<Vec<ManagerSubagentDto>>,
    recovery: Memo<Option<ManagerTurnRecoveryDto>>,
    owning_vm: Memo<Option<ManagerOwningVmDto>>,
    background_work_label: Memo<Option<String>>,
    active_working: Memo<bool>,
    has_messages: Memo<bool>,
}

#[derive(Clone, Copy)]
struct ResetTargets {
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    set_stopping: WriteSignal<bool>,
    awaiting_run_snapshot: RwSignal<HashSet<(String, i64)>>,
    quotes: RwSignal<Vec<String>>,
    attachments: StagedAttachmentController,
    open_popover: RwSignal<ComposerPopover>,
    schedules_menu_open: RwSignal<bool>,
    stop_vm_confirm_open: RwSignal<bool>,
    transfer_modal_conv_id: RwSignal<Option<i64>>,
    inspected_subagent_id: RwSignal<Option<i64>>,
    inspected_subagent_detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    stopping_subagent_ids: RwSignal<HashSet<i64>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    pinned_to_bottom: RwSignal<bool>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    spine_ui: SpineUiState,
}

#[derive(Clone, Copy)]
struct ActionCtx {
    project_root: Memo<String>,
    thread: ThreadSignals,
    model: ManagerModelState,
    composer: ComposerSignals,
    draft_key: Memo<Option<DraftKey>>,
    spine_ui: SpineUiState,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    schedules_menu_open: RwSignal<bool>,
    stop_vm_confirm_open: RwSignal<bool>,
    transfer_modal_conv_id: RwSignal<Option<i64>>,
    inspected_subagent_id: RwSignal<Option<i64>>,
    inspected_subagent_detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    stopping_subagent_ids: RwSignal<HashSet<i64>>,
    stopping_vm_ids: RwSignal<HashSet<String>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    pinned_to_bottom: RwSignal<bool>,
    sending_targets: RwSignal<HashSet<(String, ThreadTarget)>>,
    recovering_targets: RwSignal<HashMap<(String, i64), RecoverManagerTurnMode>>,
    awaiting_run_snapshot: RwSignal<HashSet<(String, i64)>>,
    deleting_targets: RwSignal<HashSet<(String, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
    toggling_board_notifications: RwSignal<HashSet<i64>>,
    renaming_targets: RwSignal<HashSet<(String, i64)>>,
    regenerating_title_targets: RwSignal<HashSet<(String, i64)>>,
    deleted_conversations: RwSignal<HashSet<(String, i64)>>,
    loader_state: StoredValue<LoaderState>,
    materializer: ManagerMaterializerCtx,
    set_stopping: WriteSignal<bool>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    catalog_load_seq: ReadSignal<u64>,
    set_catalog_load_seq: WriteSignal<u64>,
    set_catalog_refreshing: WriteSignal<bool>,
    local_refresh: ReadSignal<u64>,
    set_local_refresh: WriteSignal<u64>,
    consent: Option<HarnessConsentCtx>,
    show_toast: Callback<(String, bool)>,
}

fn derive_project_memos(
    active_project: Memo<Option<ProjectRecord>>,
) -> (Memo<String>, Memo<String>) {
    let project_id = Memo::new(move |_| {
        active_project.with(|item| item.as_ref().map_or_else(String::new, |p| p.id.clone()))
    });
    let project_root = Memo::new(move |_| {
        active_project.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |p| p.root_path.clone())
        })
    });
    (project_id, project_root)
}

#[derive(Clone, Copy)]
struct ComposerSignalsInit {
    project_id: Memo<String>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    catalog_refreshing: ReadSignal<bool>,
    model: ManagerModelState,
    draft_text: RwSignal<String>,
    activity: Memo<ComposerActivity>,
    sending: Memo<bool>,
    stopping: ReadSignal<bool>,
    deleting_active: Memo<bool>,
    show_toast: Callback<(String, bool)>,
}

fn build_composer_signals(init: ComposerSignalsInit) -> ComposerSignals {
    let attachments = new_manager_attachments(init.project_id, init.show_toast);
    ComposerSignals {
        catalog: init.catalog,
        catalog_refreshing: init.catalog_refreshing,
        selected_harness: init.model.harness,
        selected_model_id: init.model.model_id,
        selected_effort: init.model.effort,
        pending_select_harness: init.model.pending_select_harness,
        model_prefs: init.model.prefs,
        draft_text: init.draft_text,
        quotes: RwSignal::new(Vec::new()),
        attachments,
        open_popover: RwSignal::new(ComposerPopover::None),
        activity: init.activity,
        sending: init.sending,
        stopping: init.stopping,
        deleting_active: init.deleting_active,
    }
}

impl ActionCtx {
    fn init(
        active_project: Memo<Option<ProjectRecord>>,
        ledger_rev: ReadSignal<u64>,
        catalog_rev: ReadSignal<u64>,
        voice_model: VoiceModelStatus,
        show_toast: Callback<(String, bool)>,
    ) -> (Self, ManagerDictation) {
        let (project_id, project_root) = derive_project_memos(active_project);

        let (catalog, set_catalog) = signal(Option::<ManagerCatalogResponse>::None);
        let (catalog_load_seq, set_catalog_load_seq) = signal(0_u64);
        let (catalog_refreshing, set_catalog_refreshing) = signal(false);
        let (snapshot, set_snapshot) = signal(Option::<ManagerConversationResponse>::None);
        let (local_refresh, set_local_refresh) = signal(0_u64);
        let sending_targets = RwSignal::new(HashSet::<(String, ThreadTarget)>::new());
        let awaiting_run_snapshot = RwSignal::new(HashSet::<(String, i64)>::new());
        let deleting_targets = RwSignal::new(HashSet::<(String, i64)>::new());
        let transferring_targets = RwSignal::new(HashSet::<(String, i64)>::new());
        let loader_state = StoredValue::new(LoaderState::new());
        let materializer =
            use_context::<ManagerMaterializerCtx>().unwrap_or_else(ManagerMaterializerCtx::new);
        let (stopping, set_stopping) = signal(false);

        let consent = use_context::<HarnessConsentCtx>();
        let initial_ui = load_project_ui_state(&project_id.get_untracked());
        let thread_target =
            RwSignal::new(ThreadTarget::from_persisted(initial_ui.manager_target()));
        let thread_epoch = RwSignal::new(0_u64);
        let sending = derive_sending_memo(project_id, thread_target, sending_targets);
        let conversation_busy = derive_conversation_busy(
            project_id,
            thread_target,
            snapshot,
            deleting_targets,
            transferring_targets,
        );
        let model = ManagerModelState::new(initial_ui.manager_selection(), consent);
        let draft_text = RwSignal::new(String::new());
        let dictation = ManagerDictation::new(voice_model, draft_text, show_toast);
        let draft_key = derive_draft_key(project_id, thread_target, snapshot);
        let thread = derive_thread_signals(
            project_id,
            thread_target,
            snapshot,
            sending,
            awaiting_run_snapshot,
        );
        let composer = build_composer_signals(ComposerSignalsInit {
            project_id,
            catalog,
            catalog_refreshing,
            model,
            draft_text,
            activity: thread.activity,
            sending,
            stopping,
            deleting_active: conversation_busy,
            show_toast,
        });
        let ctx = Self {
            project_root,
            thread,
            model,
            composer,
            draft_key,
            spine_ui: SpineUiState::new(),
            snapshot,
            set_snapshot,
            thread_target,
            thread_epoch,
            schedules_menu_open: RwSignal::new(false),
            stop_vm_confirm_open: RwSignal::new(false),
            transfer_modal_conv_id: RwSignal::new(None),
            inspected_subagent_id: RwSignal::new(None),
            inspected_subagent_detail: RwSignal::new(None),
            stopping_subagent_ids: RwSignal::new(HashSet::new()),
            stopping_vm_ids: RwSignal::new(HashSet::new()),
            quote_popover: RwSignal::new(None),
            pinned_to_bottom: RwSignal::new(true),
            sending_targets,
            recovering_targets: RwSignal::new(HashMap::new()),
            awaiting_run_snapshot,
            deleting_targets,
            transferring_targets,
            toggling_board_notifications: RwSignal::new(HashSet::new()),
            renaming_targets: RwSignal::new(HashSet::new()),
            regenerating_title_targets: RwSignal::new(HashSet::new()),
            deleted_conversations: RwSignal::new(HashSet::new()),
            loader_state,
            materializer,
            set_stopping,
            set_catalog,
            catalog_load_seq,
            set_catalog_load_seq,
            set_catalog_refreshing,
            local_refresh,
            set_local_refresh,
            consent,
            show_toast,
        };
        ctx.wire_effects(
            dictation,
            set_snapshot,
            ledger_rev,
            catalog_rev,
            local_refresh,
        );
        (ctx, dictation)
    }

    fn wire_effects(
        &self,
        dictation: ManagerDictation,
        set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
        ledger_rev: ReadSignal<u64>,
        catalog_rev: ReadSignal<u64>,
        local_refresh: ReadSignal<u64>,
    ) {
        let reset_targets = ResetTargets {
            set_snapshot,
            set_stopping: self.set_stopping,
            awaiting_run_snapshot: self.awaiting_run_snapshot,
            quotes: self.composer.quotes,
            attachments: self.composer.attachments,
            open_popover: self.composer.open_popover,
            schedules_menu_open: self.schedules_menu_open,
            stop_vm_confirm_open: self.stop_vm_confirm_open,
            transfer_modal_conv_id: self.transfer_modal_conv_id,
            inspected_subagent_id: self.inspected_subagent_id,
            inspected_subagent_detail: self.inspected_subagent_detail,
            stopping_subagent_ids: self.stopping_subagent_ids,
            quote_popover: self.quote_popover,
            pinned_to_bottom: self.pinned_to_bottom,
            thread_target: self.thread_target,
            thread_epoch: self.thread_epoch,
            spine_ui: self.spine_ui,
        };
        let loader = ConversationLoaderCtx {
            project_id: self.thread.project_id,
            thread_target: self.thread_target,
            thread_epoch: self.thread_epoch,
            set_snapshot,
            awaiting_run_snapshot: self.awaiting_run_snapshot,
            deleted_conversations: self.deleted_conversations,
            catalog: self.composer.catalog,
            consent: self.consent,
            model_state: self.model,
            show_toast: self.show_toast,
            state: self.loader_state,
        };
        setup_catalog_loader(
            self.thread.project_id,
            self.set_catalog,
            self.set_catalog_load_seq,
            catalog_rev,
            self.model,
            self.consent,
            self.show_toast,
        );
        setup_pending_harness_selection(
            self.composer.catalog,
            self.catalog_load_seq,
            self.model,
            self.thread,
            self.consent,
            self.set_local_refresh,
            self.show_toast,
        );
        setup_consent_model_fallback(self.composer.catalog, self.model, self.consent);
        setup_project_reset(self, dictation, &reset_targets);
        setup_thread_dictation_cancel(self.thread_target, self.materializer, dictation);
        setup_conversation_busy_composer_reset(
            self.composer.deleting_active,
            self.composer.open_popover,
            dictation,
        );
        setup_conversation_loader(loader, ledger_rev, local_refresh);
        setup_draft_sync(
            self.draft_key,
            self.composer.draft_text,
            self.deleting_targets,
            self.deleted_conversations,
        );
        let initial_pid = self.thread.project_id.get_untracked();
        if !initial_pid.is_empty() {
            join_in_flight_materialization(self, &initial_pid);
        }
    }

    fn build_schedules_ctx(&self, schedules_rev: ReadSignal<u64>) -> SchedulesControlCtx {
        let schedules_menu_open = self.schedules_menu_open;
        let stop_vm_confirm_open = self.stop_vm_confirm_open;
        let open_popover = self.composer.open_popover;
        SchedulesControlCtx {
            project_id: self.thread.project_id,
            active_conversation: self.thread.active_conversation,
            catalog: self.composer.catalog,
            schedules_rev,
            open: schedules_menu_open,
            on_open_toggle: Callback::new(move |()| {
                stop_vm_confirm_open.set(false);
                open_popover.set(ComposerPopover::None);
                schedules_menu_open.update(|open| *open = !*open);
            }),
        }
    }

    fn build_owning_vm_ctx(&self) -> OwningVmControlCtx {
        OwningVmControlCtx {
            owning_vm: self.thread.owning_vm,
            activity: self.thread.activity,
            conversation_busy: self.composer.deleting_active,
            stopping_vm_ids: self.stopping_vm_ids,
            confirm_open: self.stop_vm_confirm_open,
            on_stop_vm: self.build_stop_owning_vm_callback(),
        }
    }

    fn build_stop_owning_vm_callback(&self) -> Callback<String> {
        let stopping_vm_ids = self.stopping_vm_ids;
        let stop_vm_confirm_open = self.stop_vm_confirm_open;
        let set_snapshot = self.set_snapshot;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;
        Callback::new(move |vm_id: String| {
            let inserted = stopping_vm_ids.try_update(|pending| pending.insert(vm_id.clone()));
            if inserted != Some(true) {
                return;
            }
            if !stop_vm_confirm_open.is_disposed() {
                stop_vm_confirm_open.set(false);
            }
            spawn_local(async move {
                let result = api::stop_vm(&vm_id).await;
                if !stopping_vm_ids.is_disposed() {
                    stopping_vm_ids.update(|pending| {
                        let removed = pending.remove(&vm_id);
                        if !removed {
                            web_sys::console::debug_1(&JsValue::from_str(
                                "stopping vm id already cleared",
                            ));
                        }
                    });
                }
                if !set_snapshot.is_disposed() {
                    let succeeded = result.is_ok();
                    set_snapshot.maybe_update(|maybe_snap| {
                        apply_stop_vm_snapshot_outcome(maybe_snap, &vm_id, succeeded)
                    });
                }
                if !set_local_refresh.is_disposed() {
                    set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                }
                match result {
                    Ok(_) => show_toast.run((format!("Stopped VM {vm_id}"), false)),
                    Err(err) => show_toast.run((err.to_string(), true)),
                }
            });
        })
    }

    fn build_railbar_ctx(
        &self,
        dictation: ManagerDictation,
        schedules_rev: ReadSignal<u64>,
    ) -> RailbarCtx {
        let ctx = *self;
        let toggling_board_notifications_id = Memo::new(move |_| {
            let active_id = ctx
                .thread
                .active_conversation
                .with(|conv| conv.as_ref().map(|c| c.id))?;
            ctx.toggling_board_notifications
                .with(|pending| pending.contains(&active_id))
                .then_some(active_id)
        });
        let deleting_conversation_ids = Memo::new(move |_| {
            let current_project = ctx.thread.project_id.get();
            ctx.deleting_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(pid, _)| pid == &current_project)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        let transferring_conversation_id = Memo::new(move |_| {
            let current_project = ctx.thread.project_id.get();
            ctx.transferring_targets.with(|pending| {
                pending
                    .iter()
                    .find(|(pid, _)| pid == &current_project)
                    .map(|(_, cid)| *cid)
            })
        });
        let renaming_conversation_ids = Memo::new(move |_| {
            let current_project = ctx.thread.project_id.get();
            ctx.renaming_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(pid, _)| pid == &current_project)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        let regenerating_title_ids = Memo::new(move |_| {
            let current_project = ctx.thread.project_id.get();
            ctx.regenerating_title_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(pid, _)| pid == &current_project)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        let title = StoredValue::new(RailbarTitleCtx {
            has_active_messages: self.thread.has_messages,
            renaming_conversation_ids,
            regenerating_title_ids,
            on_rename: self.build_rename_conversation_callback(),
            on_regenerate_title: self.build_regenerate_title_callback(),
        });
        let actions = StoredValue::new(RailbarActions {
            on_select: self.build_select_conversation_callback(),
            on_new_chat: self.build_new_chat_callback(),
            on_toggle_board_notifications: self.build_toggle_board_notifications_callback(),
            on_transfer: Callback::new(move |cid: i64| {
                ctx.transfer_modal_conv_id.set(Some(cid));
            }),
            on_commit_delete: self.build_commit_delete_callback(dictation),
            on_keepalive_delete: self.build_keepalive_delete_callback(dictation),
            on_dismiss_stage_popovers: Callback::new(move |()| {
                dismiss_all_stage_popovers(
                    ctx.schedules_menu_open,
                    ctx.stop_vm_confirm_open,
                    ctx.composer.open_popover,
                );
            }),
            show_toast: self.show_toast,
        });
        RailbarCtx {
            project_id: self.thread.project_id,
            conversations: self.thread.conversations,
            active_conversation: self.thread.active_conversation,
            schedules: self.build_schedules_ctx(schedules_rev),
            composer_popover: self.composer.open_popover,
            toggling_board_notifications_id,
            deleting_conversation_ids,
            transferring_conversation_id,
            title,
            actions,
        }
    }

    fn build_transfer_modal_ctx(
        &self,
        projects: Memo<Vec<ProjectRecord>>,
        dictation: ManagerDictation,
        on_register_project: Callback<ProjectRecord>,
        on_select_project: Callback<String>,
    ) -> TransferModalCtx {
        TransferModalCtx {
            modal_conv_id: self.transfer_modal_conv_id,
            source_project_id: self.thread.project_id,
            projects,
            transferring_targets: self.transferring_targets,
            on_register_project,
            on_transferred: self.build_transferred_callback(dictation, on_select_project),
        }
    }
}

const MANAGER_STAGE_BASE_CLASS: &str = "flex-1 min-h-0 flex flex-col pt-[72px] @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+7px)] max-md:pt-[var(--mobile-top-bar-h)] min-w-0 transition-[padding-left] duration-[210ms] ease-[cubic-bezier(0.2,0.8,0.2,1)]";

fn manager_stage_class(collapsed: bool) -> String {
    let rail_pad = if collapsed {
        "md:pl-[88px]"
    } else {
        "md:pl-[310px]"
    };
    format!("{MANAGER_STAGE_BASE_CLASS} {rail_pad}")
}

#[component]
pub fn ManagerChatView(
    projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    schedules_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
    on_select_project: Callback<String>,
    on_register_project: Callback<ProjectRecord>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    let (ctx, dictation) = ActionCtx::init(
        active_project,
        ledger_rev,
        catalog_rev,
        voice_model,
        show_toast,
    );
    let composer_actions = ctx.build_composer_actions(dictation);
    let spine_callbacks = ctx.build_spine_callbacks(set_url_state);
    let on_stop_subagent = ctx.build_stop_subagent_callback();
    let on_inspect_subagent = Callback::new(move |subagent_id: i64| {
        ctx.inspected_subagent_id.set(Some(subagent_id));
    });
    let subagent_spine_ctx = SubagentSpineContext {
        subagents: ctx.thread.subagents,
        stopping_ids: ctx.stopping_subagent_ids,
        on_inspect: on_inspect_subagent,
        on_stop: on_stop_subagent,
    };
    let active_conv_id = Memo::new(move |_| {
        ctx.thread
            .active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id))
    });
    let recovering_mode = Memo::new(move |_| {
        let pid = ctx.thread.project_id.get();
        let cid = active_conv_id.get()?;
        ctx.recovering_targets
            .with(|pending| pending.get(&(pid, cid)).copied())
    });
    let subagent_drawer_ctx = SubagentDrawerCtx {
        inspected_id: ctx.inspected_subagent_id,
        detail: ctx.inspected_subagent_detail,
        project_id: ctx.thread.project_id,
        project_root: ctx.project_root,
        conversation_id: active_conv_id,
        subagents: ctx.thread.subagents,
        ledger_rev,
        local_refresh: ctx.local_refresh,
        stopping_ids: ctx.stopping_subagent_ids,
        on_stop: on_stop_subagent,
        on_open_task: spine_callbacks.open_task,
        show_toast: ctx.show_toast,
    };
    let on_withdraw_queued =
        build_withdraw_callback(ctx.thread, ctx.set_local_refresh, ctx.show_toast);
    let railbar_ctx = ctx.build_railbar_ctx(dictation, schedules_rev);
    let owning_vm_ctx = ctx.build_owning_vm_ctx();
    let railbar_state = RailbarState::new(railbar_ctx);
    let transfer_modal_ctx =
        ctx.build_transfer_modal_ctx(projects, dictation, on_register_project, on_select_project);

    let stage_cls = move || manager_stage_class(railbar_state.collapsed.get());

    view! {
        <div
            class=stage_cls
            on:click=move |_| {
                dismiss_all_stage_popovers(
                    ctx.schedules_menu_open,
                    ctx.stop_vm_confirm_open,
                    ctx.composer.open_popover,
                );
                ctx.spine_ui.fork_menu_block.set(None);
                if !has_active_prose_selection() {
                    ctx.quote_popover.set(None);
                }
            }
        >
            <RailbarDockAndDrawer ctx=railbar_ctx state=railbar_state />
            <StageUtilityBar ctx=railbar_ctx state=railbar_state owning_vm=owning_vm_ctx />
            <ScrollableThreadPane
                active_project=active_project
                thread=ctx.thread
                project_root=ctx.project_root
                pinned_to_bottom=ctx.pinned_to_bottom
                quotes=ctx.composer.quotes
                quote_popover=ctx.quote_popover
                spine_ui=ctx.spine_ui
                spine_callbacks=spine_callbacks
                recovering_mode=recovering_mode
                subagent_spine_ctx=subagent_spine_ctx
                on_edit_project=on_edit_project
            />
            <div class="flex-none px-6 max-md:px-3 pt-2 pb-[72px] max-md:pb-3 relative z-[30]">
                <div class="w-[min(780px,100%)] mx-auto flex flex-col gap-2">
                    <Show when=move || !ctx.thread.queued_messages.with(Vec::is_empty)>
                        <WaitingQueueStrip
                            messages=ctx.thread.queued_messages
                            parked_by_stop=ctx.thread.queued_parked_by_stop
                            on_withdraw=on_withdraw_queued
                        />
                    </Show>
                    <ManagerComposer signals=ctx.composer actions=composer_actions />
                </div>
            </div>
            <ConversationTransferModal ctx=transfer_modal_ctx />
            <SubagentInspectDrawer ctx=subagent_drawer_ctx />
        </div>
    }
}

fn derive_sending_memo(
    project_id: Memo<String>,
    thread_target: RwSignal<ThreadTarget>,
    sending_targets: RwSignal<HashSet<(String, ThreadTarget)>>,
) -> Memo<bool> {
    Memo::new(move |_| {
        let current_project = project_id.get();
        let current_target = thread_target.get();
        sending_targets.with(|pending| pending.contains(&(current_project, current_target)))
    })
}

fn apply_conversation_title_locally(
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    conv_id: i64,
    next_title: &str,
) {
    if set_snapshot.is_disposed() {
        return;
    }
    set_snapshot.update(|maybe_snap| {
        if let Some(snap) = maybe_snap.as_mut() {
            for conv in &mut snap.conversations {
                if conv.id == conv_id {
                    conv.title = Some(next_title.to_owned());
                }
            }
            if let Some(active) = snap.active_conversation.as_mut()
                && active.id == conv_id
            {
                active.title = Some(next_title.to_owned());
            }
        }
    });
}

fn apply_stopped_subagent_locally(
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    inspected_detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    conv_id: i64,
    stopped: &ManagerSubagentDto,
) {
    if !set_snapshot.is_disposed() {
        set_snapshot.update(|maybe_snap| {
            if let Some(snap) = maybe_snap.as_mut()
                && snap
                    .active_conversation
                    .as_ref()
                    .is_some_and(|active| active.id == conv_id)
                && let Some(existing) = snap.subagents.iter_mut().find(|item| item.id == stopped.id)
            {
                *existing = stopped.clone();
            }
        });
    }
    if !inspected_detail.is_disposed() {
        inspected_detail.update(|maybe_detail| {
            if let Some(detail) = maybe_detail.as_mut()
                && detail.subagent.id == stopped.id
            {
                detail.subagent = stopped.clone();
                detail.streaming_tails.clear();
            }
        });
    }
}

fn consent_allows_untracked(
    consent: Option<HarnessConsentCtx>,
) -> impl Fn(&HarnessId) -> Option<bool> {
    move |harness| {
        consent.and_then(|ctx| {
            ctx.is_loaded_untracked()
                .then(|| ctx.is_allowed_untracked(harness))
        })
    }
}

fn load_project_ui_state(pid: &str) -> ProjectUiState {
    if pid.is_empty() {
        ProjectUiState::default()
    } else {
        ProjectUiState::load(pid)
    }
}

fn load_project_selection(pid: &str) -> Option<ManagerConversationSettingsDto> {
    load_project_ui_state(pid).manager_selection().cloned()
}

fn remember_project_selection(
    pid: &str,
    harness: &HarnessId,
    model: &str,
    reasoning_effort: ReasoningEffortLevel,
) {
    if pid.is_empty() {
        return;
    }
    ProjectUiState::update(pid, |state| {
        state.set_manager_selection(ManagerConversationSettingsDto {
            harness: harness.clone(),
            model: model.to_owned(),
            reasoning_effort,
        });
    });
}

fn apply_model_selection(
    model_state: ManagerModelState,
    next: Option<ManagerConversationSettingsDto>,
) -> bool {
    let (Some(current_harness), Some(current_model), Some(current_effort)) = (
        model_state.harness.try_get_untracked(),
        model_state.model_id.try_get_untracked(),
        model_state.effort.try_get_untracked(),
    ) else {
        return false;
    };
    let (next_harness, next_model, next_effort) = match next {
        Some(selected) => (
            Some(selected.harness),
            selected.model,
            selected.reasoning_effort,
        ),
        None => (None, String::new(), current_effort),
    };
    if (current_harness != next_harness && model_state.set_harness.try_set(next_harness).is_some())
        || (current_model != next_model && model_state.set_model_id.try_set(next_model).is_some())
        || (current_effort != next_effort && model_state.set_effort.try_set(next_effort).is_some())
    {
        return false;
    }
    true
}

fn apply_model_selection_if_alive(
    model_state: ManagerModelState,
    next: Option<ManagerConversationSettingsDto>,
) {
    if !apply_model_selection(model_state, next) {
        web_sys::console::debug_1(&JsValue::from_str("manager model state disposed"));
    }
}

impl ManagerModelState {
    fn new(
        initial_selection: Option<&ManagerConversationSettingsDto>,
        consent: Option<HarnessConsentCtx>,
    ) -> Self {
        let initial = initial_selection.and_then(|candidate| {
            resolve_candidate_selection(candidate, None, consent_allows_untracked(consent))
        });
        let (initial_harness, initial_model, initial_effort) = match initial {
            Some(selected) => (
                Some(selected.harness),
                selected.model,
                selected.reasoning_effort,
            ),
            None => (None, String::new(), ReasoningEffortLevel::High),
        };
        let (harness, set_harness) = signal(initial_harness);
        let (model_id, set_model_id) = signal(initial_model);
        let (effort, set_effort) = signal(initial_effort);
        Self {
            harness,
            set_harness,
            model_id,
            set_model_id,
            effort,
            set_effort,
            pending_select_harness: RwSignal::new(None),
            prefs: RwSignal::new(ManagerModelPrefs::load()),
        }
    }
}

fn schedule_animation_frame(
    slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>,
    label: &'static str,
    run: impl FnOnce() + 'static,
) {
    cancel_animation_frame(slot);
    match request_animation_frame_with_handle(move || {
        if slot.try_update_value(|pending| *pending = None).is_none() {
            return;
        }
        run();
    }) {
        Ok(handle) => slot.set_value(Some(handle)),
        Err(err) => {
            web_sys::console::warn_1(&JsValue::from_str(&format!(
                "{label} animation frame request failed: {err:?}"
            )));
        }
    }
}

fn cancel_animation_frame(slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>) {
    if let Some(handle) = slot.try_update_value(Option::take).flatten() {
        handle.cancel();
    }
}

fn apply_loaded_catalog(
    loaded: ManagerCatalogResponse,
    project_id: Memo<String>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    set_catalog_load_seq: WriteSignal<u64>,
    model_state: ManagerModelState,
    consent: Option<HarnessConsentCtx>,
) {
    let (Some(current_harness), Some(current_model), Some(current_effort)) = (
        model_state.harness.try_get_untracked(),
        model_state.model_id.try_get_untracked(),
        model_state.effort.try_get_untracked(),
    ) else {
        return;
    };
    let pid = project_id.try_get_untracked().unwrap_or_default();
    let stored = load_project_selection(&pid);
    let next = reconcile_catalog_selection(
        current_harness.as_ref(),
        &current_model,
        current_effort,
        stored.as_ref(),
        &loaded,
        consent_allows_untracked(consent),
    );
    if !apply_model_selection(model_state, next) {
        return;
    }
    if set_catalog.is_disposed() {
        return;
    }
    set_catalog.set(Some(loaded));
    if !set_catalog_load_seq.is_disposed() {
        set_catalog_load_seq.update(|seq| *seq = seq.wrapping_add(1));
    }
}

fn setup_catalog_loader(
    project_id: Memo<String>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    set_catalog_load_seq: WriteSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    model_state: ManagerModelState,
    consent: Option<HarnessConsentCtx>,
    show_toast: Callback<(String, bool)>,
) {
    let req_seq = RwSignal::new(0_u64);
    let load_catalog = Effect::new(move |_| {
        catalog_rev.track();
        let request = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(request);
        spawn_local(async move {
            let outcome = api::fetch_manager_catalog().await;
            if req_seq.try_get_untracked() != Some(request) {
                return;
            }
            match outcome {
                Ok(loaded) => {
                    apply_loaded_catalog(
                        loaded,
                        project_id,
                        set_catalog,
                        set_catalog_load_seq,
                        model_state,
                        consent,
                    );
                }
                Err(err) => {
                    if model_state.model_id.try_get_untracked().is_some() {
                        show_toast.run((err.to_string(), true));
                    }
                }
            }
        });
    });
    on_cleanup(move || load_catalog.stop());
}

fn setup_pending_harness_selection(
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    catalog_load_seq: ReadSignal<u64>,
    model: ManagerModelState,
    thread: ThreadSignals,
    consent: Option<HarnessConsentCtx>,
    set_local_refresh: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
) {
    let select_unlocked = Effect::new(move |prev: Option<Option<(HarnessId, u64)>>| {
        let target = model.pending_select_harness.get()?;
        let seq = catalog_load_seq.get();
        let baseline_seq = match prev.flatten() {
            Some((prev_target, baseline)) if prev_target == target => baseline,
            _ => seq,
        };
        if consent.is_some_and(|ctx| ctx.is_loaded() && !ctx.is_allowed(&target)) {
            model.pending_select_harness.set(None);
            return None;
        }
        let outcome = catalog.with(|cat| {
            let cat = cat.as_ref()?;
            let first = cat
                .models
                .iter()
                .find(|item| item.harness == target)
                .cloned();
            let discovering = cat.discovering_harnesses.contains(&target);
            Some((first, discovering))
        });
        let Some((first_model, discovering)) = outcome else {
            return Some((target, baseline_seq));
        };
        if let Some(picked) = first_model {
            let current_effort = model.effort.get_untracked();
            let next_effort = if picked.supported_efforts.contains(&current_effort) {
                current_effort
            } else {
                picked.default_effort
            };
            model.pending_select_harness.set(None);
            model.set_harness.set(Some(picked.harness.clone()));
            model.set_model_id.set(picked.id.clone());
            model.set_effort.set(next_effort);
            model
                .prefs
                .update(|prefs| prefs.record_recent(picked.harness.clone(), &picked.id));
            let pid = thread.project_id.get_untracked();
            remember_project_selection(&pid, &picked.harness, &picked.id, next_effort);
            persist_conversation_settings(
                thread,
                picked.harness,
                picked.id,
                next_effort,
                consent,
                set_local_refresh,
                show_toast,
            );
            return None;
        }
        if seq > baseline_seq && !discovering {
            model.pending_select_harness.set(None);
            return None;
        }
        Some((target, baseline_seq))
    });
    on_cleanup(move || select_unlocked.stop());
}

fn bump_thread_epoch(thread_epoch: RwSignal<u64>) {
    if !thread_epoch.is_disposed() {
        thread_epoch.update(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

fn switch_thread_target(
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    next: ThreadTarget,
) {
    if !thread_target.is_disposed() {
        bump_thread_epoch(thread_epoch);
        thread_target.set(next);
    }
}

fn try_switch_thread_target(
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    next: ThreadTarget,
) -> bool {
    if thread_target.is_disposed() {
        return false;
    }
    bump_thread_epoch(thread_epoch);
    thread_target.set(next);
    true
}

fn setup_project_reset(ctx: &ActionCtx, dictation: ManagerDictation, targets: &ResetTargets) {
    let ctx = *ctx;
    let targets = *targets;
    let project_id = ctx.thread.project_id;
    let reset_effect = Effect::new(move |previous: Option<String>| {
        let pid = project_id.get();
        if let Some(prev) = previous
            && prev != pid
        {
            dictation.cancel();
            targets.set_snapshot.set(None);
            targets.set_stopping.set(false);
            targets.awaiting_run_snapshot.maybe_update(|pending| {
                let had_entries = !pending.is_empty();
                pending.clear();
                had_entries
            });
            targets.quotes.set(Vec::new());
            targets.attachments.reset_for_project_switch(&pid);
            targets.open_popover.set(ComposerPopover::None);
            targets.schedules_menu_open.set(false);
            targets.stop_vm_confirm_open.set(false);
            targets.transfer_modal_conv_id.set(None);
            targets.inspected_subagent_id.set(None);
            targets.inspected_subagent_detail.set(None);
            targets.stopping_subagent_ids.maybe_update(|pending| {
                let had = !pending.is_empty();
                pending.clear();
                had
            });
            targets.quote_popover.set(None);
            targets.pinned_to_bottom.set(true);
            targets.spine_ui.reset();
            ctx.model.pending_select_harness.set(None);
            let next_ui = load_project_ui_state(&pid);
            let next_model = if pid.is_empty() {
                None
            } else {
                ctx.composer.catalog.with_untracked(|cat| {
                    resolve_new_chat_selection(
                        next_ui.manager_selection(),
                        None,
                        cat.as_ref(),
                        consent_allows_untracked(ctx.consent),
                    )
                })
            };
            if !apply_model_selection(ctx.model, next_model) {
                return pid;
            }
            let saved = next_ui.manager_target();
            switch_thread_target(
                targets.thread_target,
                targets.thread_epoch,
                ThreadTarget::from_persisted(saved),
            );
            if !pid.is_empty() {
                join_in_flight_materialization(&ctx, &pid);
            }
        }
        pid
    });
    on_cleanup(move || reset_effect.stop());
}

fn setup_thread_dictation_cancel(
    thread_target: RwSignal<ThreadTarget>,
    materializer: ManagerMaterializerCtx,
    dictation: ManagerDictation,
) {
    let cancel_on_switch = Effect::new(move |previous: Option<ThreadTarget>| {
        let current = thread_target.get();
        if previous.is_some_and(|prev| prev != current) {
            let skip_cancel = matches!(
                current,
                ThreadTarget::Selected(id) if materializer.take_skip_dictation_cancel(id)
            );
            if !skip_cancel {
                dictation.cancel();
            }
        }
        current
    });
    on_cleanup(move || cancel_on_switch.stop());
}

fn setup_conversation_busy_composer_reset(
    conversation_busy: Memo<bool>,
    open_popover: RwSignal<ComposerPopover>,
    dictation: ManagerDictation,
) {
    let reset_on_busy = Effect::new(move |_| {
        if conversation_busy.get() {
            dictation.cancel();
            if open_popover.get_untracked() != ComposerPopover::None {
                open_popover.set(ComposerPopover::None);
            }
        }
    });
    on_cleanup(move || reset_on_busy.stop());
}

fn derive_conversation_busy(
    project_id: Memo<String>,
    thread_target: RwSignal<ThreadTarget>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    deleting_targets: RwSignal<HashSet<(String, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
) -> Memo<bool> {
    Memo::new(move |_| {
        let current_project = project_id.get();
        let active_cid = match thread_target.get() {
            ThreadTarget::Selected(id) => Some(id),
            ThreadTarget::Latest => snapshot.with(|snap| {
                snap.as_ref()
                    .and_then(|resp| resp.active_conversation.as_ref().map(|c| c.id))
            }),
            ThreadTarget::NewChat => None,
        };
        active_cid.is_some_and(|cid| {
            let key = (current_project, cid);
            deleting_targets.with(|pending| pending.contains(&key))
                || transferring_targets.with(|pending| pending.contains(&key))
        })
    })
}

fn is_conversation_deleting_or_deleted(
    deleting_targets: RwSignal<HashSet<(String, i64)>>,
    deleted_conversations: RwSignal<HashSet<(String, i64)>>,
    pid: &str,
    cid: i64,
) -> bool {
    let is_deleting = deleting_targets
        .try_with_untracked(|pending| pending.iter().any(|(p, c)| p == pid && *c == cid))
        .unwrap_or(false);
    let is_deleted = deleted_conversations
        .try_with_untracked(|deleted| deleted.iter().any(|(p, c)| p == pid && *c == cid))
        .unwrap_or(false);
    is_deleting || is_deleted
}

fn clear_awaiting_snapshot(
    awaiting_run_snapshot: RwSignal<HashSet<(String, i64)>>,
    pid: &str,
    target: ThreadTarget,
    active_id: Option<i64>,
) {
    if awaiting_run_snapshot.is_disposed() {
        return;
    }
    if target == ThreadTarget::NewChat {
        awaiting_run_snapshot.maybe_update(|pending| {
            let before = pending.len();
            pending.retain(|(pending_pid, _)| pending_pid != pid);
            pending.len() != before
        });
        return;
    }
    let conv_id = active_id.or(match target {
        ThreadTarget::Selected(id) => Some(id),
        ThreadTarget::Latest | ThreadTarget::NewChat => None,
    });
    if let Some(conv_id) = conv_id {
        awaiting_run_snapshot.maybe_update(|pending| pending.remove(&(pid.to_owned(), conv_id)));
    }
}

fn setup_consent_model_fallback(
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    model: ManagerModelState,
    consent: Option<HarnessConsentCtx>,
) {
    let Some(consent_ctx) = consent else {
        return;
    };
    let guard = Effect::new(move |_| {
        if !consent_ctx.is_loaded() {
            return;
        }
        let Some(current_harness) = model.harness.get() else {
            return;
        };
        if consent_ctx.is_allowed(&current_harness) {
            return;
        }
        let current_effort = model.effort.get_untracked();
        let fallback = catalog.with(|cat| {
            cat.as_ref().and_then(|loaded| {
                pick_allowed_catalog_fallback(
                    loaded,
                    consent_allows_untracked(consent),
                    Some(current_effort),
                )
            })
        });
        let Some(next) = fallback else {
            return;
        };
        apply_model_selection_if_alive(model, Some(next));
    });
    on_cleanup(move || guard.stop());
}

fn apply_conversation_snapshot(
    pid: &str,
    target: ThreadTarget,
    mut resp: ManagerConversationResponse,
    ctx: ConversationLoaderCtx,
) -> bool {
    let deleted_ids: Vec<i64> = ctx
        .deleted_conversations
        .try_with_untracked(|deleted| {
            deleted
                .iter()
                .filter_map(|(deleted_pid, cid)| (deleted_pid == pid).then_some(*cid))
                .collect()
        })
        .unwrap_or_default();
    for deleted_id in deleted_ids {
        prune_conversation_from_list(&mut resp.conversations, deleted_id);
        if resp
            .active_conversation
            .as_ref()
            .is_some_and(|conv| conv.id == deleted_id)
        {
            clear_snapshot_active_fields(&mut resp);
        }
    }
    let active_id = resp.active_conversation.as_ref().map(|conv| conv.id);
    if target != ThreadTarget::NewChat {
        ProjectUiState::update(pid, |state| {
            state.set_manager_conversation_id(active_id);
        });
    }
    let Some(current_effort) = ctx.model_state.effort.try_get_untracked() else {
        return false;
    };
    let stored = load_project_selection(pid);
    let Some(plan) = ctx.catalog.try_with_untracked(|cat| {
        plan_snapshot_selection(
            target,
            &resp,
            stored.as_ref(),
            current_effort,
            cat.as_ref(),
            consent_allows_untracked(ctx.consent),
        )
    }) else {
        return false;
    };
    if let Some(next) = plan.selection {
        if plan.persist_to_project {
            remember_project_selection(pid, &next.harness, &next.model, next.reasoning_effort);
        }
        if !apply_model_selection(ctx.model_state, Some(next)) {
            return false;
        }
    }
    if ctx.set_snapshot.is_disposed() {
        return false;
    }
    ctx.set_snapshot.set(Some(resp));
    clear_awaiting_snapshot(ctx.awaiting_run_snapshot, pid, target, active_id);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoaderStatus {
    Idle,
    InFlight { dirty: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LoaderState {
    generation: u64,
    status: LoaderStatus,
}

impl LoaderState {
    const fn new() -> Self {
        Self {
            generation: 0,
            status: LoaderStatus::Idle,
        }
    }

    fn reset_context(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.status = LoaderStatus::Idle;
    }

    fn begin_or_mark_dirty(&mut self, context_changed: bool) -> Option<u64> {
        if !context_changed && matches!(self.status, LoaderStatus::InFlight { .. }) {
            self.status = LoaderStatus::InFlight { dirty: true };
            return None;
        }
        if context_changed {
            self.generation = self.generation.wrapping_add(1);
        }
        self.status = LoaderStatus::InFlight { dirty: false };
        Some(self.generation)
    }

    fn take_dirty_or_idle(&mut self, generation: u64) -> bool {
        if self.generation != generation {
            return false;
        }
        match self.status {
            LoaderStatus::InFlight { dirty: true } => {
                self.status = LoaderStatus::InFlight { dirty: false };
                true
            }
            LoaderStatus::InFlight { dirty: false } | LoaderStatus::Idle => {
                self.status = LoaderStatus::Idle;
                false
            }
        }
    }

    fn mark_idle_if_generation(&mut self, generation: u64) {
        if self.generation == generation {
            self.status = LoaderStatus::Idle;
        }
    }
}

fn update_loader_state(state: StoredValue<LoaderState>, update: impl FnOnce(&mut LoaderState)) {
    if state.try_update_value(update).is_none() {
        web_sys::console::debug_1(&JsValue::from_str("manager loader state disposed"));
    }
}

struct FetchInFlightGuard {
    state: StoredValue<LoaderState>,
    generation: u64,
}

impl Drop for FetchInFlightGuard {
    fn drop(&mut self) {
        update_loader_state(self.state, |slot| {
            slot.mark_idle_if_generation(self.generation);
        });
    }
}

#[derive(Clone, Copy)]
struct ConversationLoaderCtx {
    project_id: Memo<String>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    awaiting_run_snapshot: RwSignal<HashSet<(String, i64)>>,
    deleted_conversations: RwSignal<HashSet<(String, i64)>>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    consent: Option<HarnessConsentCtx>,
    model_state: ManagerModelState,
    show_toast: Callback<(String, bool)>,
    state: StoredValue<LoaderState>,
}

fn spawn_conversation_fetch_loop(
    ctx: ConversationLoaderCtx,
    pid: String,
    target: ThreadTarget,
    generation: u64,
) {
    let requested_id = match target {
        ThreadTarget::Selected(id) => Some(id),
        ThreadTarget::Latest | ThreadTarget::NewChat => None,
    };
    spawn_local(async move {
        let in_flight_guard = FetchInFlightGuard {
            state: ctx.state,
            generation,
        };
        loop {
            let outcome = api::fetch_manager_conversation(&pid, requested_id).await;
            let same_generation = ctx
                .state
                .try_get_value()
                .is_some_and(|slot| slot.generation == generation);
            if !same_generation
                || ctx.project_id.try_get_untracked().as_deref() != Some(pid.as_str())
            {
                break;
            }
            match outcome {
                Ok(resp) => {
                    if !apply_conversation_snapshot(&pid, target, resp, ctx) {
                        break;
                    }
                }
                Err(ClientApiError::Server { status: 404, .. }) if requested_id.is_some() => {
                    clear_awaiting_snapshot(ctx.awaiting_run_snapshot, &pid, target, requested_id);
                    ProjectUiState::update(&pid, |state| {
                        state.set_manager_conversation_id(None);
                    });
                    update_loader_state(ctx.state, |slot| slot.mark_idle_if_generation(generation));
                    switch_thread_target(ctx.thread_target, ctx.thread_epoch, ThreadTarget::Latest);
                    break;
                }
                Err(err) => {
                    clear_awaiting_snapshot(ctx.awaiting_run_snapshot, &pid, target, requested_id);
                    if !ctx.set_snapshot.is_disposed() {
                        ctx.show_toast.run((err.to_string(), true));
                    }
                }
            }
            let should_continue = ctx
                .state
                .try_update_value(|slot| slot.take_dirty_or_idle(generation))
                .unwrap_or(false);
            if !should_continue {
                break;
            }
        }
        drop(in_flight_guard);
    });
}

fn setup_conversation_loader(
    loader: ConversationLoaderCtx,
    ledger_rev: ReadSignal<u64>,
    local_refresh: ReadSignal<u64>,
) {
    let load_conversation = Effect::new(
        move |prev_context: Option<Option<(String, ThreadTarget)>>| {
            let pid = loader.project_id.get();
            if pid.is_empty() {
                update_loader_state(loader.state, LoaderState::reset_context);
                loader.set_snapshot.set(None);
                loader.awaiting_run_snapshot.maybe_update(|pending| {
                    let had_entries = !pending.is_empty();
                    pending.clear();
                    had_entries
                });
                return None;
            }
            let target = loader.thread_target.get();
            ledger_rev.track();
            local_refresh.track();

            let current_context = (pid.clone(), target);
            let context_changed = prev_context.flatten().as_ref() != Some(&current_context);
            let Some(generation) = loader
                .state
                .try_update_value(|slot| slot.begin_or_mark_dirty(context_changed))
                .flatten()
            else {
                return Some(current_context);
            };
            spawn_conversation_fetch_loop(loader, pid, target, generation);

            Some(current_context)
        },
    );
    on_cleanup(move || load_conversation.stop());
}

fn derive_draft_key(
    project_id: Memo<String>,
    thread_target: RwSignal<ThreadTarget>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
) -> Memo<Option<DraftKey>> {
    Memo::new(move |_| {
        let pid = project_id.get();
        if pid.is_empty() {
            return None;
        }
        match thread_target.get() {
            ThreadTarget::NewChat => Some(DraftKey {
                project_id: pid,
                conversation_id: None,
            }),
            ThreadTarget::Selected(id) => Some(DraftKey {
                project_id: pid,
                conversation_id: Some(id),
            }),
            ThreadTarget::Latest => snapshot.with(|snap| {
                let resp = snap.as_ref()?;
                if resp
                    .active_conversation
                    .as_ref()
                    .is_some_and(|conv| conv.project_id != pid)
                {
                    return None;
                }
                Some(DraftKey {
                    project_id: pid.clone(),
                    conversation_id: resp.active_conversation.as_ref().map(|conv| conv.id),
                })
            }),
        }
    })
}

fn setup_draft_sync(
    draft_key: Memo<Option<DraftKey>>,
    draft_text: RwSignal<String>,
    deleting_targets: RwSignal<HashSet<(String, i64)>>,
    deleted_conversations: RwSignal<HashSet<(String, i64)>>,
) {
    let sync_draft = Effect::new(move |loaded_key: Option<Option<DraftKey>>| {
        let current_key = draft_key.get();
        let prev_key = loaded_key.flatten();
        if current_key != prev_key {
            let next_text = current_key.as_ref().map_or_else(String::new, |key| {
                load_manager_draft(&key.project_id, key.conversation_id)
            });
            if draft_text.get_untracked() != next_text {
                draft_text.set(next_text);
            }
            draft_text.track();
            return current_key;
        }
        let text = draft_text.get();
        if let Some(key) = &current_key {
            let blocked_by_delete = key.conversation_id.is_some_and(|cid| {
                is_conversation_deleting_or_deleted(
                    deleting_targets,
                    deleted_conversations,
                    &key.project_id,
                    cid,
                )
            });
            if !blocked_by_delete {
                save_manager_draft(&key.project_id, key.conversation_id, &text);
            }
        }
        current_key
    });
    on_cleanup(move || sync_draft.stop());
}

fn close_stage_popovers(schedules_menu_open: RwSignal<bool>, stop_vm_confirm_open: RwSignal<bool>) {
    stop_vm_confirm_open.set(false);
    schedules_menu_open.set(false);
}

fn dismiss_all_stage_popovers(
    schedules_menu_open: RwSignal<bool>,
    stop_vm_confirm_open: RwSignal<bool>,
    composer_popover: RwSignal<ComposerPopover>,
) {
    close_stage_popovers(schedules_menu_open, stop_vm_confirm_open);
    composer_popover.set(ComposerPopover::None);
}

fn resolve_owning_vm(
    target: ThreadTarget,
    snapshot: Option<&ManagerConversationResponse>,
) -> Option<ManagerOwningVmDto> {
    if target == ThreadTarget::NewChat {
        return None;
    }
    let resp = snapshot?;
    if let ThreadTarget::Selected(cid) = target
        && resp.active_conversation.as_ref().map(|c| c.id) != Some(cid)
    {
        return None;
    }
    resp.owning_vm.clone()
}

fn apply_stop_vm_snapshot_outcome(
    snapshot: &mut Option<ManagerConversationResponse>,
    vm_id: &str,
    succeeded: bool,
) -> bool {
    if !succeeded {
        return false;
    }
    if let Some(snap) = snapshot.as_mut()
        && snap.owning_vm.as_ref().is_some_and(|vm| vm.vm_id == vm_id)
    {
        snap.owning_vm = None;
        return true;
    }
    false
}

fn derive_composer_activity(
    thread_target: RwSignal<ThreadTarget>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
) -> Memo<ComposerActivity> {
    Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return ComposerActivity::default();
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(ComposerActivity::default, |resp| ComposerActivity {
                    turn_running: resp.is_running,
                    background_work: resp.has_background_work,
                })
        })
    })
}

fn derive_run_status_and_subagents(
    thread_target: RwSignal<ThreadTarget>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
) -> (
    Memo<Option<ManagerRunStatusDto>>,
    Memo<Vec<ManagerSubagentDto>>,
) {
    let run_status = Memo::new(move |_| {
        let target = thread_target.get();
        if target == ThreadTarget::NewChat {
            return None;
        }
        snapshot.with(|snap| {
            let resp = snap.as_ref()?;
            if let ThreadTarget::Selected(cid) = target
                && resp.active_conversation.as_ref().map(|c| c.id) != Some(cid)
            {
                return None;
            }
            resp.is_running.then(|| resp.run_status.clone()).flatten()
        })
    });
    let subagents = Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return Vec::new();
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(Vec::new, |resp| resp.subagents.clone())
        })
    });
    (run_status, subagents)
}

const BRANCH_DRAFT_DROPPED_ATTACHMENTS_TOAST: &str =
    "Branched text into draft — attachments from the original message were not copied.";

const fn branch_into_draft_notice(dropped_attachments: bool) -> Option<&'static str> {
    if dropped_attachments {
        Some(BRANCH_DRAFT_DROPPED_ATTACHMENTS_TOAST)
    } else {
        None
    }
}

struct DraftBranchPayload {
    content: String,
    dropped_attachments: bool,
}

fn resolve_snapshot_recovery(
    target: ThreadTarget,
    resp: Option<&ManagerConversationResponse>,
) -> Option<ManagerTurnRecoveryDto> {
    if target == ThreadTarget::NewChat {
        return None;
    }
    let resp = resp?;
    if let ThreadTarget::Selected(cid) = target
        && resp.active_conversation.as_ref().map(|conv| conv.id) != Some(cid)
    {
        return None;
    }
    resp.recovery
}

fn derive_thread_signals(
    project_id: Memo<String>,
    thread_target: RwSignal<ThreadTarget>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    sending: Memo<bool>,
    awaiting_run_snapshot: RwSignal<HashSet<(String, i64)>>,
) -> ThreadSignals {
    let active_conversation = Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return None;
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .and_then(|resp| resp.active_conversation.clone())
        })
    });
    let conversations = Memo::new(move |_| {
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(Vec::new, |resp| resp.conversations.clone())
        })
    });
    let blocks = Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return Vec::new();
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(Vec::new, |resp| resp.blocks.clone())
        })
    });
    let streaming_tails = Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return Vec::new();
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(Vec::new, |resp| resp.streaming_tails.clone())
        })
    });
    let queued_messages = Memo::new(move |_| {
        if thread_target.get() == ThreadTarget::NewChat {
            return Vec::new();
        }
        snapshot.with(|snap| {
            snap.as_ref()
                .map_or_else(Vec::new, |resp| resp.queued_messages.clone())
        })
    });
    let queued_parked_by_stop = Memo::new(move |_| {
        thread_target.get() != ThreadTarget::NewChat
            && snapshot.with(|snap| snap.as_ref().is_some_and(|resp| resp.queued_parked_by_stop))
    });
    let activity = derive_composer_activity(thread_target, snapshot);
    let (run_status, subagents) = derive_run_status_and_subagents(thread_target, snapshot);
    let recovery = Memo::new(move |_| {
        let target = thread_target.get();
        snapshot.with(|snap| resolve_snapshot_recovery(target, snap.as_ref()))
    });
    let owning_vm = Memo::new(move |_| {
        let target = thread_target.get();
        snapshot.with(|snap| resolve_owning_vm(target, snap.as_ref()))
    });
    let awaiting_snapshot = Memo::new(move |_| {
        let target_conv_id = match thread_target.get() {
            ThreadTarget::Selected(id) => Some(id),
            ThreadTarget::Latest => active_conversation.with(|conv| conv.as_ref().map(|c| c.id)),
            ThreadTarget::NewChat => None,
        };
        target_conv_id.is_some_and(|conv_id| {
            let current_project = project_id.get();
            awaiting_run_snapshot.with(|pending| pending.contains(&(current_project, conv_id)))
        })
    });
    let background_work_label = Memo::new(move |_| {
        let cur_activity = activity.get();
        if cur_activity.turn_running || sending.get() || awaiting_snapshot.get() {
            return None;
        }
        subagents.with(|list| format_background_work_label(list, cur_activity.background_work))
    });
    let active_working =
        Memo::new(move |_| activity.get().is_active() || sending.get() || awaiting_snapshot.get());
    let has_messages =
        Memo::new(move |_| !blocks.with(Vec::is_empty) || !streaming_tails.with(Vec::is_empty));
    ThreadSignals {
        project_id,
        active_conversation,
        conversations,
        blocks,
        streaming_tails,
        queued_messages,
        queued_parked_by_stop,
        activity,
        run_status,
        subagents,
        recovery,
        owning_vm,
        background_work_label,
        active_working,
        has_messages,
    }
}

fn persist_conversation_settings(
    thread: ThreadSignals,
    harness: HarnessId,
    model: String,
    effort: ReasoningEffortLevel,
    consent: Option<HarnessConsentCtx>,
    set_local_refresh: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
) {
    let Some(conv) = thread.active_conversation.get_untracked() else {
        return;
    };
    let pid = thread.project_id.get_untracked();
    let req = UpdateManagerSettingsRequest {
        harness: harness.clone(),
        model,
        reasoning_effort: effort,
    };
    spawn_local(async move {
        let outcome = api::update_manager_settings(&pid, conv.id, &req).await;
        if thread.project_id.try_get_untracked().as_deref() != Some(pid.as_str()) {
            return;
        }
        match outcome {
            Ok(_) => {
                if set_local_refresh.is_disposed() {
                    return;
                }
                set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
            }
            Err(err) => {
                if !consent
                    .is_some_and(|ctx| ctx.handle_consent_required_error(&err, Some(harness), None))
                {
                    show_toast.run((err.to_string(), true));
                }
            }
        }
    });
}

impl ActionCtx {
    fn build_composer_actions(&self, dictation: ManagerDictation) -> ComposerActions {
        let thread = self.thread;
        let model = self.model;
        let open_popover = self.composer.open_popover;
        let consent = self.consent;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        let select_model = Callback::new(move |picked: ManagerModelDto| {
            let current_effort = model.effort.get_untracked();
            let next_effort = if picked.supported_efforts.contains(&current_effort) {
                current_effort
            } else {
                picked.default_effort
            };
            model.pending_select_harness.set(None);
            model.set_harness.set(Some(picked.harness.clone()));
            model.set_model_id.set(picked.id.clone());
            model.set_effort.set(next_effort);
            model
                .prefs
                .update(|prefs| prefs.record_recent(picked.harness.clone(), &picked.id));
            let pid = thread.project_id.get_untracked();
            remember_project_selection(&pid, &picked.harness, &picked.id, next_effort);
            open_popover.set(ComposerPopover::None);
            persist_conversation_settings(
                thread,
                picked.harness,
                picked.id,
                next_effort,
                consent,
                set_local_refresh,
                show_toast,
            );
        });

        let select_effort = Callback::new(move |next_effort: ReasoningEffortLevel| {
            model.set_effort.set(next_effort);
            open_popover.set(ComposerPopover::None);
            let h = model.harness.get_untracked();
            let m = model.model_id.get_untracked();
            if let Some(harness) = h
                && !m.is_empty()
            {
                let pid = thread.project_id.get_untracked();
                remember_project_selection(&pid, &harness, &m, next_effort);
                persist_conversation_settings(
                    thread,
                    harness,
                    m,
                    next_effort,
                    consent,
                    set_local_refresh,
                    show_toast,
                );
            }
        });

        let schedules_menu_open = self.schedules_menu_open;
        let stop_vm_confirm_open = self.stop_vm_confirm_open;

        ComposerActions {
            dictation,
            select_model,
            select_effort,
            refresh_catalog: self.build_refresh_catalog_callback(),
            send: self.build_send_callback(),
            stop: self.build_stop_callback(dictation),
            composer_blur: self.build_composer_blur_callback(dictation),
            close_stage_popovers: Callback::new(move |()| {
                close_stage_popovers(schedules_menu_open, stop_vm_confirm_open);
            }),
            show_toast,
        }
    }

    fn build_refresh_catalog_callback(&self) -> Callback<()> {
        let project_id = self.thread.project_id;
        let model = self.model;
        let consent = self.consent;
        let show_toast = self.show_toast;
        let set_catalog = self.set_catalog;
        let set_catalog_load_seq = self.set_catalog_load_seq;
        let catalog_refreshing = self.composer.catalog_refreshing;
        let set_catalog_refreshing = self.set_catalog_refreshing;
        Callback::new(move |()| {
            if catalog_refreshing.get_untracked() {
                return;
            }
            set_catalog_refreshing.set(true);
            spawn_local(async move {
                let outcome = api::refresh_manager_catalog().await;
                if !set_catalog_refreshing.is_disposed() {
                    set_catalog_refreshing.set(false);
                }
                match outcome {
                    Ok(loaded) => {
                        apply_loaded_catalog(
                            loaded,
                            project_id,
                            set_catalog,
                            set_catalog_load_seq,
                            model,
                            consent,
                        );
                    }
                    Err(err) => {
                        if !set_catalog.is_disposed() {
                            show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn build_composer_blur_callback(
        &self,
        dictation: ManagerDictation,
    ) -> Callback<ComposerFocusTransition> {
        let ctx = *self;
        Callback::new(move |focus: ComposerFocusTransition| {
            materialize_new_chat(&ctx, dictation, focus);
        })
    }

    fn build_send_callback(&self) -> Callback<()> {
        let ctx = *self;
        Callback::new(move |()| {
            if ctx.composer.sending.get_untracked()
                || ctx.composer.deleting_active.get_untracked()
                || send_block_reason(
                    ctx.composer.attachments.has_uploading_untracked(),
                    ctx.composer.attachments.has_failed_untracked(),
                )
                .is_some()
            {
                return;
            }
            let pid = ctx.thread.project_id.get_untracked();
            let origin_thread = ctx.thread_target.get_untracked();
            let origin_epoch = ctx.thread_epoch.get_untracked();
            let target_conv_id = match origin_thread {
                ThreadTarget::Selected(id) => Some(id),
                ThreadTarget::Latest => {
                    ctx.thread.active_conversation.get_untracked().map(|c| c.id)
                }
                ThreadTarget::NewChat => None,
            };
            if target_conv_id.is_some_and(|cid| {
                is_conversation_deleting_or_deleted(
                    ctx.deleting_targets,
                    ctx.deleted_conversations,
                    &pid,
                    cid,
                )
            }) {
                return;
            }
            let draft = ctx.composer.draft_text.get_untracked();
            let quotes = ctx.composer.quotes.get_untracked();
            let content = compose_message_content(&quotes, &draft);
            let has_ready_attachments = ctx.composer.attachments.has_ready_untracked();
            if content.trim().is_empty() && !has_ready_attachments {
                return;
            }
            let staged_attachments = ctx.composer.attachments.take_ready_for_send();
            let attachment_ids = staged_attachments.attachment_ids();
            let saved = SavedComposerInput {
                draft,
                quotes,
                attachments: staged_attachments,
            };
            let origin_draft_key = ctx.draft_key.get_untracked();
            let pending_materialization = target_conv_id
                .is_none()
                .then(|| ctx.materializer.claim_for_send(&pid))
                .flatten();
            let h = ctx.model.harness.get_untracked();
            let m = ctx.model.model_id.get_untracked();
            let e = ctx.model.effort.get_untracked();
            let req = SendManagerMessageRequest {
                conversation_id: target_conv_id,
                content,
                attachment_ids,
                harness: h,
                model: (!m.is_empty()).then_some(m),
                reasoning_effort: (e != ReasoningEffortLevel::Unknown).then_some(e),
            };
            ctx.composer.draft_text.set(String::new());
            if let Some(key) = &origin_draft_key {
                save_manager_draft(&key.project_id, key.conversation_id, "");
            }
            ctx.composer.quotes.set(Vec::new());
            ctx.sending_targets
                .maybe_update(|pending| pending.insert((pid.clone(), origin_thread)));
            ctx.composer.open_popover.set(ComposerPopover::None);
            spawn_local(async move {
                let mut req = req;
                let mut materialized_conv = None;
                if let Some(waiter) = pending_materialization
                    && let MaterializationOutcome::Created { conversation, .. } = waiter.await
                {
                    req.conversation_id = Some(conversation.id);
                    materialized_conv = Some(conversation);
                }
                let outcome = api::send_manager_message(&pid, &req).await;
                let origin = SendOrigin {
                    project_id: &pid,
                    thread: origin_thread,
                    epoch: origin_epoch,
                    draft_key: origin_draft_key.as_ref(),
                    materialized: materialized_conv,
                    requested_harness: req.harness,
                };
                handle_send_outcome(&ctx, origin, saved, outcome);
            });
        })
    }

    fn build_stop_callback(&self, dictation: ManagerDictation) -> Callback<()> {
        let thread = self.thread;
        let composer = self.composer;
        let draft_key = self.draft_key;
        let deleting_targets = self.deleting_targets;
        let deleted_conversations = self.deleted_conversations;
        let set_stopping = self.set_stopping;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        Callback::new(move |()| {
            if composer.stopping.get_untracked() || composer.deleting_active.get_untracked() {
                return;
            }
            let Some(conv) = thread.active_conversation.get_untracked() else {
                return;
            };
            let pid = thread.project_id.get_untracked();
            if is_conversation_deleting_or_deleted(
                deleting_targets,
                deleted_conversations,
                &pid,
                conv.id,
            ) {
                return;
            }
            let stop_key = DraftKey {
                project_id: pid.clone(),
                conversation_id: Some(conv.id),
            };
            set_stopping.set(true);
            spawn_local(async move {
                let outcome = api::stop_manager_conversation(&pid, conv.id).await;
                let same_project =
                    thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
                let same_conversation =
                    draft_key.try_get_untracked().flatten().as_ref() == Some(&stop_key);
                if same_project && !set_stopping.is_disposed() {
                    set_stopping.set(false);
                }
                match outcome {
                    Ok(resp) => {
                        let conv_deleted = is_conversation_deleting_or_deleted(
                            deleting_targets,
                            deleted_conversations,
                            &pid,
                            conv.id,
                        );
                        if !conv_deleted && !resp.demoted_messages.is_empty() {
                            let existing = if same_conversation {
                                composer
                                    .draft_text
                                    .try_get_untracked()
                                    .unwrap_or_else(|| load_manager_draft(&pid, Some(conv.id)))
                            } else {
                                load_manager_draft(&pid, Some(conv.id))
                            };
                            let (merged, added_prefix_utf16) =
                                prepend_demoted_messages(&existing, &resp.demoted_messages);
                            save_manager_draft(&pid, Some(conv.id), &merged);
                            if same_conversation && !composer.draft_text.is_disposed() {
                                let merged_utf16 = merged.encode_utf16().count();
                                composer.draft_text.set(merged);
                                dictation.shift_insert_offset(added_prefix_utf16, merged_utf16);
                            }
                        }
                        if !resp.demoted_attachments.is_empty() {
                            if !conv_deleted && same_project && same_conversation {
                                composer
                                    .attachments
                                    .prepend_server_attachments(&pid, resp.demoted_attachments);
                            } else {
                                composer
                                    .attachments
                                    .discard_server_attachments(&pid, resp.demoted_attachments);
                            }
                        }
                        if same_project && !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                    Err(err) => {
                        if same_project && !set_stopping.is_disposed() {
                            show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn build_spine_callbacks(&self, set_url_state: WriteSignal<UrlState>) -> SpineCallbacks {
        let ctx = *self;
        let thread = self.thread;

        let edit_fork = Callback::new(move |(up_to_block_id, content): (Option<i64>, String)| {
            ctx.spawn_fork_continuation(
                ForkManagerContinuationKind::Edit {
                    up_to_block_id,
                    content,
                },
                None,
            );
        });

        let rerun_fork = Callback::new(move |up_to_block_id: i64| {
            ctx.spawn_fork_continuation(build_rerun_fork_kind(up_to_block_id), None);
        });

        let branch_into_draft = Callback::new(move |req: BranchIntoDraftRequest| {
            ctx.spawn_fork_continuation(
                build_branch_into_draft_kind(req.prev_block_id),
                Some(DraftBranchPayload {
                    content: req.content,
                    dropped_attachments: req.dropped_attachments,
                }),
            );
        });

        let open_task = Callback::new(move |task_id: i64| {
            let pid = thread.project_id.get_untracked();
            set_url_state.update(|state| {
                state.enter_project_stage(pid, Stage::Board);
                state.set_board_item(Some(BoardItem::Task(task_id)));
            });
        });

        SpineCallbacks {
            edit_fork,
            rerun_fork,
            branch_into_draft,
            recover_turn: self.build_recover_turn_callback(),
            open_task,
            show_toast: self.show_toast,
        }
    }

    fn spawn_fork_continuation(
        &self,
        kind: ForkManagerContinuationKind,
        draft_branch: Option<DraftBranchPayload>,
    ) {
        let thread = self.thread;
        let model = self.model;
        let composer = self.composer;
        let spine_ui = self.spine_ui;
        let thread_target = self.thread_target;
        let thread_epoch = self.thread_epoch;
        let pinned_to_bottom = self.pinned_to_bottom;
        let awaiting_run_snapshot = self.awaiting_run_snapshot;
        let consent = self.consent;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        let Some(conv) = thread.active_conversation.get_untracked() else {
            return;
        };
        let pid = thread.project_id.get_untracked();
        let origin_epoch = thread_epoch.get_untracked();
        let h = model.harness.get_untracked();
        let m = model.model_id.get_untracked();
        let e = model.effort.get_untracked();
        let starts_turn = draft_branch.is_none();
        let req = ForkManagerContinuationRequest {
            kind,
            harness: h,
            model: (!m.is_empty()).then_some(m),
            reasoning_effort: (e != ReasoningEffortLevel::Unknown).then_some(e),
        };
        spawn_local(async move {
            let outcome = api::fork_manager_conversation(&pid, conv.id, &req).await;
            if thread.project_id.try_get_untracked().as_deref() != Some(pid.as_str()) {
                return;
            }
            match outcome {
                Ok(resp) => {
                    if let Some(draft) = draft_branch.as_ref() {
                        save_manager_draft(&pid, Some(resp.conversation.id), &draft.content);
                    }
                    if thread_epoch.try_get_untracked() == Some(origin_epoch) {
                        ProjectUiState::update(&pid, |state| {
                            state.set_manager_conversation_id(Some(resp.conversation.id));
                        });
                        if spine_ui.expanded.try_get_untracked().is_some() {
                            spine_ui.reset();
                        }
                        if starts_turn && !awaiting_run_snapshot.is_disposed() {
                            awaiting_run_snapshot.maybe_update(|pending| {
                                pending.insert((pid.clone(), resp.conversation.id))
                            });
                        }
                        if !try_switch_thread_target(
                            thread_target,
                            thread_epoch,
                            ThreadTarget::Selected(resp.conversation.id),
                        ) || pinned_to_bottom.try_set(true).is_some()
                        {
                            return;
                        }
                        if let Some(draft) = draft_branch {
                            if !composer.draft_text.is_disposed() {
                                composer.draft_text.set(draft.content);
                            }
                            if let Some(notice) =
                                branch_into_draft_notice(draft.dropped_attachments)
                            {
                                show_toast.run((notice.to_owned(), false));
                            }
                            request_animation_frame(focus_manager_post_transfer);
                        }
                    }
                    if set_local_refresh.is_disposed() {
                        return;
                    }
                    set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                }
                Err(err) => {
                    if !consent.is_some_and(|consent_ctx| {
                        consent_ctx.handle_consent_required_error(&err, req.harness, None)
                    }) {
                        show_toast.run((err.to_string(), true));
                    }
                }
            }
        });
    }

    fn build_recover_turn_callback(&self) -> Callback<(i64, RecoverManagerTurnMode)> {
        let thread = self.thread;
        let model = self.model;
        let awaiting_run_snapshot = self.awaiting_run_snapshot;
        let recovering_targets = self.recovering_targets;
        let deleting_targets = self.deleting_targets;
        let deleted_conversations = self.deleted_conversations;
        let consent = self.consent;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        Callback::new(
            move |(target_block_id, mode): (i64, RecoverManagerTurnMode)| {
                let Some(conv) = thread.active_conversation.get_untracked() else {
                    return;
                };
                let pid = thread.project_id.get_untracked();
                if pid.is_empty()
                    || thread.activity.get_untracked().turn_running
                    || is_conversation_deleting_or_deleted(
                        deleting_targets,
                        deleted_conversations,
                        &pid,
                        conv.id,
                    )
                {
                    return;
                }
                let key = (pid.clone(), conv.id);
                if recovering_targets.with_untracked(|pending| pending.contains_key(&key)) {
                    return;
                }
                recovering_targets
                    .maybe_update(|pending| pending.insert(key.clone(), mode) != Some(mode));
                let active_harness = model.harness.get_untracked();
                let req = RecoverManagerTurnRequest {
                    mode,
                    target_block_id,
                };
                spawn_local(async move {
                    let outcome = api::recover_manager_conversation(&pid, conv.id, &req).await;
                    if !recovering_targets.is_disposed() {
                        recovering_targets.maybe_update(|pending| pending.remove(&key).is_some());
                    }
                    let same_project =
                        thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
                    match outcome {
                        Ok(_) => {
                            if same_project && !awaiting_run_snapshot.is_disposed() {
                                awaiting_run_snapshot
                                    .maybe_update(|pending| pending.insert((pid.clone(), conv.id)));
                            }
                            if same_project && !set_local_refresh.is_disposed() {
                                set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                            }
                        }
                        Err(err) => {
                            if same_project
                                && !recovering_targets.is_disposed()
                                && !consent.is_some_and(|consent_ctx| {
                                    consent_ctx.handle_consent_required_error(
                                        &err,
                                        active_harness,
                                        None,
                                    )
                                })
                            {
                                show_toast.run((err.to_string(), true));
                            }
                        }
                    }
                });
            },
        )
    }

    fn build_stop_subagent_callback(&self) -> Callback<i64> {
        let thread = self.thread;
        let set_snapshot = self.set_snapshot;
        let inspected_detail = self.inspected_subagent_detail;
        let stopping_ids = self.stopping_subagent_ids;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;
        Callback::new(move |subagent_id: i64| {
            let Some(conv) = thread.active_conversation.get_untracked() else {
                return;
            };
            let pid = thread.project_id.get_untracked();
            if pid.is_empty() || stopping_ids.with_untracked(|set| set.contains(&subagent_id)) {
                return;
            }
            stopping_ids.maybe_update(|set| set.insert(subagent_id));
            spawn_local(async move {
                let outcome = api::stop_manager_subagent(&pid, conv.id, subagent_id).await;
                let same_project =
                    thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
                let same_conversation = same_project
                    && thread
                        .active_conversation
                        .try_with_untracked(|active| {
                            active.as_ref().is_some_and(|item| item.id == conv.id)
                        })
                        .unwrap_or(false);
                match outcome {
                    Ok(response) => {
                        if same_conversation {
                            apply_stopped_subagent_locally(
                                set_snapshot,
                                inspected_detail,
                                conv.id,
                                &response.subagent,
                            );
                        }
                        if !stopping_ids.is_disposed() {
                            stopping_ids.maybe_update(|set| set.remove(&subagent_id));
                        }
                        if same_conversation && !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                    Err(err) => {
                        if !stopping_ids.is_disposed() {
                            stopping_ids.maybe_update(|set| set.remove(&subagent_id));
                        }
                        if same_project {
                            show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn build_select_conversation_callback(&self) -> Callback<i64> {
        let ctx = *self;
        Callback::new(move |cid: i64| {
            let pid = ctx.thread.project_id.get_untracked();
            ProjectUiState::update(&pid, |state| {
                state.set_manager_conversation_id(Some(cid));
            });
            ctx.spine_ui.reset();
            switch_thread_target(
                ctx.thread_target,
                ctx.thread_epoch,
                ThreadTarget::Selected(cid),
            );
        })
    }

    fn build_new_chat_callback(&self) -> Callback<()> {
        let ctx = *self;
        Callback::new(move |()| {
            let pid = ctx.thread.project_id.get_untracked();
            let was_new_chat = ctx.thread_target.get_untracked() == ThreadTarget::NewChat;
            if !pid.is_empty() {
                ProjectUiState::update(&pid, ProjectUiState::set_manager_new_chat);
                if was_new_chat && ctx.materializer.detach_for_new_chat(&pid) {
                    save_manager_draft(&pid, None, "");
                    ctx.composer.draft_text.set(String::new());
                    ctx.composer.quotes.set(Vec::new());
                    ctx.composer.attachments.clear();
                }
            }
            ctx.spine_ui.reset();
            switch_thread_target(ctx.thread_target, ctx.thread_epoch, ThreadTarget::NewChat);
            let stored = load_project_selection(&pid);
            let next = ctx.snapshot.with_untracked(|snap| {
                let snapshot_fallback = snapshot_fallback_for_project(snap.as_ref(), &pid);
                ctx.composer.catalog.with_untracked(|cat| {
                    resolve_new_chat_selection(
                        stored.as_ref(),
                        snapshot_fallback,
                        cat.as_ref(),
                        consent_allows_untracked(ctx.consent),
                    )
                })
            });
            if let Some(resolved) = next {
                apply_model_selection_if_alive(ctx.model, Some(resolved));
            }
        })
    }

    fn build_commit_delete_callback(&self, dictation: ManagerDictation) -> Callback<(String, i64)> {
        let ctx = *self;
        Callback::new(move |(pid, cid): (String, i64)| {
            if pid.is_empty() {
                return;
            }
            let already_deleting = ctx
                .deleting_targets
                .with_untracked(|pending| pending.contains(&(pid.clone(), cid)));
            if already_deleting {
                return;
            }
            ctx.deleting_targets
                .maybe_update(|pending| pending.insert((pid.clone(), cid)));
            spawn_local(async move {
                let outcome = api::delete_manager_conversation(&pid, cid).await;
                if !ctx.deleting_targets.is_disposed() {
                    ctx.deleting_targets
                        .maybe_update(|pending| pending.remove(&(pid.clone(), cid)));
                }
                let same_project =
                    ctx.thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
                match outcome {
                    Ok(()) => {
                        apply_deleted_conversation(&ctx, dictation, &pid, cid, same_project, true);
                    }
                    Err(err) => {
                        let recovery = plan_delete_failure_recovery(same_project);
                        if recovery.refresh_snapshot && !ctx.set_local_refresh.is_disposed() {
                            ctx.set_local_refresh
                                .update(|rev| *rev = rev.wrapping_add(1));
                        }
                        if recovery.surface_error && !ctx.deleting_targets.is_disposed() {
                            ctx.show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn build_keepalive_delete_callback(
        &self,
        dictation: ManagerDictation,
    ) -> Callback<(String, i64)> {
        let ctx = *self;
        Callback::new(move |(pid, cid): (String, i64)| {
            if pid.is_empty() {
                return;
            }
            api::delete_manager_conversation_keepalive(&pid, cid);
            let same_project =
                ctx.thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
            apply_deleted_conversation(&ctx, dictation, &pid, cid, same_project, false);
        })
    }

    fn build_toggle_board_notifications_callback(&self) -> Callback<(i64, bool)> {
        let thread = self.thread;
        let toggling = self.toggling_board_notifications;
        let deleting_targets = self.deleting_targets;
        let transferring_targets = self.transferring_targets;
        let deleted_conversations = self.deleted_conversations;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        Callback::new(move |(cid, enabled): (i64, bool)| {
            let pid = thread.project_id.get_untracked();
            if pid.is_empty()
                || toggling.with_untracked(|pending| pending.contains(&cid))
                || is_conversation_deleting_or_deleted(
                    deleting_targets,
                    deleted_conversations,
                    &pid,
                    cid,
                )
                || transferring_targets
                    .with_untracked(|pending| pending.iter().any(|(p, c)| p == &pid && *c == cid))
            {
                return;
            }
            toggling.maybe_update(|pending| pending.insert(cid));
            spawn_local(async move {
                let outcome = api::set_manager_board_notifications(&pid, cid, enabled).await;
                if !toggling.is_disposed() {
                    toggling.maybe_update(|pending| pending.remove(&cid));
                }
                let same_project =
                    thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
                match outcome {
                    Ok(()) => {
                        if same_project && !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                    Err(err) => {
                        if same_project && !toggling.is_disposed() {
                            show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn run_title_mutation<F>(
        &self,
        pending_targets: RwSignal<HashSet<(String, i64)>>,
        cid: i64,
        request: impl FnOnce(String, i64) -> F + 'static,
    ) where
        F: std::future::Future<Output = Result<String, ClientApiError>> + 'static,
    {
        let thread = self.thread;
        let deleting_targets = self.deleting_targets;
        let transferring_targets = self.transferring_targets;
        let deleted_conversations = self.deleted_conversations;
        let set_snapshot = self.set_snapshot;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        let pid = thread.project_id.get_untracked();
        let key = (pid.clone(), cid);
        if pid.is_empty()
            || pending_targets.with_untracked(|pending| pending.contains(&key))
            || is_conversation_deleting_or_deleted(
                deleting_targets,
                deleted_conversations,
                &pid,
                cid,
            )
            || transferring_targets.with_untracked(|pending| pending.contains(&key))
        {
            return;
        }
        pending_targets.maybe_update(|pending| pending.insert(key.clone()));
        spawn_local(async move {
            let outcome = request(pid.clone(), cid).await;
            if !pending_targets.is_disposed() {
                pending_targets.maybe_update(|pending| pending.remove(&key));
            }
            let same_project =
                thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
            match outcome {
                Ok(next_title) => {
                    if same_project {
                        apply_conversation_title_locally(set_snapshot, cid, &next_title);
                        if !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                }
                Err(err) => {
                    if same_project && !pending_targets.is_disposed() {
                        show_toast.run((err.to_string(), true));
                    }
                }
            }
        });
    }

    fn build_rename_conversation_callback(&self) -> Callback<(i64, String)> {
        let ctx = *self;
        Callback::new(move |(cid, title): (i64, String)| {
            ctx.run_title_mutation(ctx.renaming_targets, cid, move |pid, conv_id| async move {
                api::rename_manager_conversation(&pid, conv_id, &title)
                    .await
                    .map(|response| response.title)
            });
        })
    }

    fn build_regenerate_title_callback(&self) -> Callback<i64> {
        let ctx = *self;
        Callback::new(move |cid: i64| {
            ctx.run_title_mutation(
                ctx.regenerating_title_targets,
                cid,
                move |pid, conv_id| async move {
                    api::regenerate_manager_title(&pid, conv_id)
                        .await
                        .map(|response| response.title)
                },
            );
        })
    }

    fn build_transferred_callback(
        &self,
        dictation: ManagerDictation,
        on_select_project: Callback<String>,
    ) -> Callback<TransferCompleted> {
        let ctx = *self;
        Callback::new(move |completed: TransferCompleted| {
            apply_transferred_conversation(&ctx, dictation, on_select_project, completed);
        })
    }
}

fn apply_transferred_conversation(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    on_select_project: Callback<String>,
    completed: TransferCompleted,
) {
    let source_pid = completed.source_project_id;
    let current_pid = ctx
        .thread
        .project_id
        .try_get_untracked()
        .unwrap_or_default();
    let target_conv_id = completed.conversation.id;
    let target_pid = completed.target_project_id;
    let target_name = completed.target_project_name;

    if !ctx.deleted_conversations.is_disposed() {
        ctx.deleted_conversations
            .maybe_update(|deleted| deleted.remove(&(target_pid.clone(), target_conv_id)));
    }

    if completed.mode == TransferMode::Move {
        let source_key = DraftKey {
            project_id: source_pid.clone(),
            conversation_id: Some(completed.source_conv_id),
        };
        let existing_draft = if ctx.draft_key.try_get_untracked().flatten().as_ref()
            == Some(&source_key)
        {
            ctx.composer
                .draft_text
                .try_get_untracked()
                .unwrap_or_else(|| load_manager_draft(&source_pid, Some(completed.source_conv_id)))
        } else {
            load_manager_draft(&source_pid, Some(completed.source_conv_id))
        };
        let merged_draft = merge_moved_draft(&existing_draft, &completed.demoted_messages);
        if !merged_draft.is_empty() {
            save_manager_draft(&target_pid, Some(target_conv_id), &merged_draft);
        }
        if !completed.demoted_attachments.is_empty() {
            if completed.should_navigate {
                ctx.composer
                    .attachments
                    .prepend_server_attachments(&target_pid, completed.demoted_attachments);
            } else {
                ctx.composer
                    .attachments
                    .discard_server_attachments(&target_pid, completed.demoted_attachments);
            }
        }
        apply_deleted_conversation(
            ctx,
            dictation,
            &source_pid,
            completed.source_conv_id,
            current_pid == source_pid,
            true,
        );
    }

    if completed.should_navigate {
        ProjectUiState::update(&target_pid, |state| {
            state.set_stage(Stage::Manager);
            state.set_manager_conversation_id(Some(target_conv_id));
        });
        if !ctx.transfer_modal_conv_id.is_disposed()
            && ctx.transfer_modal_conv_id.get_untracked() == Some(completed.source_conv_id)
        {
            ctx.transfer_modal_conv_id.set(None);
        }
        if target_pid == current_pid {
            if !ctx.thread_target.is_disposed() {
                ctx.spine_ui.reset();
                switch_thread_target(
                    ctx.thread_target,
                    ctx.thread_epoch,
                    ThreadTarget::Selected(target_conv_id),
                );
                ctx.pinned_to_bottom.set(true);
            }
            if !ctx.set_local_refresh.is_disposed() {
                ctx.set_local_refresh
                    .update(|rev| *rev = rev.wrapping_add(1));
            }
        } else {
            on_select_project.run(target_pid);
        }
        request_animation_frame(focus_manager_post_transfer);
    } else if target_pid == current_pid && !ctx.set_local_refresh.is_disposed() {
        ctx.set_local_refresh
            .update(|rev| *rev = rev.wrapping_add(1));
    }

    let toast = match completed.mode {
        TransferMode::Move => format!("Moved Chat #{target_conv_id} to {target_name}"),
        TransferMode::Fork => format!("Forked Chat #{target_conv_id} to {target_name}"),
    };
    ctx.show_toast.run((toast, false));
}

fn clear_snapshot_active_fields(resp: &mut ManagerConversationResponse) {
    resp.active_conversation = None;
    resp.blocks.clear();
    resp.streaming_tails.clear();
    resp.queued_messages.clear();
    resp.queued_parked_by_stop = false;
    resp.settings = None;
    resp.is_running = false;
    resp.has_background_work = false;
    resp.run_status = None;
    resp.subagents.clear();
    resp.recovery = None;
    resp.owning_vm = None;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeleteFailureRecovery {
    refresh_snapshot: bool,
    surface_error: bool,
}

const fn plan_delete_failure_recovery(same_project: bool) -> DeleteFailureRecovery {
    DeleteFailureRecovery {
        refresh_snapshot: same_project,
        surface_error: true,
    }
}

fn apply_deleted_conversation(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    pid: &str,
    cid: i64,
    same_project: bool,
    refresh_snapshot: bool,
) {
    if !ctx.deleted_conversations.is_disposed() {
        ctx.deleted_conversations
            .maybe_update(|deleted| deleted.insert((pid.to_owned(), cid)));
    }
    save_manager_draft(pid, Some(cid), "");
    if !ctx.awaiting_run_snapshot.is_disposed() {
        ctx.awaiting_run_snapshot
            .maybe_update(|pending| pending.remove(&(pid.to_owned(), cid)));
    }
    if !ctx.sending_targets.is_disposed() {
        ctx.sending_targets
            .maybe_update(|pending| pending.remove(&(pid.to_owned(), ThreadTarget::Selected(cid))));
    }
    if !ctx.recovering_targets.is_disposed() {
        ctx.recovering_targets
            .maybe_update(|pending| pending.remove(&(pid.to_owned(), cid)).is_some());
    }
    if !same_project || ctx.set_snapshot.is_disposed() {
        ProjectUiState::update(pid, |state| {
            if state.manager_conversation_id() == Some(cid) {
                state.set_manager_conversation_id(None);
            }
        });
        return;
    }

    update_loader_state(ctx.loader_state, LoaderState::reset_context);

    let is_deleting_current_target = match ctx.thread_target.try_get_untracked() {
        Some(ThreadTarget::Selected(selected_id)) => selected_id == cid,
        Some(ThreadTarget::NewChat) | None => false,
        Some(ThreadTarget::Latest) => ctx
            .thread
            .active_conversation
            .try_get_untracked()
            .flatten()
            .is_some_and(|conv| conv.id == cid),
    };

    if is_deleting_current_target {
        dictation.cancel();
        ctx.composer.draft_text.set(String::new());
        ctx.composer.quotes.set(Vec::new());
        ctx.composer.attachments.clear();
        ctx.composer.open_popover.set(ComposerPopover::None);
        ctx.quote_popover.set(None);
        ctx.pinned_to_bottom.set(true);
        ctx.set_stopping.set(false);
        ctx.spine_ui.reset();
        ctx.inspected_subagent_id.set(None);
        ctx.inspected_subagent_detail.set(None);

        let next_conv_id = ctx
            .thread
            .conversations
            .try_with_untracked(|list| {
                list.iter()
                    .rev()
                    .find(|conv| conv.id != cid)
                    .map(|conv| conv.id)
            })
            .flatten();

        ProjectUiState::update(pid, |state| {
            state.set_manager_conversation_id(next_conv_id);
        });

        ctx.set_snapshot.update(|snap| {
            if let Some(resp) = snap.as_mut() {
                prune_conversation_from_list(&mut resp.conversations, cid);
                clear_snapshot_active_fields(resp);
            }
        });

        let next_target = next_conv_id.map_or(ThreadTarget::NewChat, ThreadTarget::Selected);
        switch_thread_target(ctx.thread_target, ctx.thread_epoch, next_target);
    } else {
        ProjectUiState::update(pid, |state| {
            if state.manager_conversation_id() == Some(cid) {
                state.set_manager_conversation_id(None);
            }
        });
        ctx.set_snapshot.update(|snap| {
            if let Some(resp) = snap.as_mut() {
                prune_conversation_from_list(&mut resp.conversations, cid);
                if resp
                    .active_conversation
                    .as_ref()
                    .is_some_and(|conv| conv.id == cid)
                {
                    clear_snapshot_active_fields(resp);
                }
            }
        });
    }

    if refresh_snapshot && !ctx.set_local_refresh.is_disposed() {
        ctx.set_local_refresh
            .update(|rev| *rev = rev.wrapping_add(1));
    }
}

fn prune_conversation_from_list(conversations: &mut Vec<ManagerConversationDto>, deleted_id: i64) {
    let promoted_parent = conversations
        .iter()
        .find(|conv| conv.id == deleted_id)
        .and_then(|conv| conv.parent_id);
    conversations.retain(|conv| conv.id != deleted_id);
    for conv in conversations {
        if conv.parent_id == Some(deleted_id) {
            conv.parent_id = promoted_parent;
        }
    }
}

struct SavedComposerInput {
    draft: String,
    quotes: Vec<String>,
    attachments: StagedSendAttachments,
}

fn join_in_flight_materialization(ctx: &ActionCtx, pid: &str) {
    let (Some(current_target), Some(origin_epoch)) = (
        ctx.thread_target.try_get_untracked(),
        ctx.thread_epoch.try_get_untracked(),
    ) else {
        return;
    };
    let origin_persisted = current_target.to_persisted();
    let Some(joined) = ctx.materializer.join_in_flight(pid, origin_persisted) else {
        return;
    };
    let ctx = *ctx;
    let pid = pid.to_owned();
    spawn_local(async move {
        if let MaterializationOutcome::Created {
            conversation,
            owner,
        } = joined.waiter.await
            && owner == MaterializationOwner::JoinedView(joined.join_id)
        {
            apply_materialized_conversation(
                &ctx,
                &pid,
                origin_epoch,
                origin_persisted,
                &joined.origin_draft,
                conversation,
                joined.settings,
            );
        }
    });
}

fn current_new_chat_block(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    pid: &str,
) -> Option<NewChatActivityBlock> {
    let sending = ctx.composer.sending.try_get_untracked()?;
    let deleting = ctx.composer.deleting_active.try_get_untracked()?;
    let dictating = dictation.phase.try_get_untracked()?.is_active();
    Some(if sending {
        NewChatActivityBlock::Sending
    } else if deleting {
        NewChatActivityBlock::Deleting
    } else if dictating {
        NewChatActivityBlock::Dictating
    } else if ctx.materializer.is_in_flight(pid) {
        NewChatActivityBlock::AlreadyMaterializing
    } else {
        NewChatActivityBlock::None
    })
}

fn build_create_conversation_selection(
    ctx: &ActionCtx,
) -> Option<(
    CreateManagerConversationRequest,
    Option<ManagerConversationSettingsDto>,
)> {
    let harness = ctx.model.harness.try_get_untracked()?;
    let model = ctx.model.model_id.try_get_untracked()?;
    let effort = ctx.model.effort.try_get_untracked()?;
    let allowed = harness.as_ref().is_some_and(|hid| {
        !model.is_empty()
            && ctx.consent.is_none_or(|consent_ctx| {
                !consent_ctx.is_loaded_untracked() || consent_ctx.is_allowed_untracked(hid)
            })
    });
    if allowed && let Some(harness) = harness {
        let reasoning_effort = (effort != ReasoningEffortLevel::Unknown).then_some(effort);
        let settings = reasoning_effort.map(|resolved_effort| ManagerConversationSettingsDto {
            harness: harness.clone(),
            model: model.clone(),
            reasoning_effort: resolved_effort,
        });
        Some((
            CreateManagerConversationRequest {
                harness: Some(harness),
                model: Some(model),
                reasoning_effort,
            },
            settings,
        ))
    } else {
        Some((CreateManagerConversationRequest::default(), None))
    }
}

fn materialize_new_chat(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    focus: ComposerFocusTransition,
) {
    let Some(draft_key) = ctx.draft_key.try_get_untracked() else {
        return;
    };
    let Some(pid) = ctx.thread.project_id.try_get_untracked() else {
        return;
    };
    let Some(draft) = ctx.composer.draft_text.try_get_untracked() else {
        return;
    };
    let Some(block) = current_new_chat_block(ctx, dictation, &pid) else {
        return;
    };
    let content = ComposerDraftContent { draft_text: &draft };
    if !should_materialize_on_blur(draft_key.as_ref(), focus, block, content) {
        return;
    }
    let (Some(origin_thread), Some(origin_epoch), Some((req, settings))) = (
        ctx.thread_target.try_get_untracked(),
        ctx.thread_epoch.try_get_untracked(),
        build_create_conversation_selection(ctx),
    ) else {
        return;
    };
    let origin_persisted = origin_thread.to_persisted();
    let Some((attempt, handle)) =
        ctx.materializer
            .begin(&pid, origin_persisted, draft.clone(), settings.clone())
    else {
        return;
    };
    save_manager_draft(&pid, None, &draft);
    let ctx = *ctx;
    spawn_local(async move {
        let outcome = api::create_manager_conversation(&pid, &req).await;
        ctx.materializer.finish(&pid, attempt);
        match outcome {
            Ok(resp) => {
                let created = resp.conversation;
                let owner = handle.resolve(created.clone());
                if owner == MaterializationOwner::Creator {
                    apply_materialized_conversation(
                        &ctx,
                        &pid,
                        origin_epoch,
                        origin_persisted,
                        &draft,
                        created,
                        settings,
                    );
                }
            }
            Err(err) => {
                handle.fail();
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "new chat materialization failed: {err}"
                )));
            }
        }
    });
}

fn apply_materialized_conversation(
    ctx: &ActionCtx,
    pid: &str,
    origin_epoch: u64,
    origin_persisted: PersistedManagerTarget,
    origin_draft: &str,
    created: ManagerConversationDto,
    settings: Option<ManagerConversationSettingsDto>,
) {
    let created_id = created.id;
    let live_project = ctx.thread.project_id.try_get_untracked();
    let live_target = ctx.thread_target.try_get_untracked();
    let live_epoch = ctx.thread_epoch.try_get_untracked();
    let saved_persisted = ProjectUiState::load(pid).manager_target();

    match plan_materialization_completion(
        pid,
        origin_epoch,
        origin_persisted,
        live_project.as_deref(),
        live_target,
        live_epoch,
        saved_persisted,
    ) {
        MaterializationCompletion::ActivateInView => {
            let live_draft = ctx.composer.draft_text.try_get_untracked();
            migrate_new_chat_draft_storage(
                pid,
                created_id,
                live_draft.as_deref(),
                origin_draft,
                true,
            );
            ProjectUiState::update(pid, |state| {
                state.set_manager_conversation_id(Some(created_id));
            });
            ctx.materializer.mark_materialized_transition(created_id);
            if !ctx.set_snapshot.is_disposed() {
                ctx.set_snapshot.update(|snap| {
                    apply_materialized_conversation_to_snapshot(snap, created, settings);
                });
            }
            switch_thread_target(
                ctx.thread_target,
                ctx.thread_epoch,
                ThreadTarget::Selected(created_id),
            );
        }
        MaterializationCompletion::KeepCurrentView {
            clear_new_chat_slot,
        } => {
            migrate_new_chat_draft_storage(
                pid,
                created_id,
                None,
                origin_draft,
                clear_new_chat_slot,
            );
            if !ctx.set_snapshot.is_disposed() {
                ctx.set_snapshot.update(|snap| {
                    append_conversation_to_snapshot(snap, created);
                });
            }
            if !ctx.set_local_refresh.is_disposed() {
                ctx.set_local_refresh
                    .update(|rev| *rev = rev.wrapping_add(1));
            }
        }
        MaterializationCompletion::PersistDetached {
            update_persisted_target,
        } => {
            migrate_new_chat_draft_storage(pid, created_id, None, origin_draft, true);
            if update_persisted_target {
                ProjectUiState::update(pid, |state| {
                    state.set_manager_conversation_id(Some(created_id));
                });
            }
        }
    }
}

struct SendOrigin<'a> {
    project_id: &'a str,
    thread: ThreadTarget,
    epoch: u64,
    draft_key: Option<&'a DraftKey>,
    materialized: Option<ManagerConversationDto>,
    requested_harness: Option<HarnessId>,
}

fn handle_send_outcome(
    ctx: &ActionCtx,
    origin: SendOrigin<'_>,
    saved: SavedComposerInput,
    outcome: Result<beamshift_contracts::SendManagerMessageResponse, ClientApiError>,
) {
    let pid = origin.project_id;
    let origin_thread = origin.thread;
    let live_project = ctx.thread.project_id.try_get_untracked();
    let same_project = live_project.as_deref() == Some(pid);
    let send_key = (pid.to_owned(), origin_thread);
    if !ctx.sending_targets.is_disposed() {
        ctx.sending_targets
            .maybe_update(|pending| pending.remove(&send_key));
    }
    match outcome {
        Ok(resp) => {
            drop(saved);
            let resp_deleted = is_conversation_deleting_or_deleted(
                ctx.deleting_targets,
                ctx.deleted_conversations,
                pid,
                resp.conversation_id,
            );
            if resp_deleted {
                return;
            }
            if let Some(persist_id) = plan_unmounted_send_persistence(
                pid,
                origin_thread.to_persisted(),
                live_project.as_deref(),
                ProjectUiState::load(pid).manager_target(),
                resp.conversation_id,
            ) {
                ProjectUiState::update(pid, |state| {
                    state.set_manager_conversation_id(Some(persist_id));
                });
                return;
            }
            if !same_project {
                return;
            }
            if !ctx.awaiting_run_snapshot.is_disposed() {
                ctx.awaiting_run_snapshot
                    .maybe_update(|pending| pending.insert((pid.to_owned(), resp.conversation_id)));
            }
            if ctx.thread_epoch.try_get_untracked() == Some(origin.epoch) {
                ProjectUiState::update(pid, |state| {
                    state.set_manager_conversation_id(Some(resp.conversation_id));
                });
                if !try_switch_thread_target(
                    ctx.thread_target,
                    ctx.thread_epoch,
                    ThreadTarget::Selected(resp.conversation_id),
                ) || ctx.pinned_to_bottom.try_set(true).is_some()
                {
                    return;
                }
            }
            if ctx.set_local_refresh.is_disposed() {
                return;
            }
            ctx.set_local_refresh
                .update(|rev| *rev = rev.wrapping_add(1));
        }
        Err(err) => {
            handle_send_error(ctx, origin, same_project, saved, &err);
        }
    }
}

fn handle_send_error(
    ctx: &ActionCtx,
    mut origin: SendOrigin<'_>,
    same_project: bool,
    saved: SavedComposerInput,
    err: &ClientApiError,
) {
    let origin_deleted = origin
        .draft_key
        .and_then(|key| key.conversation_id.map(|cid| (&key.project_id, cid)))
        .is_some_and(|(key_pid, cid)| {
            is_conversation_deleting_or_deleted(
                ctx.deleting_targets,
                ctx.deleted_conversations,
                key_pid,
                cid,
            )
        });
    if origin_deleted {
        saved.attachments.discard_on_server();
    } else if let Some(created) = origin.materialized.take() {
        restore_failed_send_into_materialized(ctx, &origin, same_project, created, saved);
    } else {
        restore_failed_send_draft(
            ctx.composer,
            ctx.draft_key,
            same_project,
            origin.draft_key,
            saved,
        );
    }
    if same_project
        && !origin_deleted
        && !ctx.sending_targets.is_disposed()
        && !ctx.consent.is_some_and(|consent_ctx| {
            consent_ctx.handle_consent_required_error(err, origin.requested_harness, None)
        })
    {
        ctx.show_toast.run((err.to_string(), true));
    }
}

fn restore_failed_send_into_materialized(
    ctx: &ActionCtx,
    origin: &SendOrigin<'_>,
    same_project: bool,
    created: ManagerConversationDto,
    saved: SavedComposerInput,
) {
    let pid = origin.project_id;
    let created_id = created.id;
    let still_on_origin =
        same_project && ctx.thread_epoch.try_get_untracked() == Some(origin.epoch);
    if still_on_origin {
        let live_draft = ctx
            .composer
            .draft_text
            .try_get_untracked()
            .unwrap_or_else(|| load_manager_draft(pid, None));
        let merged = merge_failed_send_draft(&saved.draft, &live_draft);
        let existing_target = load_manager_draft(pid, Some(created_id));
        let target_draft = merge_failed_send_draft(&existing_target, &merged);
        if !target_draft.is_empty() {
            save_manager_draft(pid, Some(created_id), &target_draft);
        }
        save_manager_draft(pid, None, "");
        ProjectUiState::update(pid, |state| {
            state.set_manager_conversation_id(Some(created_id));
        });
        ctx.materializer.mark_materialized_transition(created_id);
        if !ctx.set_snapshot.is_disposed() {
            ctx.set_snapshot.update(|snap| {
                apply_materialized_conversation_to_snapshot(snap, created, None);
            });
        }
        switch_thread_target(
            ctx.thread_target,
            ctx.thread_epoch,
            ThreadTarget::Selected(created_id),
        );
        if !target_draft.is_empty() {
            drop(ctx.composer.draft_text.try_set(target_draft));
        }
        restore_composer_extras_after_failed_send(ctx.composer, saved.quotes, saved.attachments);
        return;
    }

    let clear_new_chat_slot =
        !same_project || ctx.thread_target.try_get_untracked() != Some(ThreadTarget::NewChat);
    let pending_new = if clear_new_chat_slot {
        load_manager_draft(pid, None)
    } else {
        String::new()
    };
    let merged = merge_failed_send_draft(&saved.draft, &pending_new);
    let existing_target = load_manager_draft(pid, Some(created_id));
    let target_draft = merge_failed_send_draft(&existing_target, &merged);
    if !target_draft.is_empty() {
        save_manager_draft(pid, Some(created_id), &target_draft);
    }
    if clear_new_chat_slot {
        save_manager_draft(pid, None, "");
    }
    if same_project {
        if !ctx.set_snapshot.is_disposed() {
            ctx.set_snapshot.update(|snap| {
                append_conversation_to_snapshot(snap, created);
            });
        }
        if !ctx.set_local_refresh.is_disposed() {
            ctx.set_local_refresh
                .update(|rev| *rev = rev.wrapping_add(1));
        }
    } else {
        ProjectUiState::update(pid, |state| {
            if state.manager_target() == origin.thread.to_persisted() {
                state.set_manager_conversation_id(Some(created_id));
            }
        });
    }
    saved.attachments.discard_on_server();
}

fn restore_failed_send_draft(
    composer: ComposerSignals,
    draft_key: Memo<Option<DraftKey>>,
    same_project: bool,
    origin_draft_key: Option<&DraftKey>,
    saved: SavedComposerInput,
) {
    if same_project && draft_key.try_get_untracked().flatten().as_ref() == origin_draft_key {
        restore_composer_after_failed_send(composer, saved);
    } else {
        if let Some(key) = origin_draft_key
            && !saved.draft.is_empty()
            && load_manager_draft(&key.project_id, key.conversation_id).is_empty()
        {
            save_manager_draft(&key.project_id, key.conversation_id, &saved.draft);
        }
        saved.attachments.discard_on_server();
    }
}

fn restore_composer_after_failed_send(composer: ComposerSignals, saved: SavedComposerInput) {
    if let Some(cur_draft) = composer.draft_text.try_get_untracked()
        && cur_draft.trim().is_empty()
        && !saved.draft.is_empty()
    {
        drop(composer.draft_text.try_set(saved.draft));
    }
    restore_composer_extras_after_failed_send(composer, saved.quotes, saved.attachments);
}

fn restore_composer_extras_after_failed_send(
    composer: ComposerSignals,
    quotes: Vec<String>,
    attachments: StagedSendAttachments,
) {
    if let Some(cur_quotes) = composer.quotes.try_get_untracked()
        && cur_quotes.is_empty()
        && !quotes.is_empty()
    {
        drop(composer.quotes.try_set(quotes));
    }
    composer.attachments.restore_after_failed_send(attachments);
}

fn build_withdraw_callback(
    thread: ThreadSignals,
    set_local_refresh: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
) -> Callback<i64> {
    Callback::new(move |block_id: i64| {
        let Some(conv) = thread.active_conversation.get_untracked() else {
            return;
        };
        let pid = thread.project_id.get_untracked();
        spawn_local(async move {
            let outcome = api::withdraw_manager_queued_message(&pid, conv.id, block_id).await;
            if thread.project_id.try_get_untracked().as_deref() != Some(pid.as_str()) {
                return;
            }
            match outcome {
                Ok(()) => {
                    if set_local_refresh.is_disposed() {
                        return;
                    }
                    set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    })
}

fn attach_selection_listener(on_change: Callback<()>) {
    let guard = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| {
            let target: EventTarget = document.into();
            let callback = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                on_change.run(());
            });
            match target.add_event_listener_with_callback(
                "selectionchange",
                callback.as_ref().unchecked_ref(),
            ) {
                Ok(()) => Some(SelectionListenerGuard { target, callback }),
                Err(err) => {
                    web_sys::console::warn_2(&"selectionchange attach failed".into(), &err);
                    None
                }
            }
        });
    let holder = StoredValue::new_local(guard);
    on_cleanup(move || {
        holder.update_value(|slot| *slot = None);
    });
}

fn install_scroll_resize_observer(
    scroll_ref: NodeRef<Div>,
    pinned_to_bottom: RwSignal<bool>,
    last_client_height: StoredValue<i32>,
) {
    let observer_slot =
        StoredValue::new_local(Option::<(ResizeObserver, Closure<dyn FnMut()>)>::None);
    let attach = Effect::new(move |_| {
        let Some(scroll_el) = scroll_ref.get() else {
            return;
        };
        if observer_slot.with_value(Option::is_some) {
            return;
        }
        last_client_height.set_value(scroll_el.client_height());
        let container = scroll_el.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            if pinned_to_bottom.is_disposed() {
                return;
            }
            let next_height = container.client_height();
            if last_client_height
                .try_update_value(|height| *height = next_height)
                .is_none()
            {
                return;
            }
            if pinned_to_bottom.get_untracked() {
                container.set_scroll_top(container.scroll_height());
            }
        });
        match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                let element: &Element = scroll_el.as_ref();
                observer.observe(element);
                observer_slot.set_value(Some((observer, callback)));
            }
            Err(err) => {
                web_sys::console::warn_2(&"thread scroll resize observer failed".into(), &err);
            }
        }
    });
    on_cleanup(move || {
        attach.stop();
        observer_slot.update_value(|slot| {
            if let Some((observer, callback)) = slot.take() {
                observer.disconnect();
                drop(callback);
            }
        });
    });
}

#[component]
fn ScrollableThreadPane(
    active_project: Memo<Option<ProjectRecord>>,
    thread: ThreadSignals,
    project_root: Memo<String>,
    pinned_to_bottom: RwSignal<bool>,
    quotes: RwSignal<Vec<String>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    spine_ui: SpineUiState,
    spine_callbacks: SpineCallbacks,
    recovering_mode: Memo<Option<RecoverManagerTurnMode>>,
    subagent_spine_ctx: SubagentSpineContext,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    let scroll_ref = NodeRef::<Div>::new();
    let thread_ref = NodeRef::<Div>::new();
    let scroll_frame = StoredValue::new_local(Option::<AnimationFrameRequestHandle>::None);
    let last_client_height = StoredValue::new(0_i32);

    install_scroll_resize_observer(scroll_ref, pinned_to_bottom, last_client_height);

    let scroll_to_bottom = move || {
        if let Some(el) = scroll_ref.get_untracked() {
            last_client_height.set_value(el.client_height());
            el.set_scroll_top(el.scroll_height());
            pinned_to_bottom.set(true);
        }
    };

    let auto_follow = Effect::new(move |_| {
        thread.blocks.track();
        thread.streaming_tails.track();
        thread.subagents.track();
        thread.active_working.track();
        thread.run_status.track();
        thread.background_work_label.track();
        if pinned_to_bottom.get_untracked() {
            schedule_animation_frame(scroll_frame, "manager thread scroll", move || {
                if pinned_to_bottom.try_get_untracked() == Some(true)
                    && let Some(el) = scroll_ref.try_get_untracked().flatten()
                {
                    last_client_height.set_value(el.client_height());
                    el.set_scroll_top(el.scroll_height());
                }
            });
        }
    });
    on_cleanup(move || {
        auto_follow.stop();
        cancel_animation_frame(scroll_frame);
    });

    let update_quote_selection = Callback::new(move |()| {
        if quote_popover.is_disposed() {
            return;
        }
        let next = thread_ref
            .try_get_untracked()
            .flatten()
            .and_then(|container| {
                let container_node: &Node = container.as_ref();
                read_quote_selection(container_node)
            });
        quote_popover.set(next);
    });

    attach_selection_listener(update_quote_selection);

    let apply_quote = move |text: String| {
        quotes.update(|list| {
            if !list.iter().any(|existing| existing == &text) {
                list.push(text);
            }
        });
        quote_popover.set(None);
        if let Some(window) = web_sys::window()
            && let Ok(Some(selection)) = window.get_selection()
            && let Err(err) = selection.remove_all_ranges()
        {
            web_sys::console::warn_2(&"selection clear failed".into(), &err);
        }
    };

    view! {
        <div class="relative flex-1 min-h-0">
            <div
                node_ref=scroll_ref
                class="absolute inset-0 overflow-y-auto overflow-x-hidden overscroll-contain"
                on:scroll=move |_| {
                    quote_popover.set(None);
                    if let Some(el) = scroll_ref.get_untracked() {
                        let current_height = el.client_height();
                        let prev_height = last_client_height.get_value();
                        last_client_height.set_value(current_height);
                        if current_height < prev_height && pinned_to_bottom.get_untracked() {
                            el.set_scroll_top(el.scroll_height());
                            return;
                        }
                        let distance = el.scroll_height() - el.scroll_top() - current_height;
                        pinned_to_bottom.set(distance <= SCROLL_PIN_THRESHOLD_PX);
                    }
                }
                on:mouseup=move |_| update_quote_selection.run(())
                on:keyup=move |_| update_quote_selection.run(())
            >
                <Show
                    when=move || thread.has_messages.get()
                    fallback=move || {
                        view! {
                            <ManagerEmptyState
                                active_project=active_project
                                on_edit_project=on_edit_project
                            />
                        }
                    }
                >
                    <div node_ref=thread_ref class="min-w-0">
                        <ManagerThreadView
                            blocks=thread.blocks
                            streaming_tails=thread.streaming_tails
                            active_working=thread.active_working
                            run_status=thread.run_status
                            background_work_label=thread.background_work_label
                            project_id=thread.project_id
                            project_root=project_root
                            conversation_id=Memo::new(move |_| {
                                thread
                                    .active_conversation
                                    .with(|conv| conv.as_ref().map(|item| item.id))
                            })
                            ui=spine_ui
                            callbacks=spine_callbacks
                            recovery=thread.recovery
                            recovering_mode=recovering_mode
                            subagents=subagent_spine_ctx
                        />
                    </div>
                </Show>
            </div>

            <Show when=move || thread.has_messages.get() && !pinned_to_bottom.get()>
                <button
                    type="button"
                    aria-label="Scroll to bottom"
                    class=format!(
                        "{POP_SHEET} absolute bottom-3 left-1/2 -translate-x-1/2 z-[25] h-8 px-3 rounded-full inline-flex items-center gap-1.5 text-[12px] font-medium text-text hover:text-text-strong cursor-pointer transition-colors"
                    )
                    on:click=move |event| {
                        event.stop_propagation();
                        scroll_to_bottom();
                    }
                >
                    <IconChevronsDown class="!w-3.5 !h-3.5" />
                    <span>"Latest"</span>
                </button>
            </Show>

            <Show when=move || quote_popover.get().is_some()>
                {move || {
                    quote_popover.get().map(|sel| {
                        let style = format!("left: {:.1}px; top: {:.1}px;", sel.left_px, sel.top_px);
                        let quote_text = sel.text;
                        let placement_cls = if sel.place_below {
                            format!(
                                "{POP_SHEET} fixed z-[85] h-[30px] px-2.5 -translate-x-1/2 inline-flex items-center gap-1.5 text-[12px] font-medium text-text hover:text-text-strong cursor-pointer"
                            )
                        } else {
                            format!(
                                "{POP_SHEET} fixed z-[85] h-[30px] px-2.5 -translate-x-1/2 -translate-y-full inline-flex items-center gap-1.5 text-[12px] font-medium text-text hover:text-text-strong cursor-pointer"
                            )
                        };
                        view! {
                            <button
                                type="button"
                                style=style
                                class=placement_cls
                                on:mousedown=move |event| {
                                    event.prevent_default();
                                    event.stop_propagation();
                                }
                                on:click=move |event| {
                                    event.stop_propagation();
                                    apply_quote(quote_text.clone());
                                }
                            >
                                <IconQuote class="!w-3.5 !h-3.5" />
                                <span>"Quote"</span>
                            </button>
                        }
                    })
                }}
            </Show>
        </div>
    }
}

#[component]
fn ManagerEmptyState(
    active_project: Memo<Option<ProjectRecord>>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    view! {
        <div class="min-h-full w-[min(680px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto flex flex-col items-center justify-center text-center gap-3 py-10">
            <div
                class="w-11 h-11 rounded-xl bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text"
                aria-hidden="true"
            >
                <IconMessageSquare class="!w-5 !h-5" />
            </div>
            <div class="flex flex-col items-center gap-1.5 max-w-full">
                <h1 class="font-display text-[20px] font-semibold tracking-[-0.018em] text-text-strong">
                    "Project Manager"
                </h1>
                <div class="inline-flex items-center gap-2 max-w-full flex-wrap justify-center">
                    <span class="text-[13.5px] font-medium text-text truncate max-w-[260px]">
                        {move || active_project.with(|item| item.as_ref().map_or_else(String::new, |p| p.name.clone()))}
                    </span>
                    <span class="text-text-faint" aria-hidden="true">"·"</span>
                    <span
                        class="max-w-full px-2 py-0.5 rounded-md bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-xs text-text-muted truncate"
                        title=move || active_project.with(|item| item.as_ref().map_or_else(String::new, crate::project_display::project_hover_title))
                    >
                        {move || active_project.with(|item| item.as_ref().map_or_else(String::new, |project| crate::project_display::project_subtitle(project).as_str().to_owned()))}
                    </span>
                </div>
            </div>
            <p class="text-[13.5px] text-text-muted max-w-[44ch] leading-relaxed">
                "Plan milestones, inspect code, and organize Board tasks with the Project Manager."
            </p>
            <div class="pt-1">
                <button
                    type="button"
                    class=BTN
                    on:click=move |event| {
                        event.stop_propagation();
                        if let Some(current) = active_project.get_untracked() {
                            on_edit_project.run(current);
                        }
                    }
                >
                    <IconPencil class="!w-3.5 !h-3.5" />
                    <span>"Configure project"</span>
                </button>
            </div>
        </div>
    }
}

#[component]
fn WaitingQueueStrip(
    messages: Memo<Vec<ManagerQueuedMessageDto>>,
    parked_by_stop: Memo<bool>,
    on_withdraw: Callback<i64>,
) -> impl IntoView {
    view! {
        <div
            class="rounded-[12px] bg-surface/85 shadow-[inset_0_0_0_1px_var(--border)] px-3 py-2 flex flex-col gap-1.5"
            on:click=move |event| event.stop_propagation()
        >
            <div class="flex items-center gap-2 text-[11.5px] font-medium text-text-muted">
                <span>"Queued"</span>
                <span class="h-[18px] min-w-[18px] px-1 rounded-[5px] bg-active text-text font-mono text-[11px] font-semibold inline-flex items-center justify-center tabular-nums">
                    {move || messages.with(Vec::len)}
                </span>
                <Show when=move || parked_by_stop.get()>
                    <span class="h-[18px] px-1.5 rounded-[5px] bg-warn-bg text-warn text-[11px] font-medium inline-flex items-center">
                        "Paused by Stop"
                    </span>
                </Show>
            </div>
            <div class="flex flex-col gap-1">
                <For each=move || messages.get() key=|item| item.block_id let:item>
                    {
                        let block_id = item.block_id;
                        let has_text = !item.content.trim().is_empty();
                        let has_attachments = !item.attachments.is_empty();
                        view! {
                            <div class="flex items-center gap-2 pl-2.5 pr-1 py-1 rounded-[8px] bg-hover text-[12.5px] text-text min-w-0">
                                <div class="flex-1 min-w-0 flex flex-col gap-1">
                                    {has_attachments.then(|| view! {
                                        <QueuedAttachmentBadges attachments=item.attachments />
                                    })}
                                    {has_text.then(|| view! {
                                        <span class="truncate">{item.content}</span>
                                    })}
                                </div>
                                <button
                                    type="button"
                                    aria-label="Withdraw queued message"
                                    title="Withdraw queued message"
                                    class="w-6 h-6 rounded-[6px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text flex-none cursor-pointer transition-colors"
                                    on:click=move |_| on_withdraw.run(block_id)
                                >
                                    <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                                </button>
                            </div>
                        }
                    }
                </For>
            </div>
        </div>
    }
}

fn prepend_demoted_messages(existing_draft: &str, demoted: &[String]) -> (String, usize) {
    if demoted.is_empty() {
        return (existing_draft.to_owned(), 0);
    }
    let joined = demoted.join("\n\n");
    let joined_utf16 = joined.encode_utf16().count();
    if existing_draft.trim().is_empty() {
        (joined, joined_utf16)
    } else {
        let added_prefix_utf16 = joined_utf16.saturating_add(2);
        (format!("{joined}\n\n{existing_draft}"), added_prefix_utf16)
    }
}

fn merge_moved_draft(existing_draft: &str, demoted: &[String]) -> String {
    prepend_demoted_messages(existing_draft, demoted).0
}

fn compose_message_content(quotes: &[String], text: &str) -> String {
    let mut parts = Vec::new();
    for quote in quotes {
        let quoted_lines: String = quote
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        if !quoted_lines.is_empty() {
            parts.push(quoted_lines);
        }
    }
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    parts.join("\n\n")
}

fn node_within_pm_prose(node: &Node) -> bool {
    let element = node
        .dyn_ref::<Element>()
        .cloned()
        .or_else(|| node.parent_element());
    element
        .and_then(|el| el.closest("[data-pm-prose='true']").ok().flatten())
        .is_some()
}

fn has_active_prose_selection() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    let Ok(Some(selection)) = window.get_selection() else {
        return false;
    };
    if selection.is_collapsed() || selection.range_count() == 0 {
        return false;
    }
    let Some(anchor) = selection.anchor_node() else {
        return false;
    };
    let Some(focus) = selection.focus_node() else {
        return false;
    };
    node_within_pm_prose(&anchor) && node_within_pm_prose(&focus)
}

fn read_quote_selection(container: &Node) -> Option<QuoteSelection> {
    let window = web_sys::window()?;
    let selection = window.get_selection().ok().flatten()?;
    if selection.is_collapsed() || selection.range_count() == 0 {
        return None;
    }
    let anchor = selection.anchor_node()?;
    let focus = selection.focus_node()?;
    if !container.contains(Some(&anchor)) || !container.contains(Some(&focus)) {
        return None;
    }
    if !node_within_pm_prose(&anchor) || !node_within_pm_prose(&focus) {
        return None;
    }
    let text = selection.to_string().as_string()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let range = selection.get_range_at(0).ok()?;
    let rect = range.get_bounding_client_rect();
    if rect.width() <= 0.0 && rect.height() <= 0.0 {
        return None;
    }
    let viewport_w = window.inner_width().ok()?.as_f64()?;
    let left_px = (rect.left() + rect.width() * 0.5).clamp(48.0, (viewport_w - 48.0).max(48.0));
    let (top_px, place_below) = if rect.top() < QUOTE_FLIP_TOP_THRESHOLD_PX {
        (rect.bottom() + 8.0, true)
    } else {
        (rect.top() - 8.0, false)
    };
    Some(QuoteSelection {
        text: trimmed.to_owned(),
        left_px,
        top_px,
        place_below,
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        ManagerConversationDto, ManagerConversationResponse, ManagerOwningVmDto,
        ManagerOwningVmState,
    };
    use leptos::prelude::*;

    use super::{
        DeleteFailureRecovery, ThreadTarget, apply_stop_vm_snapshot_outcome, close_stage_popovers,
        dismiss_all_stage_popovers, merge_moved_draft, plan_delete_failure_recovery,
        prune_conversation_from_list, resolve_owning_vm,
    };
    use crate::client_state::PersistedManagerTarget;
    use crate::manager::composer::{ComposerPopover, toggle_composer_popover};
    use crate::manager::owning_vm::close_siblings_for_stop_vm;

    fn sample_conv(id: i64, parent_id: Option<i64>) -> ManagerConversationDto {
        ManagerConversationDto {
            id,
            project_id: String::from("proj-1"),
            parent_id,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 1_000,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: Some(1_000),
            is_running: false,
        }
    }

    fn sample_snapshot(
        conv_id: i64,
        owning_vm: Option<ManagerOwningVmDto>,
    ) -> ManagerConversationResponse {
        let conv = sample_conv(conv_id, None);
        ManagerConversationResponse {
            conversations: vec![conv.clone()],
            active_conversation: Some(conv),
            blocks: Vec::new(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            is_running: false,
            has_background_work: false,
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm,
        }
    }

    #[test]
    fn merge_moved_draft_prepends_demoted_messages_before_existing_draft() {
        assert_eq!(merge_moved_draft("", &[]), "");
        assert_eq!(merge_moved_draft("unsent note", &[]), "unsent note");
        assert_eq!(
            merge_moved_draft("", &[String::from("first"), String::from("second")]),
            "first\n\nsecond"
        );
        assert_eq!(
            merge_moved_draft(
                "unsent note",
                &[String::from("first"), String::from("second")]
            ),
            "first\n\nsecond\n\nunsent note"
        );
    }

    #[test]
    fn thread_target_round_trips_with_persisted_manager_target() {
        for (target, persisted) in [
            (ThreadTarget::Latest, PersistedManagerTarget::Latest),
            (
                ThreadTarget::Selected(7),
                PersistedManagerTarget::Selected(7),
            ),
            (ThreadTarget::NewChat, PersistedManagerTarget::NewChat),
        ] {
            assert_eq!(target.to_persisted(), persisted);
            assert_eq!(ThreadTarget::from_persisted(persisted), target);
        }
    }

    #[test]
    fn prune_conversation_from_list_promotes_forks_for_middle_and_root_deletes() {
        let mut list = vec![
            sample_conv(1, None),
            sample_conv(2, Some(1)),
            sample_conv(3, Some(2)),
            sample_conv(4, None),
        ];

        prune_conversation_from_list(&mut list, 2);
        assert_eq!(
            list.iter()
                .map(|conv| (conv.id, conv.parent_id))
                .collect::<Vec<_>>(),
            vec![(1, None), (3, Some(1)), (4, None)]
        );

        prune_conversation_from_list(&mut list, 1);
        assert_eq!(
            list.iter()
                .map(|conv| (conv.id, conv.parent_id))
                .collect::<Vec<_>>(),
            vec![(3, None), (4, None)]
        );
    }

    #[test]
    fn delete_failure_recovery_always_surfaces_error_even_after_project_switch() {
        assert_eq!(
            plan_delete_failure_recovery(true),
            DeleteFailureRecovery {
                refresh_snapshot: true,
                surface_error: true,
            }
        );
        assert_eq!(
            plan_delete_failure_recovery(false),
            DeleteFailureRecovery {
                refresh_snapshot: false,
                surface_error: true,
            }
        );
    }

    #[test]
    fn branch_into_draft_notice_warns_only_when_attachments_were_dropped() {
        use super::{BRANCH_DRAFT_DROPPED_ATTACHMENTS_TOAST, branch_into_draft_notice};

        assert_eq!(branch_into_draft_notice(false), None);
        assert_eq!(
            branch_into_draft_notice(true),
            Some(BRANCH_DRAFT_DROPPED_ATTACHMENTS_TOAST)
        );
    }

    #[test]
    fn resolve_snapshot_recovery_hides_stale_recovery_on_conversation_switch_mismatch() {
        use beamshift_contracts::{ManagerRecoveryTargetKind, ManagerTurnRecoveryDto};

        use super::resolve_snapshot_recovery;

        let expected = ManagerTurnRecoveryDto {
            target_block_id: 42,
            kind: ManagerRecoveryTargetKind::TurnError,
            can_resume: true,
        };
        let snapshot = ManagerConversationResponse {
            conversations: vec![sample_conv(1, None), sample_conv(2, None)],
            active_conversation: Some(sample_conv(1, None)),
            blocks: Vec::new(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            is_running: false,
            has_background_work: false,
            run_status: None,
            subagents: Vec::new(),
            recovery: Some(expected),
            owning_vm: None,
        };

        assert_eq!(
            resolve_snapshot_recovery(ThreadTarget::NewChat, Some(&snapshot)),
            None
        );
        assert_eq!(
            resolve_snapshot_recovery(ThreadTarget::Selected(2), Some(&snapshot)),
            None
        );
        assert_eq!(
            resolve_snapshot_recovery(ThreadTarget::Selected(1), Some(&snapshot)),
            Some(expected)
        );
        assert_eq!(
            resolve_snapshot_recovery(ThreadTarget::Latest, Some(&snapshot)),
            Some(expected)
        );
        assert_eq!(
            resolve_snapshot_recovery(ThreadTarget::Selected(1), None),
            None
        );
    }

    #[test]
    fn resolve_owning_vm_hides_stale_vm_during_conversation_switch() {
        let vm = ManagerOwningVmDto {
            vm_id: String::from("vm-conv-10"),
            state: ManagerOwningVmState::Idle,
        };
        let snap = sample_snapshot(10, Some(vm.clone()));

        assert_eq!(
            resolve_owning_vm(ThreadTarget::Selected(10), Some(&snap)),
            Some(vm.clone())
        );
        assert_eq!(
            resolve_owning_vm(ThreadTarget::Latest, Some(&snap)),
            Some(vm)
        );
        assert_eq!(
            resolve_owning_vm(ThreadTarget::Selected(22), Some(&snap)),
            None
        );
        assert_eq!(resolve_owning_vm(ThreadTarget::NewChat, Some(&snap)), None);
        assert_eq!(resolve_owning_vm(ThreadTarget::Selected(10), None), None);
    }

    #[test]
    fn stop_vm_failure_keeps_owning_vm_visible_while_success_clears_matching_vm() {
        let vm = ManagerOwningVmDto {
            vm_id: String::from("vm-conv-10"),
            state: ManagerOwningVmState::Running,
        };
        let mut snap = Some(sample_snapshot(10, Some(vm.clone())));

        assert!(!apply_stop_vm_snapshot_outcome(
            &mut snap,
            "vm-conv-10",
            false
        ));
        assert_eq!(
            snap.as_ref().and_then(|resp| resp.owning_vm.clone()),
            Some(vm.clone())
        );

        assert!(!apply_stop_vm_snapshot_outcome(
            &mut snap,
            "vm-other-99",
            true
        ));
        assert_eq!(
            snap.as_ref().and_then(|resp| resp.owning_vm.clone()),
            Some(vm)
        );

        assert!(apply_stop_vm_snapshot_outcome(
            &mut snap,
            "vm-conv-10",
            true
        ));
        assert_eq!(snap.as_ref().and_then(|resp| resp.owning_vm.clone()), None);
    }

    #[test]
    fn stop_vm_popover_and_composer_pickers_are_mutually_exclusive() {
        let root_owner = Owner::new();
        root_owner.with(|| {
            let schedules_open = RwSignal::new(true);
            let stop_vm_confirm_open = RwSignal::new(false);
            let composer_popover = RwSignal::new(ComposerPopover::Model);

            close_siblings_for_stop_vm(schedules_open, composer_popover);
            stop_vm_confirm_open.set(true);
            assert!(!schedules_open.get_untracked());
            assert_eq!(composer_popover.get_untracked(), ComposerPopover::None);
            assert!(stop_vm_confirm_open.get_untracked());

            let close_stage = Callback::new(move |()| {
                close_stage_popovers(schedules_open, stop_vm_confirm_open);
            });
            toggle_composer_popover(composer_popover, ComposerPopover::Effort, close_stage);
            assert_eq!(composer_popover.get_untracked(), ComposerPopover::Effort);
            assert!(!stop_vm_confirm_open.get_untracked());
            assert!(!schedules_open.get_untracked());

            schedules_open.set(true);
            stop_vm_confirm_open.set(true);
            dismiss_all_stage_popovers(schedules_open, stop_vm_confirm_open, composer_popover);
            assert!(!schedules_open.get_untracked());
            assert!(!stop_vm_confirm_open.get_untracked());
            assert_eq!(composer_popover.get_untracked(), ComposerPopover::None);
        });
    }
}
