// SPDX-License-Identifier: AGPL-3.0-only

mod activity;
mod attachments;
mod boot_status;
mod chain_summary;
mod composer;
mod composer_scroll;
mod dictate;
mod exploration;
mod live_tail;
mod loading_state;
mod model_selection;
mod new_chat;
mod owning_vm;
mod pagination;
pub(crate) mod pickers;
mod prefetch;
mod railbar;
mod rich_copy;
mod schedules;
mod session_controls;
mod slash_commands;
mod spine;
mod spine_chains;
mod subagents;
mod thread_drag;
mod thread_scroll;
mod time_format;
mod tool_view;
mod transfer_modal;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    CreateManagerConversationRequest, CreateWorktreeRequest, ForkManagerContinuationKind,
    ForkManagerContinuationRequest, HarnessId, ManagerBlockDto, ManagerCatalogResponse,
    ManagerConversationDto, ManagerConversationResponse, ManagerConversationSettingsDto,
    ManagerHistoryWindowDto, ManagerModelDto, ManagerOwningVmDto, ManagerQueuedMessageDto,
    ManagerRunStage, ManagerRunStatusDto, ManagerStreamingTailDto, ManagerSubagentDetailResponse,
    ManagerSubagentDto, ManagerTurnRecoveryDto, MessageDeliveryMode, ProjectRecord,
    ProjectWorktreeRecord, ReasoningEffortLevel, RecoverManagerTurnMode, RecoverManagerTurnRequest,
    ScratchSummary, SendManagerMessageRequest, SendSlashCommandRequest, SlashCommandDescriptor,
    UpdateManagerSettingsRequest, UpdateSessionWorktreeRequest,
};
use leptos::html::Div;
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, Event, EventTarget, Node};

use crate::api::{self, ClientApiError};
use crate::attachment_blocks::QueuedAttachmentBadges;
use crate::chat_role::{ChatScope, ChatSurfaceRole};
use crate::client_state::{
    ChatDraftKey, ManagerModelPrefs, PersistedManagerTarget, ProjectUiState, ScratchUiState,
    SessionsMode, SharedManagerModelPrefs,
};
use crate::draft_sync::{
    DraftSnapshot, DraftSyncController, DraftSyncTarget, SendClearOutcome, SendClearToken,
    chat_draft_target_id, delete_server_draft_bg, dtos_to_quotes,
    merge_and_persist_server_draft_bg, merge_source_into_target_server_draft_bg,
    persist_server_draft_bg, quotes_to_dtos,
};
use crate::git_panel::{GitPanelCtx, bind_coding_session_git_context};
use crate::harness_auth::{AuthRetryAction, HarnessAuthCtx};
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconChevronsDown, IconClose, IconMessageSquare, IconPencil, IconQuote,
    IconRefreshCw, IconSquareDashed, IconTerminal, IconZap,
};
pub(crate) use crate::manager::activity::ActivityConcern;
use crate::manager::activity::{ActivityTrayState, ActivityViewer, ActivityViewerCtx};
use crate::manager::attachments::new_chat_attachments;
use crate::manager::composer::{
    ComposerActions, ComposerActivity, ComposerPopover, ComposerSignals, ManagerComposer,
};
use crate::manager::dictate::ManagerDictation;
use crate::manager::live_tail::{LiveTail, LoaderTrigger, setup_live_tail};
use crate::manager::loading_state::{
    ConversationFetchStart, ConversationLoadContext, ConversationLoadController,
    ConversationLoadState, derive_loading_signals, snapshot_for_active_target, snapshot_for_scope,
};
use crate::manager::model_selection::{
    pick_allowed_catalog_fallback, plan_snapshot_selection, reconcile_catalog_selection,
    resolve_candidate_selection, resolve_new_chat_selection, snapshot_fallback_for_scope,
};
pub use crate::manager::new_chat::ManagerMaterializerCtx;
use crate::manager::new_chat::{
    ComposerDraftContent, ComposerFocusTransition, MaterializationCompletion,
    MaterializationOutcome, MaterializationOwner, MaterializationWaiter, MigrateNewChatDraftArgs,
    NewChatActivityBlock, OriginDraftSnapshot, append_conversation_to_snapshot,
    apply_materialized_conversation_to_snapshot, merge_draft_quotes, merge_failed_send_draft,
    migrate_new_chat_draft_storage, plan_materialization_completion,
    plan_unmounted_send_persistence, seed_optimistic_sent_conversation, should_materialize_on_blur,
};
use crate::manager::owning_vm::OwningVmControlCtx;
use crate::manager::pagination::{
    merge_incremental_tail_into_snapshot, prepend_older_blocks_into_snapshot,
    resolve_incremental_tail_target, tail_requires_full_reload,
};
use crate::manager::prefetch::{PrefetchDecision, ScrollPrefetchEstimator, ScrollViewport};
pub(crate) use crate::manager::railbar::focus_composer_input;
use crate::manager::railbar::{
    RailbarActions, RailbarCtx, RailbarDockAndDrawer, RailbarOverlayCtx, RailbarState,
    RailbarTitleCtx, StageUtilityBar,
};
use crate::manager::schedules::SchedulesControlCtx;
use crate::manager::session_controls::{CodingSessionControlsCtx, SessionAdhocLaunchCtx};
pub use crate::manager::session_controls::{
    HeadlessChatLaunchCtx, SessionsModeSwitcher, WorktreeChoice,
};
use crate::manager::slash_commands::{
    ParsedSlashCommand, SLASH_COMMAND_BUSY_ERROR, SLASH_COMMAND_EXTRAS_ERROR,
    parse_slash_command_input, resolve_available_commands, resolve_harness_display_name,
    validate_new_session_slash_command,
};
use crate::manager::spine::{
    BranchIntoDraftRequest, ManagerThreadView, SpineCallbacks, SpineUiState,
    build_branch_into_draft_kind, build_rerun_fork_kind,
};
pub(crate) use crate::manager::subagents::subagent_role_label;
use crate::manager::subagents::{SubagentDrawerCtx, SubagentInspectDrawer, SubagentSpineContext};
use crate::manager::thread_drag::ThreadDrag;
use crate::manager::thread_scroll::{
    BottomFollowTracker, PrependHold, SentMessageReveal, ThreadAtSend, ThreadViewport,
    observe_thread_resize, scroll_element_to_bottom, scrolls_thread_with_key,
};
pub(crate) use crate::manager::time_format::format_elapsed_ms;
pub(crate) use crate::manager::tool_view::{
    ChainStableId, ExpandKey, ThinkingStableId, ToolStableId,
};
use crate::manager::transfer_modal::{
    ConversationTransferModal, TransferCompleted, TransferModalCtx, focus_manager_post_transfer,
};
pub(crate) use crate::manager::transfer_modal::{
    DestinationKind as TransferDestinationKind, TransferMode,
};
use crate::project_display::worktree_branch_label;
use crate::scroll_restore::{
    ScrollRestoreAxis, ScrollRestoreOutcome, ScrollRestorePagination,
    setup_paginated_scroll_restore,
};
use crate::session_import::format_imported_origin_banner;
use crate::sidepane::SidepaneCtx;
use crate::staged_attachments::{
    StagedAttachmentController, StagedSendAttachments, send_block_reason,
};
use crate::styles::{BTN, POP_SHEET, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone};
use crate::url_state::{
    BoardItem, ChatRouteTarget, Stage, UrlState, normalize_expanded_keys, sync_hash_set_with_url,
    sync_signal_with_url,
};
use crate::voice_model_status::VoiceModelStatus;

const QUOTE_FLIP_TOP_THRESHOLD_PX: f64 = 110.0;

fn monotonic_now_ms() -> f64 {
    thread_local! {
        static LAST_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }
    let raw = web_sys::window()
        .and_then(|window| window.performance())
        .map_or_else(js_sys::Date::now, |perf| perf.now());
    LAST_MS.with(|cell| {
        let prev = cell.get();
        let next = if raw.is_finite() && raw >= prev {
            raw
        } else {
            prev
        };
        cell.set(next);
        next
    })
}

#[component]
pub(in crate::manager) fn ScrollToLatestButton(
    visible: Signal<bool>,
    on_click: Callback<()>,
) -> impl IntoView {
    view! {
        <Show when=move || visible.get()>
            <button
                type="button"
                aria-label="Scroll to bottom"
                class=format!(
                    "{POP_SHEET} absolute bottom-3 left-1/2 -translate-x-1/2 z-[25] h-8 px-3 !rounded-full inline-flex items-center gap-1.5 text-[12px] font-medium text-text hover:text-text-strong cursor-pointer transition-colors"
                )
                on:click=move |event| {
                    event.stop_propagation();
                    on_click.run(());
                }
            >
                <IconChevronsDown class="!w-3.5 !h-3.5" />
                <span>"Latest"</span>
            </button>
        </Show>
    }
}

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
    scope: ChatScope,
    conversation_id: Option<i64>,
}

impl DraftKey {
    fn to_chat_key(&self, role: ChatSurfaceRole) -> ChatDraftKey {
        ChatDraftKey::new(role, self.scope.project_id(), self.conversation_id)
    }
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
    scope: Memo<Option<ChatScope>>,
    project_id: Memo<String>,
    active_conversation: Memo<Option<ManagerConversationDto>>,
    selected_conversation_id: Memo<Option<i64>>,
    conversations: Memo<Vec<ManagerConversationDto>>,
    blocks: Memo<Vec<ManagerBlockDto>>,
    has_more_before: Memo<bool>,
    streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    queued_messages: Memo<Vec<ManagerQueuedMessageDto>>,
    queued_parked_by_stop: Memo<bool>,
    activity: Memo<ComposerActivity>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    subagents: Memo<Vec<ManagerSubagentDto>>,
    recovery: Memo<Option<ManagerTurnRecoveryDto>>,
    owning_vm: Memo<Option<ManagerOwningVmDto>>,
    active_working: Memo<bool>,
    has_messages: Memo<bool>,
    is_loading_chats: Memo<bool>,
    is_loading_active_chat: Memo<bool>,
    chats_load_error: Memo<Option<String>>,
    active_chat_load_error: Memo<Option<String>>,
}

#[derive(Clone, Copy)]
pub struct CodingSessionViewProps {
    pub url_state: ReadSignal<UrlState>,
    pub is_managed_git: Memo<bool>,
    pub is_local_project: Memo<bool>,
    pub worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub sessions_mode: Memo<SessionsMode>,
    pub terminal_count: Memo<usize>,
    pub tabs_rev: ReadSignal<u64>,
    pub board_rev: ReadSignal<u64>,
    pub on_worktrees_changed: Callback<()>,
    pub on_select_sessions_mode: Callback<SessionsMode>,
    pub on_open_board_task: Callback<(String, i64)>,
    pub on_start_manual_checkout: Callback<String>,
}

#[derive(Clone, Copy)]
pub struct ScratchSessionViewProps {
    pub url_state: ReadSignal<UrlState>,
    pub on_active_scratch_change: Callback<Option<ScratchSummary>>,
}

#[derive(Clone, Copy)]
struct ManagerOnlyProps {
    url_state: ReadSignal<UrlState>,
    projects: Memo<Vec<ProjectRecord>>,
    schedules_rev: ReadSignal<u64>,
    on_select_project: Callback<String>,
    on_register_project: Callback<ProjectRecord>,
    on_edit_project: Callback<ProjectRecord>,
}

#[derive(Clone, Copy)]
enum ChatSurfaceProps {
    Manager(ManagerOnlyProps),
    CodingSession(CodingSessionViewProps),
    ScratchSession(ScratchSessionViewProps),
}

impl ChatSurfaceProps {
    const fn role(self) -> ChatSurfaceRole {
        match self {
            Self::Manager(_) => ChatSurfaceRole::Manager,
            Self::CodingSession(_) => ChatSurfaceRole::CodingSession,
            Self::ScratchSession(_) => ChatSurfaceRole::ScratchSession,
        }
    }

    const fn url_state(self) -> ReadSignal<UrlState> {
        match self {
            Self::Manager(props) => props.url_state,
            Self::CodingSession(props) => props.url_state,
            Self::ScratchSession(props) => props.url_state,
        }
    }

    const fn manager_props(self) -> Option<ManagerOnlyProps> {
        match self {
            Self::Manager(props) => Some(props),
            Self::CodingSession(_) | Self::ScratchSession(_) => None,
        }
    }

    const fn session_props(self) -> Option<CodingSessionViewProps> {
        match self {
            Self::CodingSession(props) => Some(props),
            Self::Manager(_) | Self::ScratchSession(_) => None,
        }
    }

    const fn scratch_props(self) -> Option<ScratchSessionViewProps> {
        match self {
            Self::ScratchSession(props) => Some(props),
            Self::Manager(_) | Self::CodingSession(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
struct ResetTargets {
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    load_controller: ConversationLoadController,
    older_blocks_reset: OlderBlocksReset,
    set_stopping: WriteSignal<bool>,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    attachments: StagedAttachmentController,
    open_popover: RwSignal<ComposerPopover>,
    command_error: RwSignal<Option<String>>,
    schedules_menu_open: RwSignal<bool>,
    worktree_menu_open: RwSignal<bool>,
    branch_picker_open: RwSignal<bool>,
    pending_worktree: RwSignal<WorktreeChoice>,
    stop_vm_confirm_open: RwSignal<bool>,
    transfer_modal_conv_id: RwSignal<Option<i64>>,
    inspected_subagent_id: RwSignal<Option<i64>>,
    inspected_subagent_detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    stopping_subagent_ids: RwSignal<HashSet<i64>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    at_bottom_follow: RwSignal<bool>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    spine_ui: SpineUiState,
}

#[derive(Clone, Copy)]
struct ActionCtx {
    role: ChatSurfaceRole,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    session_props: Option<CodingSessionViewProps>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    thread: ThreadSignals,
    model: ManagerModelState,
    composer: ComposerSignals,
    draft_key: Memo<Option<DraftKey>>,
    spine_ui: SpineUiState,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    load_controller: ConversationLoadController,
    loading_older_blocks: RwSignal<bool>,
    older_blocks_error: RwSignal<Option<String>>,
    older_blocks_generation: StoredValue<u64>,
    prefetch_estimator: StoredValue<ScrollPrefetchEstimator>,
    retry_load_seq: RwSignal<u64>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    schedules_menu_open: RwSignal<bool>,
    worktree_menu_open: RwSignal<bool>,
    branch_picker_open: RwSignal<bool>,
    pending_worktree: RwSignal<WorktreeChoice>,
    updating_worktree_projects: RwSignal<HashMap<String, usize>>,
    updating_worktree: Memo<bool>,
    materialized_from_epoch: StoredValue<Option<(String, u64, i64)>>,
    stop_vm_confirm_open: RwSignal<bool>,
    transfer_modal_conv_id: RwSignal<Option<i64>>,
    inspected_subagent_id: RwSignal<Option<i64>>,
    inspected_subagent_detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    stopping_subagent_ids: RwSignal<HashSet<i64>>,
    stopping_vm_ids: RwSignal<HashSet<String>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    at_bottom_follow: RwSignal<bool>,
    sent_message_reveal: RwSignal<SentMessageReveal>,
    direct_scroll_seq: StoredValue<u64>,
    sending_targets: RwSignal<HashMap<(ChatScope, ThreadTarget), MessageDeliveryMode>>,
    recovering_targets: RwSignal<HashMap<(ChatScope, i64), RecoverManagerTurnMode>>,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
    toggling_board_notifications: RwSignal<HashSet<i64>>,
    renaming_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    regenerating_title_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    deleted_conversations: RwSignal<HashSet<(ChatScope, i64)>>,
    materializer: ManagerMaterializerCtx,
    set_stopping: WriteSignal<bool>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    catalog_load_seq: ReadSignal<u64>,
    set_catalog_load_seq: WriteSignal<u64>,
    set_catalog_refreshing: WriteSignal<bool>,
    local_refresh: ReadSignal<u64>,
    set_local_refresh: WriteSignal<u64>,
    consent: Option<HarnessConsentCtx>,
    harness_auth: Option<HarnessAuthCtx>,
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
    role: ChatSurfaceRole,
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    selected_conversation_id: Memo<Option<i64>>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    load_state: RwSignal<ConversationLoadState>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    catalog_refreshing: ReadSignal<bool>,
    model: ManagerModelState,
    draft_text: RwSignal<String>,
    activity: Memo<ComposerActivity>,
    sending: Memo<bool>,
    sending_mode: Memo<Option<MessageDeliveryMode>>,
    stopping: ReadSignal<bool>,
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
    voice_model: VoiceModelStatus,
    show_toast: Callback<(String, bool)>,
}

fn build_composer_signals(
    init: &ComposerSignalsInit,
) -> (ComposerSignals, Memo<Option<DraftKey>>, ManagerDictation) {
    let attachments = new_chat_attachments(init.role, init.scope, init.show_toast);
    let available_commands = derive_available_commands(
        init.scope,
        init.thread_target,
        init.thread_epoch,
        init.snapshot,
        init.load_state,
        init.catalog,
        init.model.harness,
    );
    let deleting_active = derive_conversation_busy(
        init.scope,
        init.selected_conversation_id,
        init.deleting_targets,
        init.transferring_targets,
    );
    let draft_key = derive_draft_key(
        init.scope,
        init.thread_target,
        init.thread_epoch,
        init.snapshot,
        init.load_state,
    );
    let role = init.role;
    let draft_target = Memo::new(move |_| {
        draft_key
            .get()
            .map(|key| DraftSyncTarget::for_chat(role, key.scope.project_id(), key.conversation_id))
    });
    let draft_sync = DraftSyncController::new(draft_target);
    let dictation = ManagerDictation::new(
        init.voice_model,
        init.draft_text,
        draft_sync,
        draft_target,
        init.show_toast,
    );
    let signals = ComposerSignals {
        catalog: init.catalog,
        catalog_refreshing: init.catalog_refreshing,
        selected_harness: init.model.harness,
        selected_model_id: init.model.model_id,
        selected_effort: init.model.effort,
        pending_select_harness: init.model.pending_select_harness,
        model_prefs: init.model.prefs,
        draft_text: init.draft_text,
        draft_sync,
        quotes: RwSignal::new(Vec::new()),
        attachments,
        open_popover: RwSignal::new(ComposerPopover::None),
        available_commands,
        command_error: RwSignal::new(None),
        dismissed_slash_draft: RwSignal::new(None),
        activity: init.activity,
        sending: init.sending,
        sending_mode: init.sending_mode,
        stopping: init.stopping,
        deleting_active,
    };
    (signals, draft_key, dictation)
}

#[derive(Clone, Copy)]
struct ActionCtxInit {
    role: ChatSurfaceRole,
    url_state: ReadSignal<UrlState>,
    session_props: Option<CodingSessionViewProps>,
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    voice_model: VoiceModelStatus,
    show_toast: Callback<(String, bool)>,
}

struct ActionCtxParts {
    init: ActionCtxInit,
    base_project_root: Memo<String>,
    thread: ThreadSignals,
    model: ManagerModelState,
    composer: ComposerSignals,
    draft_key: Memo<Option<DraftKey>>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    load_controller: ConversationLoadController,
    retry_load_seq: RwSignal<u64>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    initial_worktree: WorktreeChoice,
    materializer: ManagerMaterializerCtx,
    sending_targets: RwSignal<HashMap<(ChatScope, ThreadTarget), MessageDeliveryMode>>,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
    set_stopping: WriteSignal<bool>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    catalog_load_seq: ReadSignal<u64>,
    set_catalog_load_seq: WriteSignal<u64>,
    set_catalog_refreshing: WriteSignal<bool>,
    local_refresh: ReadSignal<u64>,
    set_local_refresh: WriteSignal<u64>,
    consent: Option<HarnessConsentCtx>,
    harness_auth: Option<HarnessAuthCtx>,
}

fn resolve_initial_session_state(
    role: ChatSurfaceRole,
    url_state: ReadSignal<UrlState>,
    initial_scope: Option<&ChatScope>,
    materializer: ManagerMaterializerCtx,
) -> (ThreadTarget, WorktreeChoice, Option<HeadlessChatLaunchCtx>) {
    let launch_ctx = (role == ChatSurfaceRole::CodingSession)
        .then(use_context::<HeadlessChatLaunchCtx>)
        .flatten();
    let initial_launch = launch_ctx.and_then(|lc| {
        initial_scope
            .and_then(ChatScope::project_id)
            .and_then(|pid| lc.take_for_project(pid))
    });
    let url_initial_target = role
        .syncs_url_conversation_id()
        .then(|| url_state.with_untracked(|state| state.chat_route_target(role)))
        .flatten();
    if let Some(req) = initial_launch {
        if let Some(scope) = initial_scope {
            set_scope_new_chat(role, scope);
            if let Some(attempt) = materializer.detach_for_new_chat(role, scope) {
                delete_server_draft_bg(
                    DraftSyncTarget::for_chat(role, scope.project_id(), None),
                    None,
                );
                materializer.record_detached_attachments(attempt, Vec::new());
            }
        }
        return (ThreadTarget::NewChat, req.worktree, launch_ctx);
    }
    let target = match url_initial_target {
        Some(ChatRouteTarget::Selected(cid)) => ThreadTarget::Selected(cid),
        Some(ChatRouteTarget::NewChat) => ThreadTarget::NewChat,
        Some(ChatRouteTarget::Latest) | None => initial_scope
            .map_or(ThreadTarget::Latest, |scope| {
                ThreadTarget::from_persisted(load_scope_target(role, scope))
            }),
    };
    (target, WorktreeChoice::Default, launch_ctx)
}

fn derive_effective_project_root(
    base_project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    session_props: Option<CodingSessionViewProps>,
) -> Memo<String> {
    Memo::new(move |_| {
        if let Some(sp) = session_props
            && let Some(wt_id) = worktree_id.get()
            && let Some(wt_path) = sp.worktrees.with(|list| {
                list.iter()
                    .find(|wt| wt.id == wt_id)
                    .map(|wt| wt.path.clone())
            })
        {
            return wt_path;
        }
        base_project_root.get()
    })
}

fn derive_chat_scope(role: ChatSurfaceRole, project_id: Memo<String>) -> Memo<Option<ChatScope>> {
    if role == ChatSurfaceRole::ScratchSession {
        Memo::new(|_| Some(ChatScope::Scratch))
    } else {
        Memo::new(move |_| {
            let pid = project_id.get();
            (!pid.is_empty()).then_some(ChatScope::Project(pid))
        })
    }
}

struct CoreSignals {
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    set_catalog: WriteSignal<Option<ManagerCatalogResponse>>,
    catalog_load_seq: ReadSignal<u64>,
    set_catalog_load_seq: WriteSignal<u64>,
    catalog_refreshing: ReadSignal<bool>,
    set_catalog_refreshing: WriteSignal<bool>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    load_controller: ConversationLoadController,
    retry_load_seq: RwSignal<u64>,
    local_refresh: ReadSignal<u64>,
    set_local_refresh: WriteSignal<u64>,
    sending_targets: RwSignal<HashMap<(ChatScope, ThreadTarget), MessageDeliveryMode>>,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
    stopping: ReadSignal<bool>,
    set_stopping: WriteSignal<bool>,
}

impl CoreSignals {
    fn new() -> Self {
        let (catalog, set_catalog) = signal(Option::<ManagerCatalogResponse>::None);
        let (catalog_load_seq, set_catalog_load_seq) = signal(0_u64);
        let (catalog_refreshing, set_catalog_refreshing) = signal(false);
        let (snapshot, set_snapshot) = signal(Option::<ManagerConversationResponse>::None);
        let (local_refresh, set_local_refresh) = signal(0_u64);
        let (stopping, set_stopping) = signal(false);
        Self {
            catalog,
            set_catalog,
            catalog_load_seq,
            set_catalog_load_seq,
            catalog_refreshing,
            set_catalog_refreshing,
            snapshot,
            set_snapshot,
            load_controller: ConversationLoadController::new(),
            retry_load_seq: RwSignal::new(0_u64),
            local_refresh,
            set_local_refresh,
            sending_targets: RwSignal::new(HashMap::new()),
            awaiting_run_snapshot: RwSignal::new(HashSet::new()),
            deleting_targets: RwSignal::new(HashSet::new()),
            transferring_targets: RwSignal::new(HashSet::new()),
            stopping,
            set_stopping,
        }
    }
}

impl ActionCtx {
    fn init(init: ActionCtxInit) -> (Self, ManagerDictation) {
        let (project_id, base_project_root) = derive_project_memos(init.active_project);
        let scope = derive_chat_scope(init.role, project_id);
        let core = CoreSignals::new();
        let load_state = core.load_controller.state_signal();
        let consent = use_context::<HarnessConsentCtx>();
        let harness_auth = use_context::<HarnessAuthCtx>();
        let materializer =
            use_context::<ManagerMaterializerCtx>().unwrap_or_else(ManagerMaterializerCtx::new);
        let initial_scope = scope.get_untracked();
        let initial_selection = initial_scope
            .as_ref()
            .and_then(|active_scope| load_scope_selection(init.role, active_scope));
        let (initial_target, initial_worktree, launch_ctx) = resolve_initial_session_state(
            init.role,
            init.url_state,
            initial_scope.as_ref(),
            materializer,
        );
        let thread_target = RwSignal::new(initial_target);
        let thread_epoch = RwSignal::new(0_u64);
        let (sending, sending_mode) =
            derive_sending_signals(scope, thread_target, core.sending_targets);
        let model = ManagerModelState::new(initial_selection.as_ref(), consent);
        let draft_text = RwSignal::new(String::new());
        let thread = derive_thread_signals(
            ActiveSnapshotInputs {
                scope,
                thread_target,
                thread_epoch,
                snapshot: core.snapshot,
                load_state,
            },
            project_id,
            sending,
            core.awaiting_run_snapshot,
        );
        let (composer, draft_key, dictation) = build_composer_signals(&ComposerSignalsInit {
            role: init.role,
            scope,
            thread_target,
            thread_epoch,
            selected_conversation_id: thread.selected_conversation_id,
            snapshot: core.snapshot,
            load_state,
            catalog: core.catalog,
            catalog_refreshing: core.catalog_refreshing,
            model,
            draft_text,
            activity: thread.activity,
            sending,
            sending_mode,
            stopping: core.stopping,
            deleting_targets: core.deleting_targets,
            transferring_targets: core.transferring_targets,
            voice_model: init.voice_model,
            show_toast: init.show_toast,
        });
        let ctx = Self::assemble(&ActionCtxParts {
            init,
            base_project_root,
            thread,
            model,
            composer,
            draft_key,
            snapshot: core.snapshot,
            set_snapshot: core.set_snapshot,
            load_controller: core.load_controller,
            retry_load_seq: core.retry_load_seq,
            thread_target,
            thread_epoch,
            initial_worktree,
            materializer,
            sending_targets: core.sending_targets,
            awaiting_run_snapshot: core.awaiting_run_snapshot,
            deleting_targets: core.deleting_targets,
            transferring_targets: core.transferring_targets,
            set_stopping: core.set_stopping,
            set_catalog: core.set_catalog,
            catalog_load_seq: core.catalog_load_seq,
            set_catalog_load_seq: core.set_catalog_load_seq,
            set_catalog_refreshing: core.set_catalog_refreshing,
            local_refresh: core.local_refresh,
            set_local_refresh: core.set_local_refresh,
            consent,
            harness_auth,
        });
        ctx.wire_effects(
            dictation,
            init.ledger_rev,
            init.catalog_rev,
            init.set_url_state,
            launch_ctx,
        );
        (ctx, dictation)
    }

    fn assemble(parts: &ActionCtxParts) -> Self {
        let init = parts.init;
        let (worktree_id, project_root) = derive_worktree_and_root(
            init.role,
            parts.base_project_root,
            parts.thread.active_conversation,
            init.session_props,
        );
        let draft_key = parts.draft_key;
        let updating_worktree_projects = RwSignal::new(HashMap::<String, usize>::new());
        let updating_worktree =
            derive_project_counter_active(parts.thread.project_id, updating_worktree_projects);
        let (initial_expanded, initial_subagent, initial_transfer) =
            init.url_state.with_untracked(|state| {
                let expanded: HashSet<ExpandKey> =
                    state.overlays.expanded_keys.iter().cloned().collect();
                let transfer = (init.role == ChatSurfaceRole::Manager)
                    .then(|| state.overlays.transfer.as_ref().map(|t| t.conversation_id))
                    .flatten();
                (expanded, state.overlays.subagent_id, transfer)
            });
        let spine_ui = SpineUiState::new();
        if !initial_expanded.is_empty() {
            spine_ui.expanded.set(initial_expanded);
        }
        Self {
            role: init.role,
            url_state: init.url_state,
            set_url_state: init.set_url_state,
            session_props: init.session_props,
            project_root,
            worktree_id,
            thread: parts.thread,
            model: parts.model,
            composer: parts.composer,
            draft_key,
            spine_ui,
            snapshot: parts.snapshot,
            set_snapshot: parts.set_snapshot,
            load_controller: parts.load_controller,
            loading_older_blocks: RwSignal::new(false),
            older_blocks_error: RwSignal::new(None),
            older_blocks_generation: StoredValue::new(0_u64),
            prefetch_estimator: StoredValue::new(ScrollPrefetchEstimator::new()),
            retry_load_seq: parts.retry_load_seq,
            thread_target: parts.thread_target,
            thread_epoch: parts.thread_epoch,
            schedules_menu_open: RwSignal::new(false),
            worktree_menu_open: RwSignal::new(false),
            branch_picker_open: RwSignal::new(false),
            pending_worktree: RwSignal::new(parts.initial_worktree.clone()),
            updating_worktree_projects,
            updating_worktree,
            materialized_from_epoch: StoredValue::new(None),
            stop_vm_confirm_open: RwSignal::new(false),
            transfer_modal_conv_id: RwSignal::new(initial_transfer),
            inspected_subagent_id: RwSignal::new(initial_subagent),
            inspected_subagent_detail: RwSignal::new(None),
            stopping_subagent_ids: RwSignal::new(HashSet::new()),
            stopping_vm_ids: RwSignal::new(HashSet::new()),
            quote_popover: RwSignal::new(None),
            at_bottom_follow: RwSignal::new(true),
            sent_message_reveal: RwSignal::new(SentMessageReveal::Idle),
            direct_scroll_seq: StoredValue::new(0_u64),
            sending_targets: parts.sending_targets,
            recovering_targets: RwSignal::new(HashMap::new()),
            awaiting_run_snapshot: parts.awaiting_run_snapshot,
            deleting_targets: parts.deleting_targets,
            transferring_targets: parts.transferring_targets,
            toggling_board_notifications: RwSignal::new(HashSet::new()),
            renaming_targets: RwSignal::new(HashSet::new()),
            regenerating_title_targets: RwSignal::new(HashSet::new()),
            deleted_conversations: RwSignal::new(HashSet::new()),
            materializer: parts.materializer,
            set_stopping: parts.set_stopping,
            set_catalog: parts.set_catalog,
            catalog_load_seq: parts.catalog_load_seq,
            set_catalog_load_seq: parts.set_catalog_load_seq,
            set_catalog_refreshing: parts.set_catalog_refreshing,
            local_refresh: parts.local_refresh,
            set_local_refresh: parts.set_local_refresh,
            consent: parts.consent,
            harness_auth: parts.harness_auth,
            show_toast: init.show_toast,
        }
    }

    fn build_older_blocks_reset(&self) -> OlderBlocksReset {
        OlderBlocksReset {
            loading_older_blocks: self.loading_older_blocks,
            older_blocks_error: self.older_blocks_error,
            older_blocks_generation: self.older_blocks_generation,
            prefetch_estimator: self.prefetch_estimator,
        }
    }

    fn build_reset_targets(&self) -> ResetTargets {
        ResetTargets {
            set_snapshot: self.set_snapshot,
            load_controller: self.load_controller,
            older_blocks_reset: self.build_older_blocks_reset(),
            set_stopping: self.set_stopping,
            awaiting_run_snapshot: self.awaiting_run_snapshot,
            attachments: self.composer.attachments,
            open_popover: self.composer.open_popover,
            command_error: self.composer.command_error,
            schedules_menu_open: self.schedules_menu_open,
            worktree_menu_open: self.worktree_menu_open,
            branch_picker_open: self.branch_picker_open,
            pending_worktree: self.pending_worktree,
            stop_vm_confirm_open: self.stop_vm_confirm_open,
            transfer_modal_conv_id: self.transfer_modal_conv_id,
            inspected_subagent_id: self.inspected_subagent_id,
            inspected_subagent_detail: self.inspected_subagent_detail,
            stopping_subagent_ids: self.stopping_subagent_ids,
            quote_popover: self.quote_popover,
            at_bottom_follow: self.at_bottom_follow,
            thread_target: self.thread_target,
            thread_epoch: self.thread_epoch,
            spine_ui: self.spine_ui,
        }
    }

    fn wire_effects(
        &self,
        dictation: ManagerDictation,
        ledger_rev: ReadSignal<u64>,
        catalog_rev: ReadSignal<u64>,
        set_url_state: WriteSignal<UrlState>,
        launch_ctx: Option<HeadlessChatLaunchCtx>,
    ) {
        let reset_targets = self.build_reset_targets();
        let older_blocks_reset = self.build_older_blocks_reset();
        let loader = ConversationLoaderCtx {
            role: self.role,
            scope: self.thread.scope,
            thread_target: self.thread_target,
            thread_epoch: self.thread_epoch,
            snapshot: self.snapshot,
            set_snapshot: self.set_snapshot,
            controller: self.load_controller,
            awaiting_run_snapshot: self.awaiting_run_snapshot,
            deleted_conversations: self.deleted_conversations,
            catalog: self.composer.catalog,
            consent: self.consent,
            model_state: self.model,
            show_toast: self.show_toast,
            live_tail: LiveTail::new(),
        };
        setup_catalog_loader(self, catalog_rev);
        setup_pending_harness_selection(self);
        setup_consent_model_fallback(self.composer.catalog, self.model, self.consent);
        setup_project_reset_and_launch(self, dictation, &reset_targets, launch_ctx);
        setup_thread_dictation_cancel(self.thread_target, self.thread_epoch, dictation);
        setup_conversation_busy_composer_reset(
            self.composer.deleting_active,
            self.composer.open_popover,
            dictation,
        );
        setup_conversation_loader(
            loader,
            older_blocks_reset,
            ledger_rev,
            self.local_refresh,
            self.retry_load_seq,
        );
        setup_live_tail(loader, older_blocks_reset);
        setup_draft_sync(self);
        self.wire_url_overlay_sync(set_url_state);
        if self.role == ChatSurfaceRole::CodingSession
            && let Some(git_panel) = use_context::<GitPanelCtx>()
        {
            let active_wt = self.worktree_id;
            let pending_wt = self.pending_worktree;
            let session_props = self.session_props;
            let resolved_worktree = Memo::new(move |_| {
                active_wt.get().or_else(|| {
                    session_props.and_then(|sp| {
                        let git_backed = sp.is_managed_git.get();
                        let is_local = sp.is_local_project.get();
                        sp.worktrees.with(|list| {
                            pending_wt.with(|choice| {
                                choice
                                    .to_create_worktree_fields_for_project(
                                        git_backed, is_local, list,
                                    )
                                    .0
                            })
                        })
                    })
                })
            });
            bind_coding_session_git_context(
                git_panel,
                resolved_worktree,
                self.thread.active_working,
            );
        }
        if let Some(initial_scope) = self.thread.scope.get_untracked() {
            join_in_flight_materialization(self, &initial_scope);
        }
    }

    fn wire_url_overlay_sync(&self, set_url_state: WriteSignal<UrlState>) {
        if self.role.syncs_url_conversation_id() {
            setup_chat_url_sync(self, self.url_state, set_url_state);
        }
        sync_hash_set_with_url(
            self.spine_ui.expanded,
            self.url_state,
            set_url_state,
            |state| state.overlays.expanded_keys.clone(),
            |state, next| state.overlays.expanded_keys = next,
            normalize_expanded_keys,
        );
        sync_signal_with_url(
            self.inspected_subagent_id,
            self.url_state,
            set_url_state,
            |state| state.overlays.subagent_id,
            |state, next| state.overlays.subagent_id = next,
        );
    }

    fn build_schedules_ctx(&self, schedules_rev: ReadSignal<u64>) -> SchedulesControlCtx {
        let schedules_menu_open = self.schedules_menu_open;
        let worktree_menu_open = self.worktree_menu_open;
        let branch_picker_open = self.branch_picker_open;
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
                worktree_menu_open.set(false);
                branch_picker_open.set(false);
                open_popover.set(ComposerPopover::None);
                schedules_menu_open.update(|open| *open = !*open);
            }),
        }
    }

    fn build_session_controls_ctx(&self) -> Option<CodingSessionControlsCtx> {
        let sp = self.session_props?;
        if !self.role.supports_worktree_selector() {
            return None;
        }
        let ctx = *self;
        let worktree_disabled_running = Memo::new(move |_| {
            ctx.composer.sending.get()
                || (ctx.thread.active_conversation.with(Option::is_some)
                    && ctx.thread.activity.get().is_active())
        });
        let worktree_switch_disabled = Memo::new(move |_| {
            ctx.updating_worktree.get()
                || ctx.composer.deleting_active.get()
                || worktree_disabled_running.get()
        });
        let (on_select_existing_worktree, on_create_worktree) =
            self.build_worktree_switch_callbacks(sp);
        let adhoc = self.build_adhoc_launch_ctx(sp);
        let branch_picker_open = adhoc.branch_picker_open;

        Some(CodingSessionControlsCtx {
            is_managed_git: sp.is_managed_git,
            worktrees: sp.worktrees,
            active_conversation: self.thread.active_conversation,
            pending_worktree: self.pending_worktree,
            worktree_menu_open: self.worktree_menu_open,
            updating_worktree: self.updating_worktree,
            worktree_switch_disabled,
            worktree_disabled_running,
            sessions_mode: sp.sessions_mode,
            terminal_count: sp.terminal_count,
            on_select_existing_worktree,
            on_create_worktree,
            on_select_sessions_mode: sp.on_select_sessions_mode,
            on_before_open_worktree_menu: Callback::new(move |()| {
                branch_picker_open.set(false);
                ctx.schedules_menu_open.set(false);
                ctx.stop_vm_confirm_open.set(false);
                ctx.composer.open_popover.set(ComposerPopover::None);
                sp.on_worktrees_changed.run(());
            }),
            adhoc: StoredValue::new(adhoc),
        })
    }

    fn build_worktree_switch_callbacks(
        &self,
        sp: CodingSessionViewProps,
    ) -> (Callback<String>, Callback<Option<String>>) {
        let ctx = *self;
        let on_select_existing_worktree = Callback::new(move |wt_id: String| {
            let pid = ctx.thread.project_id.get_untracked();
            if pid.is_empty()
                || ctx.updating_worktree.get_untracked()
                || ctx.composer.sending.get_untracked()
            {
                return;
            }
            let Some(conv) = ctx.thread.active_conversation.get_untracked() else {
                ctx.pending_worktree.set(WorktreeChoice::Existing(wt_id));
                return;
            };
            if conv.worktree_id.as_deref() == Some(wt_id.as_str())
                || ctx.thread.activity.get_untracked().is_active()
            {
                return;
            }
            spawn_session_worktree_update(
                &ctx,
                sp.on_worktrees_changed,
                pid,
                conv.id,
                UpdateSessionWorktreeRequest {
                    worktree_id: Some(wt_id),
                    branch: None,
                    create_worktree: false,
                },
            );
        });

        let on_create_worktree = Callback::new(move |branch: Option<String>| {
            let pid = ctx.thread.project_id.get_untracked();
            if pid.is_empty()
                || ctx.updating_worktree.get_untracked()
                || ctx.composer.sending.get_untracked()
            {
                return;
            }
            let active_conv = ctx.thread.active_conversation.get_untracked();
            if active_conv.is_some() && ctx.thread.activity.get_untracked().is_active() {
                return;
            }
            if let Some(conv) = active_conv {
                spawn_session_worktree_update(
                    &ctx,
                    sp.on_worktrees_changed,
                    pid,
                    conv.id,
                    UpdateSessionWorktreeRequest {
                        worktree_id: None,
                        branch,
                        create_worktree: true,
                    },
                );
            } else {
                spawn_new_chat_worktree_create(&ctx, sp.on_worktrees_changed, pid, branch);
            }
        });

        (on_select_existing_worktree, on_create_worktree)
    }

    fn build_adhoc_launch_ctx(&self, sp: CodingSessionViewProps) -> SessionAdhocLaunchCtx {
        let ctx = *self;
        let access = use_context::<crate::access::AccessCtx>();
        let can_start_branch = Memo::new(move |_| {
            let pid = ctx.thread.project_id.get();
            !pid.is_empty()
                && access.is_some_and(|a| {
                    a.can_project_vm_use(&pid) && a.can_project_worktrees_write(&pid)
                })
        });
        let can_start_manual = Memo::new(move |_| {
            let pid = ctx.thread.project_id.get();
            !pid.is_empty()
                && access
                    .is_some_and(|a| a.can_project_vm_use(&pid) || a.can_project_shell_local(&pid))
        });
        let session_mutex = RwSignal::new(beamshift_contracts::ProjectSessionMutexDto::default());
        let branch_picker_open = self.branch_picker_open;
        let branches = RwSignal::new(Vec::<String>::new());
        let branches_loading = RwSignal::new(false);
        let branches_error = RwSignal::new(None::<String>);
        let launching_branch = RwSignal::new(None::<String>);

        self.attach_adhoc_mutex_effects(sp, session_mutex, branch_picker_open);
        let on_toggle_branch_picker = self.build_toggle_branch_picker_cb(
            session_mutex,
            branch_picker_open,
            branches,
            branches_loading,
            branches_error,
        );
        let on_start_branch = self.build_start_branch_cb(sp, branch_picker_open, launching_branch);
        let on_start_manual_checkout = Callback::new(move |()| {
            let pid = ctx.thread.project_id.get_untracked();
            if !pid.is_empty() {
                branch_picker_open.set(false);
                sp.on_start_manual_checkout.run(pid);
            }
        });
        let on_open_board_task = Callback::new(move |task_id: i64| {
            let pid = ctx.thread.project_id.get_untracked();
            if !pid.is_empty() {
                sp.on_open_board_task.run((pid, task_id));
            }
        });

        SessionAdhocLaunchCtx {
            is_git_backed: sp.is_managed_git,
            is_local_project: sp.is_local_project,
            can_start_branch,
            can_start_manual,
            session_mutex,
            branch_picker_open,
            branches,
            branches_loading,
            branches_error,
            launching_branch,
            on_toggle_branch_picker,
            on_start_branch,
            on_start_manual_checkout,
            on_open_board_task,
        }
    }

    fn attach_adhoc_mutex_effects(
        &self,
        sp: CodingSessionViewProps,
        session_mutex: RwSignal<beamshift_contracts::ProjectSessionMutexDto>,
        branch_picker_open: RwSignal<bool>,
    ) {
        let ctx = *self;
        let mutex_seq = StoredValue::new(0_u64);
        let refresh_mutex_effect = Effect::new(move |_| {
            let pid = ctx.thread.project_id.get();
            sp.tabs_rev.track();
            sp.board_rev.track();
            ctx.thread.conversations.track();
            ctx.thread.active_working.track();
            if pid.is_empty() {
                session_mutex.set(beamshift_contracts::ProjectSessionMutexDto::default());
                return;
            }
            let next_seq = mutex_seq.get_value().wrapping_add(1);
            mutex_seq.set_value(next_seq);
            spawn_local(async move {
                if let Ok(dto) = api::fetch_project_session_mutex(&pid).await
                    && !session_mutex.is_disposed()
                    && mutex_seq.try_get_value() == Some(next_seq)
                    && ctx.thread.project_id.get_untracked() == pid
                {
                    session_mutex.set(dto);
                }
            });
        });
        on_cleanup(move || refresh_mutex_effect.stop());

        let close_branch_on_project = Effect::new(move |_| {
            ctx.thread.project_id.track();
            branch_picker_open.set(false);
        });
        on_cleanup(move || close_branch_on_project.stop());
    }

    fn build_toggle_branch_picker_cb(
        &self,
        session_mutex: RwSignal<beamshift_contracts::ProjectSessionMutexDto>,
        branch_picker_open: RwSignal<bool>,
        branches: RwSignal<Vec<String>>,
        branches_loading: RwSignal<bool>,
        branches_error: RwSignal<Option<String>>,
    ) -> Callback<()> {
        let ctx = *self;
        let fetch_seq = StoredValue::new(0_u64);
        Callback::new(move |()| {
            let will_open = !branch_picker_open.get_untracked();
            branch_picker_open.set(will_open);
            if !will_open {
                let next_seq = fetch_seq.get_value().wrapping_add(1);
                fetch_seq.set_value(next_seq);
                return;
            }
            ctx.worktree_menu_open.set(false);
            ctx.schedules_menu_open.set(false);
            ctx.stop_vm_confirm_open.set(false);
            let pid = ctx.thread.project_id.get_untracked();
            if pid.is_empty() {
                return;
            }
            let next_seq = fetch_seq.get_value().wrapping_add(1);
            fetch_seq.set_value(next_seq);
            branches_loading.set(true);
            branches_error.set(None);
            spawn_local(async move {
                let branches_res = api::fetch_project_branches(&pid).await;
                let mutex_res = api::fetch_project_session_mutex(&pid).await;
                if fetch_seq.try_get_value() != Some(next_seq)
                    || ctx.thread.project_id.get_untracked() != pid
                {
                    return;
                }
                if let Ok(dto) = mutex_res
                    && !session_mutex.is_disposed()
                {
                    session_mutex.set(dto);
                }
                if branches_loading.is_disposed() {
                    return;
                }
                branches_loading.set(false);
                match branches_res {
                    Ok(resp) => {
                        branches.set(resp.branches);
                    }
                    Err(err) => {
                        branches_error.set(Some(err.to_string()));
                    }
                }
            });
        })
    }

    fn build_start_branch_cb(
        &self,
        sp: CodingSessionViewProps,
        branch_picker_open: RwSignal<bool>,
        launching_branch: RwSignal<Option<String>>,
    ) -> Callback<String> {
        let ctx = *self;
        Callback::new(move |branch: String| {
            if launching_branch.with_untracked(Option::is_some) {
                return;
            }
            let pid = ctx.thread.project_id.get_untracked();
            if pid.is_empty() {
                return;
            }
            launching_branch.set(Some(branch.clone()));
            spawn_local(async move {
                let req = beamshift_contracts::StartBranchSessionRequest {
                    branch: Some(branch.clone()),
                    harness: None,
                    model: None,
                    reasoning_effort: None,
                };
                match api::start_branch_session(&pid, &req).await {
                    Ok(resp) => {
                        let conv_id = resp.conversation.id;
                        if !launching_branch.is_disposed() {
                            launching_branch.set(None);
                            branch_picker_open.set(false);
                        }
                        if ctx.thread.project_id.get_untracked() == pid {
                            sp.on_worktrees_changed.run(());
                            ctx.set_local_refresh
                                .update(|rev| *rev = rev.wrapping_add(1));
                            ctx.show_toast
                                .run((format!("Started Session #{conv_id} on {branch}"), false));
                            ctx.build_select_conversation_callback().run(conv_id);
                        } else {
                            ctx.show_toast
                                .run((format!("Started Session #{conv_id} on {branch}"), false));
                        }
                    }
                    Err(err) => {
                        if !launching_branch.is_disposed() {
                            launching_branch.set(None);
                        }
                        ctx.show_toast.run((err.to_string(), true));
                    }
                }
            });
        })
    }

    fn build_owning_vm_ctx(&self) -> OwningVmControlCtx {
        let active_conversation = self.thread.active_conversation;
        let active_scratch = Memo::new(move |_| {
            active_conversation.with(|conv| conv.as_ref().and_then(|c| c.scratch.clone()))
        });
        OwningVmControlCtx {
            role: self.role,
            active_scratch,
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
                    Ok(resp) => {
                        let message = match resp.deleted_scratch {
                            Some(scratch) => {
                                format!("Stopped {vm_id} and deleted {}", scratch.name)
                            }
                            None => format!("Stopped VM {vm_id}"),
                        };
                        show_toast.run((message, false));
                    }
                    Err(err) => show_toast.run((err.to_string(), true)),
                }
            });
        })
    }

    fn build_railbar_title_ctx(&self) -> RailbarTitleCtx {
        let ctx = *self;
        let renaming_conversation_ids = Memo::new(move |_| {
            let Some(current_scope) = ctx.thread.scope.get() else {
                return HashSet::new();
            };
            ctx.renaming_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(scope, _)| scope == &current_scope)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        let regenerating_title_ids = Memo::new(move |_| {
            let Some(current_scope) = ctx.thread.scope.get() else {
                return HashSet::new();
            };
            ctx.regenerating_title_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(scope, _)| scope == &current_scope)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        RailbarTitleCtx {
            has_active_messages: self.thread.has_messages,
            renaming_conversation_ids,
            regenerating_title_ids,
            on_rename: self.build_rename_conversation_callback(),
            on_regenerate_title: self.build_regenerate_title_callback(),
        }
    }

    fn build_railbar_ctx(
        &self,
        dictation: ManagerDictation,
        schedules_rev: Option<ReadSignal<u64>>,
        activity_tray_open: Memo<bool>,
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
            let Some(current_scope) = ctx.thread.scope.get() else {
                return HashSet::new();
            };
            ctx.deleting_targets.with(|pending| {
                pending
                    .iter()
                    .filter(|(scope, _)| scope == &current_scope)
                    .map(|(_, cid)| *cid)
                    .collect::<HashSet<i64>>()
            })
        });
        let transferring_conversation_id = Memo::new(move |_| {
            let current_project = ctx.thread.project_id.get();
            if current_project.is_empty() {
                return None;
            }
            ctx.transferring_targets.with(|pending| {
                pending
                    .iter()
                    .find(|(pid, _)| pid == &current_project)
                    .map(|(_, cid)| *cid)
            })
        });
        let title = StoredValue::new(self.build_railbar_title_ctx());
        let overlays = StoredValue::new(RailbarOverlayCtx {
            composer_popover: self.composer.open_popover,
            stop_vm_confirm_open: self.stop_vm_confirm_open,
            activity_tray_open,
        });
        let on_retry_load = Callback::new(move |()| {
            if !ctx.retry_load_seq.is_disposed() {
                ctx.retry_load_seq.update(|seq| *seq = seq.wrapping_add(1));
            }
        });
        let actions = StoredValue::new(RailbarActions {
            on_select: self.build_select_conversation_callback(),
            on_new_chat: self.build_new_chat_callback(),
            on_retry_load,
            on_toggle_board_notifications: self.build_toggle_board_notifications_callback(),
            on_transfer: Callback::new(move |cid: i64| {
                ctx.transfer_modal_conv_id.set(Some(cid));
            }),
            on_commit_delete: self.build_commit_delete_callback(dictation),
            on_keepalive_delete: self.build_keepalive_delete_callback(dictation),
            on_dismiss_stage_popovers: Callback::new(move |()| {
                ctx.worktree_menu_open.set(false);
                dismiss_all_stage_popovers(
                    ctx.schedules_menu_open,
                    ctx.stop_vm_confirm_open,
                    ctx.composer.open_popover,
                );
            }),
            show_toast: self.show_toast,
        });
        RailbarCtx {
            role: self.role,
            scope: self.thread.scope,
            project_id: self.thread.project_id,
            conversations: self.thread.conversations,
            active_conversation: self.thread.active_conversation,
            selected_conversation_id: self.thread.selected_conversation_id,
            is_loading_chats: self.thread.is_loading_chats,
            is_loading_active_chat: self.thread.is_loading_active_chat,
            chats_load_error: self.thread.chats_load_error,
            active_chat_load_error: self.thread.active_chat_load_error,
            schedules: StoredValue::new(schedules_rev.map(|rev| self.build_schedules_ctx(rev))),
            session_controls: StoredValue::new(self.build_session_controls_ctx()),
            overlays,
            toggling_board_notifications_id,
            deleting_conversation_ids,
            transferring_conversation_id,
            title,
            actions,
        }
    }

    fn resolve_older_blocks_cursor(&self) -> Option<(ChatScope, i64, i64)> {
        let scope = self.thread.scope.get_untracked()?;
        let target = self.thread_target.get_untracked();
        let epoch = self.thread_epoch.get_untracked();
        let load_state = self.load_controller.state_signal();
        let (conv_id, before_block_id) = self.snapshot.with_untracked(|snap| {
            load_state.with_untracked(|state| {
                let resp =
                    snapshot_for_active_target(Some(&scope), target, epoch, snap.as_ref(), state)?;
                if !resp.history.has_more_before {
                    return None;
                }
                let conv_id = resp.active_conversation.as_ref()?.id;
                let before_block_id = resp.history.oldest_loaded_block_id?;
                Some((conv_id, before_block_id))
            })
        })?;
        Some((scope, conv_id, before_block_id))
    }

    fn update_prefetch_estimator(&self, update: impl FnOnce(&mut ScrollPrefetchEstimator)) {
        if !self.prefetch_estimator.is_disposed() {
            self.prefetch_estimator.update_value(update);
        }
    }

    fn handle_thread_scroll(&self, scroll_ref: NodeRef<Div>) {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        let viewport =
            ScrollViewport::from_dom(el.scroll_top(), el.scroll_height(), el.client_height());
        let has_more_before = self.thread.has_more_before.get_untracked();
        let now_ms = monotonic_now_ms();
        let decision = self
            .prefetch_estimator
            .try_update_value(|est| est.record_scroll(viewport, now_ms, has_more_before))
            .unwrap_or(PrefetchDecision::Idle);
        if let PrefetchDecision::Fetch { limit } = decision {
            self.start_older_blocks_fetch(scroll_ref, limit);
        }
    }

    fn handle_thread_resize(&self, scroll_ref: NodeRef<Div>) {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        let viewport =
            ScrollViewport::from_dom(el.scroll_top(), el.scroll_height(), el.client_height());
        let has_more_before = self.thread.has_more_before.get_untracked();
        let now_ms = monotonic_now_ms();
        let decision = self
            .prefetch_estimator
            .try_update_value(|est| est.record_resize(viewport, now_ms, has_more_before))
            .unwrap_or(PrefetchDecision::Idle);
        if let PrefetchDecision::Fetch { limit } = decision {
            self.start_older_blocks_fetch(scroll_ref, limit);
        }
    }

    fn handle_seed_restored_viewport(&self, scroll_ref: NodeRef<Div>) {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        let viewport =
            ScrollViewport::from_dom(el.scroll_top(), el.scroll_height(), el.client_height());
        let has_more_before = self.thread.has_more_before.get_untracked();
        let now_ms = monotonic_now_ms();
        let decision = self
            .prefetch_estimator
            .try_update_value(|est| est.seed_viewport(viewport, now_ms, has_more_before))
            .unwrap_or(PrefetchDecision::Idle);
        if let PrefetchDecision::Fetch { limit } = decision {
            self.start_older_blocks_fetch(scroll_ref, limit);
        }
    }

    fn handle_thread_wheel(&self, scroll_ref: NodeRef<Div>, delta_y: f64) {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        let viewport =
            ScrollViewport::from_dom(el.scroll_top(), el.scroll_height(), el.client_height());
        let has_more_before = self.thread.has_more_before.get_untracked();
        let now_ms = monotonic_now_ms();
        let decision = self
            .prefetch_estimator
            .try_update_value(|est| {
                est.record_upward_wheel_short_thread(viewport, delta_y, now_ms, has_more_before)
            })
            .unwrap_or(PrefetchDecision::Idle);
        if let PrefetchDecision::Fetch { limit } = decision {
            self.start_older_blocks_fetch(scroll_ref, limit);
        }
    }

    fn load_older_blocks_manual(&self, scroll_ref: NodeRef<Div>) {
        if self.loading_older_blocks.get_untracked() {
            return;
        }
        let now_ms = monotonic_now_ms();
        let Some(limit) = self
            .prefetch_estimator
            .try_update_value(|est| est.begin_manual_fetch(now_ms))
            .flatten()
        else {
            return;
        };
        self.start_older_blocks_fetch(scroll_ref, limit);
    }

    fn start_older_blocks_fetch(&self, scroll_ref: NodeRef<Div>, limit: usize) {
        let Some((scope, conv_id, before_block_id)) = self.resolve_older_blocks_cursor() else {
            self.update_prefetch_estimator(ScrollPrefetchEstimator::cancel_in_flight);
            return;
        };
        let Some(generation) = self.older_blocks_generation.try_update_value(|slot| {
            *slot = slot.wrapping_add(1);
            *slot
        }) else {
            self.update_prefetch_estimator(ScrollPrefetchEstimator::cancel_in_flight);
            return;
        };
        self.older_blocks_error.set(None);
        self.loading_older_blocks.set(true);

        let ctx = *self;
        let started_at_ms = monotonic_now_ms();

        spawn_local(async move {
            let outcome = api::fetch_conversation_blocks(
                ctx.role,
                scope.project_id(),
                conv_id,
                before_block_id,
                Some(limit),
            )
            .await;
            let completed_at_ms = monotonic_now_ms();
            let rtt_ms = (completed_at_ms - started_at_ms).max(0.0);

            if !ctx.is_current_older_blocks_fetch(&scope, generation) {
                return;
            }
            match outcome {
                Ok(page) => {
                    if ctx.set_snapshot.is_disposed() {
                        if !ctx.loading_older_blocks.is_disposed() {
                            ctx.loading_older_blocks.set(false);
                        }
                        return;
                    }
                    let hold = ctx.hold_viewport_for_prepend(scroll_ref, &scope, generation);
                    let mut prepend_outcome = None;
                    ctx.set_snapshot.update(|maybe_snap| {
                        if let Some(snap) = maybe_snap.as_mut() {
                            prepend_outcome =
                                prepend_older_blocks_into_snapshot(snap, before_block_id, page);
                        }
                    });
                    if !ctx.loading_older_blocks.is_disposed() {
                        ctx.loading_older_blocks.set(false);
                    }
                    let Some(outcome) = prepend_outcome else {
                        drop(hold);
                        ctx.update_prefetch_estimator(ScrollPrefetchEstimator::cancel_in_flight);
                        return;
                    };
                    let effective_added = if outcome
                        .oldest_loaded_block_id
                        .is_some_and(|next_oldest| next_oldest < before_block_id)
                    {
                        outcome.added_blocks
                    } else {
                        0
                    };
                    let finish = OlderBlocksPrependFinish {
                        scroll_ref,
                        scope,
                        generation,
                        added_blocks: effective_added,
                        has_more_before: outcome.has_more_before,
                        rtt_ms,
                    };
                    match hold {
                        Some(hold) => hold.release_after_next_frame(move || {
                            ctx.finish_older_blocks_prepend(&finish);
                        }),
                        None => ctx.finish_older_blocks_prepend(&finish),
                    }
                }
                Err(err) => {
                    if !ctx.loading_older_blocks.is_disposed() {
                        ctx.loading_older_blocks.set(false);
                    }
                    ctx.update_prefetch_estimator(|est| est.record_fetch_error(completed_at_ms));
                    if !ctx.older_blocks_error.is_disposed() {
                        ctx.older_blocks_error.set(Some(err.to_string()));
                    }
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    }

    fn is_current_older_blocks_fetch(&self, scope: &ChatScope, generation: u64) -> bool {
        self.older_blocks_generation.try_get_value() == Some(generation)
            && self.thread.scope.try_get_untracked().flatten().as_ref() == Some(scope)
    }

    fn hold_viewport_for_prepend(
        &self,
        scroll_ref: NodeRef<Div>,
        scope: &ChatScope,
        generation: u64,
    ) -> Option<PrependHold> {
        let el = scroll_ref.try_get_untracked().flatten()?;
        let scroller: &Element = el.as_ref();
        let ctx = *self;
        let scope = scope.clone();
        PrependHold::begin(
            scroller,
            move || ctx.is_current_older_blocks_fetch(&scope, generation),
            move |growth_px| {
                ctx.update_prefetch_estimator(|est| est.notify_prepend_height(growth_px));
            },
        )
    }

    fn finish_older_blocks_prepend(&self, finish: &OlderBlocksPrependFinish) {
        if !self.is_current_older_blocks_fetch(&finish.scope, finish.generation) {
            return;
        }
        let post_viewport = finish.scroll_ref.try_get_untracked().flatten().map(|el| {
            ScrollViewport::from_dom(el.scroll_top(), el.scroll_height(), el.client_height())
        });
        let now_ms = monotonic_now_ms();
        let next = self
            .prefetch_estimator
            .try_update_value(|est| {
                est.record_fetch_success(
                    finish.rtt_ms,
                    finish.added_blocks,
                    finish.has_more_before,
                    post_viewport,
                    now_ms,
                )
            })
            .unwrap_or(PrefetchDecision::Idle);
        if let PrefetchDecision::Fetch { limit } = next {
            self.start_older_blocks_fetch(finish.scroll_ref, limit);
        }
    }

    fn build_older_blocks_pane_props(&self, scroll_ref: NodeRef<Div>) -> OlderBlocksPaneProps {
        let ctx = *self;
        let reset = self.build_older_blocks_reset();
        OlderBlocksPaneProps {
            loading: self.loading_older_blocks,
            error: self.older_blocks_error,
            on_load_manual: Callback::new(move |()| {
                ctx.load_older_blocks_manual(scroll_ref);
            }),
            on_scroll: Callback::new(move |()| {
                ctx.handle_thread_scroll(scroll_ref);
            }),
            on_resize: Callback::new(move |()| {
                ctx.handle_thread_resize(scroll_ref);
            }),
            on_wheel_delta_y: Callback::new(move |delta_y| {
                ctx.handle_thread_wheel(scroll_ref, delta_y);
            }),
            on_reset_motion: Callback::new(move |()| {
                ctx.update_prefetch_estimator(ScrollPrefetchEstimator::reset_motion);
            }),
            on_seed_restored_viewport: Callback::new(move |()| {
                ctx.handle_seed_restored_viewport(scroll_ref);
            }),
            on_thread_switch: Callback::new(move |()| {
                reset.reset();
            }),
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
            url_state: self.url_state,
            set_url_state: self.set_url_state,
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
    url_state: ReadSignal<UrlState>,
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
    view! {
        <ChatSessionView
            surface=ChatSurfaceProps::Manager(ManagerOnlyProps {
                url_state,
                projects,
                schedules_rev,
                on_select_project,
                on_register_project,
                on_edit_project,
            })
            active_project=active_project
            ledger_rev=ledger_rev
            catalog_rev=catalog_rev
            set_url_state=set_url_state
            show_toast=show_toast
            voice_model=voice_model
        />
    }
}

#[component]
pub fn CodingSessionChatView(
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
    session_props: CodingSessionViewProps,
) -> impl IntoView {
    view! {
        <ChatSessionView
            surface=ChatSurfaceProps::CodingSession(session_props)
            active_project=active_project
            ledger_rev=ledger_rev
            catalog_rev=catalog_rev
            set_url_state=set_url_state
            show_toast=show_toast
            voice_model=voice_model
        />
    }
}

#[component]
pub fn ScratchSessionChatView(
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
    scratch_props: ScratchSessionViewProps,
) -> impl IntoView {
    let empty_project = Memo::new(|_| None);
    view! {
        <ChatSessionView
            surface=ChatSurfaceProps::ScratchSession(scratch_props)
            active_project=empty_project
            ledger_rev=ledger_rev
            catalog_rev=catalog_rev
            set_url_state=set_url_state
            show_toast=show_toast
            voice_model=voice_model
        />
    }
}

#[component]
fn ChatSessionView(
    surface: ChatSurfaceProps,
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
) -> impl IntoView {
    let role = surface.role();
    let url_state = surface.url_state();
    let manager_props = surface.manager_props();
    let scratch_props = surface.scratch_props();
    let (ctx, dictation) = ActionCtx::init(ActionCtxInit {
        role,
        url_state,
        session_props: surface.session_props(),
        active_project,
        ledger_rev,
        catalog_rev,
        set_url_state,
        voice_model,
        show_toast,
    });
    if let Some(scratch_view) = scratch_props {
        let sync_active_scratch = Effect::new(move |_| {
            let active = ctx
                .thread
                .active_conversation
                .with(|conv| conv.as_ref().and_then(|c| c.scratch.clone()));
            scratch_view.on_active_scratch_change.run(active);
        });
        on_cleanup(move || {
            sync_active_scratch.stop();
            scratch_view.on_active_scratch_change.run(None);
        });
    }
    let composer_actions = ctx.build_composer_actions(dictation);
    let spine_callbacks = ctx.build_spine_callbacks();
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
        let scope = ctx.thread.scope.get()?;
        let cid = active_conv_id.get()?;
        ctx.recovering_targets
            .with(|pending| pending.get(&(scope, cid)).copied())
    });
    let subagent_drawer_ctx = SubagentDrawerCtx {
        role,
        inspected_id: ctx.inspected_subagent_id,
        detail: ctx.inspected_subagent_detail,
        project_id: ctx.thread.project_id,
        project_root: ctx.project_root,
        worktree_id: ctx.worktree_id,
        conversation_id: active_conv_id,
        subagents: ctx.thread.subagents,
        ledger_rev,
        local_refresh: ctx.local_refresh,
        stopping_ids: ctx.stopping_subagent_ids,
        on_stop: on_stop_subagent,
        on_open_task: spine_callbacks.open_task,
        show_toast: ctx.show_toast,
    };
    let is_turn_running = Memo::new(move |_| ctx.thread.activity.get().turn_running);
    let has_active_work = Memo::new(move |_| ctx.thread.activity.get().is_active());
    let initial_activity = url_state.with_untracked(|state| state.overlays.activity.clone());
    let activity_tray_state = RwSignal::new(ActivityTrayState {
        open_concern: initial_activity.open_concern,
    });
    let inspected_bg_id = RwSignal::new(initial_activity.background_id);
    sync_signal_with_url(
        activity_tray_state,
        url_state,
        set_url_state,
        |state| ActivityTrayState {
            open_concern: state.overlays.activity.open_concern,
        },
        |state, next| state.overlays.activity.open_concern = next.open_concern,
    );
    sync_signal_with_url(
        inspected_bg_id,
        url_state,
        set_url_state,
        |state| state.overlays.activity.background_id.clone(),
        |state, next| state.overlays.activity.background_id = next,
    );
    let load_state = ctx.load_controller.state_signal();
    let snapshot_loaded = Memo::new(move |_| {
        let scope = ctx.thread.scope.get();
        let target = ctx.thread_target.get();
        let epoch = ctx.thread_epoch.get();
        !ctx.thread.is_loading_active_chat.get()
            && ctx.snapshot.with(|snap| {
                load_state.with(|state| {
                    snapshot_for_active_target(scope.as_ref(), target, epoch, snap.as_ref(), state)
                        .is_some()
                })
            })
    });
    let activity_tray_open =
        Memo::new(move |_| activity_tray_state.with(|state| state.open_concern.is_some()));
    let activity_higher_layer_open = Memo::new(move |_| {
        ctx.inspected_subagent_id.with(Option::is_some)
            || ctx.composer.open_popover.get() != ComposerPopover::None
            || ctx.schedules_menu_open.get()
            || ctx.worktree_menu_open.get()
            || ctx.branch_picker_open.get()
            || ctx.stop_vm_confirm_open.get()
    });
    let activity_ctx = ActivityViewerCtx {
        project_id: ctx.thread.project_id,
        conversation_id: active_conv_id,
        snapshot_loaded,
        subagents: ctx.thread.subagents,
        blocks: ctx.thread.blocks,
        streaming_tails: ctx.thread.streaming_tails,
        has_active_work,
        stopping_subagent_ids: ctx.stopping_subagent_ids,
        tray_state: activity_tray_state,
        inspected_bg_id,
        higher_layer_open: activity_higher_layer_open,
        on_inspect_subagent,
        on_stop_subagent,
    };
    let busy_queued_blocks = RwSignal::new(HashSet::<i64>::new());
    let on_withdraw_queued = build_queued_action_callback(
        QueuedAction::Withdraw,
        role,
        ctx.thread,
        busy_queued_blocks,
        ctx.set_local_refresh,
        ctx.show_toast,
    );
    let on_steer_queued = build_queued_action_callback(
        QueuedAction::Steer,
        role,
        ctx.thread,
        busy_queued_blocks,
        ctx.set_local_refresh,
        ctx.show_toast,
    );
    let railbar_ctx = ctx.build_railbar_ctx(
        dictation,
        manager_props.map(|props| props.schedules_rev),
        activity_tray_open,
    );
    let owning_vm_ctx = ctx.build_owning_vm_ctx();
    let railbar_state = RailbarState::new(railbar_ctx);
    let transfer_modal_ctx = manager_props.map(|props| {
        ctx.build_transfer_modal_ctx(
            props.projects,
            dictation,
            props.on_register_project,
            props.on_select_project,
        )
    });
    let on_edit_project = manager_props.map(|props| props.on_edit_project);
    let on_retry_load = Callback::new(move |()| {
        if !ctx.retry_load_seq.is_disposed() {
            ctx.retry_load_seq.update(|seq| *seq = seq.wrapping_add(1));
        }
    });
    let scroll_ref = NodeRef::<Div>::new();
    let older_blocks_props = ctx.build_older_blocks_pane_props(scroll_ref);

    let stage_cls = move || manager_stage_class(railbar_state.collapsed.get());

    view! {
        <div
            class=stage_cls
            on:click=move |_| {
                ctx.worktree_menu_open.set(false);
                ctx.branch_picker_open.set(false);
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
                role=role
                scroll_ref=scroll_ref
                active_project=active_project
                thread=ctx.thread
                thread_epoch=ctx.thread_epoch
                project_root=ctx.project_root
                worktree_id=ctx.worktree_id
                at_bottom_follow=ctx.at_bottom_follow
                sent_message_reveal=ctx.sent_message_reveal
                direct_scroll_seq=ctx.direct_scroll_seq
                quotes=ctx.composer.quotes
                quote_popover=ctx.quote_popover
                spine_ui=ctx.spine_ui
                spine_callbacks=spine_callbacks
                recovering_mode=recovering_mode
                subagent_spine_ctx=subagent_spine_ctx
                older_blocks=older_blocks_props
                on_retry=on_retry_load
                on_edit_project=on_edit_project
            />
            <div class="flex-[0_1_auto] min-h-0 flex flex-col px-6 max-md:px-3 pt-2 pb-4 max-md:pb-3 relative z-[30]">
                <div class="w-[min(780px,100%)] mx-auto flex-[0_1_auto] min-h-0 flex flex-col gap-2">
                    <ActivityViewer ctx=activity_ctx />
                    <Show when=move || !ctx.thread.queued_messages.with(Vec::is_empty)>
                        <WaitingQueueStrip
                            messages=ctx.thread.queued_messages
                            parked_by_stop=ctx.thread.queued_parked_by_stop
                            turn_running=is_turn_running
                            turn_starting=Memo::new(move |_| {
                                ctx.thread
                                    .run_status
                                    .with(|status| is_turn_starting(status.as_ref()))
                            })
                            busy_block_ids=busy_queued_blocks
                            on_steer=on_steer_queued
                            on_withdraw=on_withdraw_queued
                        />
                    </Show>
                    <div class="flex-none">
                        <ManagerComposer
                            role=role
                            signals=StoredValue::new(ctx.composer)
                            updating_worktree=ctx.updating_worktree
                            actions=composer_actions
                        />
                    </div>
                </div>
            </div>
            {transfer_modal_ctx.map(|modal_ctx| {
                view! { <ConversationTransferModal ctx=modal_ctx /> }
            })}
            {role.supports_subagents().then(|| {
                view! { <SubagentInspectDrawer ctx=subagent_drawer_ctx /> }
            })}
        </div>
    }
}

fn derive_project_counter_active(
    project_id: Memo<String>,
    counts: RwSignal<HashMap<String, usize>>,
) -> Memo<bool> {
    Memo::new(move |_| {
        let current_project = project_id.get();
        counts.with(|pending| pending.get(&current_project).copied().unwrap_or(0) > 0)
    })
}

fn begin_worktree_update(counts: RwSignal<HashMap<String, usize>>, pid: &str) {
    counts.update(|pending| {
        let entry = pending.entry(pid.to_owned()).or_insert(0);
        *entry = entry.saturating_add(1);
    });
}

fn end_worktree_update(counts: RwSignal<HashMap<String, usize>>, pid: &str) {
    if counts.is_disposed() {
        return;
    }
    counts.maybe_update(|pending| {
        let Some(count) = pending.get_mut(pid) else {
            return false;
        };
        if *count <= 1 {
            pending.remove(pid).is_some()
        } else {
            *count -= 1;
            true
        }
    });
}

fn derive_worktree_and_root(
    role: ChatSurfaceRole,
    base_project_root: Memo<String>,
    active_conversation: Memo<Option<ManagerConversationDto>>,
    session_props: Option<CodingSessionViewProps>,
) -> (Memo<Option<String>>, Memo<String>) {
    let worktree_id = derive_session_worktree_id(role, active_conversation);
    if role == ChatSurfaceRole::ScratchSession {
        let scratch_root = Memo::new(move |_| {
            active_conversation.with(|conv| {
                conv.as_ref()
                    .and_then(|item| item.scratch.as_ref())
                    .map_or_else(String::new, |scratch| scratch.path.clone())
            })
        });
        return (worktree_id, scratch_root);
    }
    let project_root = derive_effective_project_root(base_project_root, worktree_id, session_props);
    (worktree_id, project_root)
}

fn derive_sending_signals(
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    sending_targets: RwSignal<HashMap<(ChatScope, ThreadTarget), MessageDeliveryMode>>,
) -> (Memo<bool>, Memo<Option<MessageDeliveryMode>>) {
    let sending_mode = Memo::new(move |_| {
        let current_scope = scope.get()?;
        let current_target = thread_target.get();
        sending_targets.with(|pending| pending.get(&(current_scope, current_target)).copied())
    });
    let sending = Memo::new(move |_| sending_mode.get().is_some());
    (sending, sending_mode)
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

fn load_scope_target(role: ChatSurfaceRole, scope: &ChatScope) -> PersistedManagerTarget {
    match scope {
        ChatScope::Project(pid) => load_project_ui_state(pid).chat_target(role),
        ChatScope::Scratch => ScratchUiState::load().target(),
    }
}

fn load_scope_selection(
    role: ChatSurfaceRole,
    scope: &ChatScope,
) -> Option<ManagerConversationSettingsDto> {
    match scope {
        ChatScope::Project(pid) => load_project_ui_state(pid).chat_selection(role).cloned(),
        ChatScope::Scratch => ScratchUiState::load().selection().cloned(),
    }
}

fn remember_scope_selection(
    role: ChatSurfaceRole,
    scope: &ChatScope,
    harness: &HarnessId,
    model: &str,
    reasoning_effort: ReasoningEffortLevel,
) {
    let selection = ManagerConversationSettingsDto {
        harness: harness.clone(),
        model: model.to_owned(),
        reasoning_effort,
    };
    match scope {
        ChatScope::Project(pid) => {
            if pid.is_empty() {
                return;
            }
            ProjectUiState::update(pid, |state| {
                state.set_chat_selection(role, selection);
            });
        }
        ChatScope::Scratch => {
            ScratchUiState::update(|state| state.set_selection(selection));
        }
    }
}

fn set_scope_conversation_id(
    role: ChatSurfaceRole,
    scope: &ChatScope,
    conversation_id: Option<i64>,
) {
    match scope {
        ChatScope::Project(pid) => {
            if pid.is_empty() {
                return;
            }
            ProjectUiState::update(pid, |state| {
                state.set_chat_conversation_id(role, conversation_id);
            });
        }
        ChatScope::Scratch => {
            ScratchUiState::update(|state| state.set_conversation_id(conversation_id));
        }
    }
}

fn clear_scope_conversation_id_if_matches(
    role: ChatSurfaceRole,
    scope: &ChatScope,
    conversation_id: i64,
) {
    match scope {
        ChatScope::Project(pid) => {
            if pid.is_empty() {
                return;
            }
            ProjectUiState::update(pid, |state| {
                if state.chat_conversation_id(role) == Some(conversation_id) {
                    state.set_chat_conversation_id(role, None);
                }
            });
        }
        ChatScope::Scratch => {
            ScratchUiState::update(|state| {
                if state.target() == PersistedManagerTarget::Selected(conversation_id) {
                    state.set_conversation_id(None);
                }
            });
        }
    }
}

fn set_scope_new_chat(role: ChatSurfaceRole, scope: &ChatScope) {
    match scope {
        ChatScope::Project(pid) => {
            if pid.is_empty() {
                return;
            }
            ProjectUiState::update(pid, |state| state.set_chat_new_chat(role));
        }
        ChatScope::Scratch => {
            ScratchUiState::update(ScratchUiState::set_new_chat);
        }
    }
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
            prefs: SharedManagerModelPrefs::use_or_load(),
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
    role: ChatSurfaceRole,
    loaded: ManagerCatalogResponse,
    scope: Memo<Option<ChatScope>>,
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
    let stored = scope
        .try_get_untracked()
        .flatten()
        .and_then(|active_scope| load_scope_selection(role, &active_scope));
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

fn derive_session_worktree_id(
    role: ChatSurfaceRole,
    active_conversation: Memo<Option<ManagerConversationDto>>,
) -> Memo<Option<String>> {
    Memo::new(move |_| {
        (role == ChatSurfaceRole::CodingSession)
            .then(|| {
                active_conversation
                    .with(|conv| conv.as_ref().and_then(|item| item.worktree_id.clone()))
            })
            .flatten()
    })
}

fn worktree_reconciliation_request(
    choice: &WorktreeChoice,
    created_worktree_id: Option<&str>,
) -> Option<UpdateSessionWorktreeRequest> {
    match choice {
        WorktreeChoice::Default => None,
        WorktreeChoice::Existing(wt_id) => {
            (created_worktree_id != Some(wt_id.as_str())).then(|| UpdateSessionWorktreeRequest {
                worktree_id: Some(wt_id.clone()),
                branch: None,
                create_worktree: false,
            })
        }
        WorktreeChoice::CreateNew { branch } => Some(UpdateSessionWorktreeRequest {
            worktree_id: None,
            branch: branch.clone(),
            create_worktree: true,
        }),
    }
}

fn spawn_session_worktree_update(
    ctx: &ActionCtx,
    on_worktrees_changed: Callback<()>,
    pid: String,
    conv_id: i64,
    req: UpdateSessionWorktreeRequest,
) {
    let ctx = *ctx;
    begin_worktree_update(ctx.updating_worktree_projects, &pid);
    spawn_local(async move {
        let outcome = api::update_session_worktree(&pid, conv_id, &req).await;
        end_worktree_update(ctx.updating_worktree_projects, &pid);
        let same_project =
            ctx.thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
        match outcome {
            Ok(_) => {
                on_worktrees_changed.run(());
                if same_project && !ctx.set_local_refresh.is_disposed() {
                    ctx.set_local_refresh
                        .update(|rev| *rev = rev.wrapping_add(1));
                }
            }
            Err(err) => {
                if same_project {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        }
    });
}

fn spawn_new_chat_worktree_create(
    ctx: &ActionCtx,
    on_worktrees_changed: Callback<()>,
    pid: String,
    branch: Option<String>,
) {
    let ctx = *ctx;
    let origin_epoch = ctx.thread_epoch.get_untracked();
    begin_worktree_update(ctx.updating_worktree_projects, &pid);
    spawn_local(async move {
        let outcome =
            api::create_project_worktree(&pid, &CreateWorktreeRequest { name: None, branch }).await;
        end_worktree_update(ctx.updating_worktree_projects, &pid);
        let same_project =
            ctx.thread.project_id.try_get_untracked().as_deref() == Some(pid.as_str());
        match outcome {
            Ok(created) => {
                let label = worktree_branch_label(&created).to_owned();
                on_worktrees_changed.run(());
                if same_project {
                    let same_epoch = ctx.thread_epoch.try_get_untracked() == Some(origin_epoch);
                    let active_conv = ctx.thread.active_conversation.try_get_untracked().flatten();
                    if same_epoch && active_conv.is_none() {
                        if !ctx.pending_worktree.is_disposed() {
                            ctx.pending_worktree
                                .set(WorktreeChoice::Existing(created.id));
                        }
                    } else if let Some(conv) = active_conv {
                        let was_origin_materialized = ctx
                            .materialized_from_epoch
                            .try_with_value(|slot| {
                                slot.as_ref().is_some_and(|(mat_pid, mat_epoch, mat_id)| {
                                    mat_pid == &pid
                                        && *mat_epoch == origin_epoch
                                        && *mat_id == conv.id
                                })
                            })
                            .unwrap_or(false);
                        if was_origin_materialized
                            && !ctx
                                .thread
                                .activity
                                .try_get_untracked()
                                .is_some_and(ComposerActivity::is_active)
                        {
                            spawn_session_worktree_update(
                                &ctx,
                                on_worktrees_changed,
                                pid,
                                conv.id,
                                UpdateSessionWorktreeRequest {
                                    worktree_id: Some(created.id),
                                    branch: None,
                                    create_worktree: false,
                                },
                            );
                        }
                    }
                    ctx.show_toast
                        .run((format!("Created worktree {label}"), false));
                }
            }
            Err(err) => {
                if same_project {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        }
    });
}

fn setup_catalog_loader(ctx: &ActionCtx, catalog_rev: ReadSignal<u64>) {
    let role = ctx.role;
    let scope = ctx.thread.scope;
    let set_catalog = ctx.set_catalog;
    let set_catalog_load_seq = ctx.set_catalog_load_seq;
    let model_state = ctx.model;
    let consent = ctx.consent;
    let show_toast = ctx.show_toast;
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
                        role,
                        loaded,
                        scope,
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

fn setup_pending_harness_selection(ctx: &ActionCtx) {
    let ctx = *ctx;
    let catalog = ctx.composer.catalog;
    let catalog_load_seq = ctx.catalog_load_seq;
    let model = ctx.model;
    let consent = ctx.consent;
    let select_unlocked = Effect::new(move |prev: Option<Option<(HarnessId, u64)>>| {
        let target = model.pending_select_harness.get()?;
        let seq = catalog_load_seq.get();
        let baseline_seq = match prev.flatten() {
            Some((prev_target, baseline)) if prev_target == target => baseline,
            _ => seq,
        };
        if consent.is_some_and(|c| c.is_loaded() && !c.is_allowed(&target)) {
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
            if let Some(active_scope) = ctx.thread.scope.get_untracked() {
                remember_scope_selection(
                    ctx.role,
                    &active_scope,
                    &picked.harness,
                    &picked.id,
                    next_effort,
                );
            }
            persist_conversation_settings(&ctx, picked.harness, picked.id, next_effort);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentThreadTargetChange {
    Keep,
    PinLoadedLatest,
    Switch,
}

fn plan_sent_thread_target_change(
    current: ThreadTarget,
    active_conversation_id: Option<i64>,
    sent_conversation_id: i64,
) -> SentThreadTargetChange {
    if active_conversation_id != Some(sent_conversation_id) {
        return SentThreadTargetChange::Switch;
    }
    match current {
        ThreadTarget::Selected(_) => SentThreadTargetChange::Keep,
        ThreadTarget::Latest => SentThreadTargetChange::PinLoadedLatest,
        ThreadTarget::NewChat => SentThreadTargetChange::Switch,
    }
}

fn show_sent_conversation(
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    active_conversation_id: Option<i64>,
    sent_conversation_id: i64,
) -> bool {
    let Some(current) = thread_target.try_get_untracked() else {
        return false;
    };
    let sent_target = ThreadTarget::Selected(sent_conversation_id);
    match plan_sent_thread_target_change(current, active_conversation_id, sent_conversation_id) {
        SentThreadTargetChange::Keep => true,
        SentThreadTargetChange::PinLoadedLatest => thread_target.try_set(sent_target).is_none(),
        SentThreadTargetChange::Switch => {
            try_switch_thread_target(thread_target, thread_epoch, sent_target)
        }
    }
}

fn enter_new_chat(ctx: &ActionCtx, scope: Option<&ChatScope>, worktree: WorktreeChoice) {
    if let Some(active_scope) = scope {
        set_scope_new_chat(ctx.role, active_scope);
        if let Some(attempt) = ctx.materializer.detach_for_new_chat(ctx.role, active_scope) {
            let new_key = ChatDraftKey::new(ctx.role, active_scope.project_id(), None);
            ctx.composer.draft_sync.clear_now(true);
            ctx.composer.draft_text.set(String::new());
            ctx.composer.quotes.set(Vec::new());
            let parked = ctx
                .composer
                .attachments
                .park_bucket_for_materialization(&new_key, attempt);
            ctx.materializer
                .record_detached_attachments(attempt, parked);
        }
    }
    ctx.pending_worktree.set(worktree);
    ctx.composer.command_error.set(None);
    ctx.spine_ui.reset();
    switch_thread_target(ctx.thread_target, ctx.thread_epoch, ThreadTarget::NewChat);
    let stored = scope.and_then(|active_scope| load_scope_selection(ctx.role, active_scope));
    let next = ctx.snapshot.with_untracked(|snap| {
        let snapshot_fallback =
            scope.and_then(|active_scope| snapshot_fallback_for_scope(snap.as_ref(), active_scope));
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
}

fn setup_project_reset_and_launch(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    targets: &ResetTargets,
    launch_ctx: Option<HeadlessChatLaunchCtx>,
) {
    let ctx = *ctx;
    let targets = *targets;
    let scope_sig = ctx.thread.scope;
    let reset_and_launch = Effect::new(move |previous: Option<Option<ChatScope>>| {
        let current_scope = scope_sig.get();
        if let Some(lc) = launch_ctx {
            lc.track_pending();
        }
        let scope_changed = previous.as_ref().is_some_and(|prev| *prev != current_scope);
        let pending_launch = current_scope
            .as_ref()
            .and_then(ChatScope::project_id)
            .and_then(|pid| launch_ctx.and_then(|lc| lc.take_for_project(pid)));

        if scope_changed {
            dictation.cancel();
            targets.set_snapshot.set(None);
            targets.load_controller.reset_for_project_switch();
            targets.older_blocks_reset.reset();
            targets.set_stopping.set(false);
            targets.awaiting_run_snapshot.maybe_update(|pending| {
                let had_entries = !pending.is_empty();
                pending.clear();
                had_entries
            });
            targets
                .attachments
                .reset_for_project_switch(current_scope.as_ref());
            targets.open_popover.set(ComposerPopover::None);
            targets.command_error.set(None);
            targets.schedules_menu_open.set(false);
            targets.worktree_menu_open.set(false);
            targets.branch_picker_open.set(false);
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
            targets.at_bottom_follow.set(true);
            targets.spine_ui.reset();
            ctx.model.pending_select_harness.set(None);
            if let Some(req) = pending_launch {
                enter_new_chat(&ctx, current_scope.as_ref(), req.worktree);
                request_animation_frame(focus_composer_input);
                return current_scope;
            }
            targets.pending_worktree.set(WorktreeChoice::Default);
            let next_selection = current_scope
                .as_ref()
                .and_then(|active_scope| load_scope_selection(ctx.role, active_scope));
            let next_model = if current_scope.is_none() {
                None
            } else {
                ctx.composer.catalog.with_untracked(|cat| {
                    resolve_new_chat_selection(
                        next_selection.as_ref(),
                        None,
                        cat.as_ref(),
                        consent_allows_untracked(ctx.consent),
                    )
                })
            };
            if !apply_model_selection(ctx.model, next_model) {
                return current_scope;
            }
            let url_target = ctx
                .role
                .syncs_url_conversation_id()
                .then(|| {
                    ctx.url_state
                        .with_untracked(|state| state.chat_route_target(ctx.role))
                })
                .flatten();
            let next_target = match url_target {
                Some(ChatRouteTarget::Selected(cid)) => ThreadTarget::Selected(cid),
                Some(ChatRouteTarget::NewChat) => ThreadTarget::NewChat,
                Some(ChatRouteTarget::Latest) | None => {
                    current_scope
                        .as_ref()
                        .map_or(ThreadTarget::Latest, |active_scope| {
                            ThreadTarget::from_persisted(load_scope_target(ctx.role, active_scope))
                        })
                }
            };
            switch_thread_target(targets.thread_target, targets.thread_epoch, next_target);
            if let Some(active_scope) = current_scope.as_ref() {
                join_in_flight_materialization(&ctx, active_scope);
            }
        } else if let Some(req) = pending_launch {
            enter_new_chat(&ctx, current_scope.as_ref(), req.worktree);
            request_animation_frame(focus_composer_input);
        }
        current_scope
    });
    on_cleanup(move || reset_and_launch.stop());
}

fn resolve_inbound_url_thread_target(
    prev_url: ChatRouteTarget,
    current_url: ChatRouteTarget,
    current_target: ThreadTarget,
    active_conversation_id: Option<i64>,
) -> Option<ThreadTarget> {
    if prev_url == current_url {
        return None;
    }
    match current_url {
        ChatRouteTarget::Selected(cid) => match current_target {
            ThreadTarget::Selected(selected) if selected == cid => None,
            ThreadTarget::Latest if active_conversation_id == Some(cid) => None,
            ThreadTarget::Latest | ThreadTarget::Selected(_) | ThreadTarget::NewChat => {
                Some(ThreadTarget::Selected(cid))
            }
        },
        ChatRouteTarget::NewChat => match current_target {
            ThreadTarget::NewChat => None,
            ThreadTarget::Latest | ThreadTarget::Selected(_) => Some(ThreadTarget::NewChat),
        },
        ChatRouteTarget::Latest => match current_target {
            ThreadTarget::Selected(_) | ThreadTarget::NewChat => Some(ThreadTarget::Latest),
            ThreadTarget::Latest => None,
        },
    }
}

fn url_chat_scope(state: &UrlState, role: ChatSurfaceRole) -> Option<ChatScope> {
    match role {
        ChatSurfaceRole::ScratchSession => state.scratch_chat_target().map(|_| ChatScope::Scratch),
        ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => state
            .project_id()
            .map(|id| ChatScope::Project(id.to_owned())),
    }
}

fn setup_chat_url_sync(
    ctx: &ActionCtx,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
) {
    let ctx = *ctx;
    let role = ctx.role;
    let inbound_sync = Effect::new(
        move |prev: Option<(Option<ChatScope>, Option<ChatRouteTarget>)>| {
            let current = url_state
                .with(|state| (url_chat_scope(state, role), state.chat_route_target(role)));
            if let Some((prev_scope, Some(prev_chat))) = prev
                && let Some(cur_chat) = current.1
                && prev_scope == current.0
                && current.0 == ctx.thread.scope.get_untracked()
            {
                let current_target = ctx.thread_target.get_untracked();
                let active_cid = ctx
                    .thread
                    .active_conversation
                    .with_untracked(|conv| conv.as_ref().map(|item| item.id));
                if let Some(next_target) = resolve_inbound_url_thread_target(
                    prev_chat,
                    cur_chat,
                    current_target,
                    active_cid,
                ) {
                    ctx.composer.command_error.set(None);
                    let next_expanded: HashSet<ExpandKey> = url_state.with_untracked(|state| {
                        state.overlays.expanded_keys.iter().cloned().collect()
                    });
                    ctx.spine_ui.editing.set(None);
                    ctx.spine_ui.fork_menu_block.set(None);
                    ctx.spine_ui.expanded.set(next_expanded);
                    switch_thread_target(ctx.thread_target, ctx.thread_epoch, next_target);
                }
            }
            current
        },
    );
    let outbound_sync = Effect::new(move |_| {
        let Some(active_scope) = ctx.thread.scope.get() else {
            return;
        };
        let target = ctx.thread_target.get();
        let active_cid = ctx
            .thread
            .active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id));
        let desired = match target {
            ThreadTarget::NewChat => ChatRouteTarget::NewChat,
            ThreadTarget::Selected(cid) => ChatRouteTarget::Selected(cid),
            ThreadTarget::Latest => ChatRouteTarget::from_optional_id(active_cid),
        };
        let needs_update = url_state.with_untracked(|state| {
            url_chat_scope(state, role).as_ref() == Some(&active_scope)
                && state
                    .chat_route_target(role)
                    .is_some_and(|current| current != desired)
        });
        if needs_update {
            set_url_state.update(|state| state.set_chat_route_target(role, desired));
        }
    });
    on_cleanup(move || {
        inbound_sync.stop();
        outbound_sync.stop();
    });
}

fn setup_thread_dictation_cancel(
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    dictation: ManagerDictation,
) {
    let cancel_on_switch = Effect::new(move |previous: Option<(ThreadTarget, u64)>| {
        let current = (thread_target.get(), thread_epoch.get());
        if previous.is_some_and(|prev| prev.0 != current.0 && prev.1 != current.1) {
            dictation.cancel();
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
    scope: Memo<Option<ChatScope>>,
    selected_conversation_id: Memo<Option<i64>>,
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    transferring_targets: RwSignal<HashSet<(String, i64)>>,
) -> Memo<bool> {
    Memo::new(move |_| {
        let Some(current_scope) = scope.get() else {
            return false;
        };
        selected_conversation_id.get().is_some_and(|cid| {
            let deleting =
                deleting_targets.with(|pending| pending.contains(&(current_scope.clone(), cid)));
            let transferring = current_scope.project_id().is_some_and(|pid| {
                transferring_targets
                    .with(|pending| pending.iter().any(|(p, c)| p == pid && *c == cid))
            });
            deleting || transferring
        })
    })
}

fn is_conversation_deleting_or_deleted(
    deleting_targets: RwSignal<HashSet<(ChatScope, i64)>>,
    deleted_conversations: RwSignal<HashSet<(ChatScope, i64)>>,
    scope: &ChatScope,
    cid: i64,
) -> bool {
    let is_deleting = deleting_targets
        .try_with_untracked(|pending| pending.iter().any(|(s, c)| s == scope && *c == cid))
        .unwrap_or(false);
    let is_deleted = deleted_conversations
        .try_with_untracked(|deleted| deleted.iter().any(|(s, c)| s == scope && *c == cid))
        .unwrap_or(false);
    is_deleting || is_deleted
}

fn clear_awaiting_snapshot(
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    scope: &ChatScope,
    target: ThreadTarget,
    active_id: Option<i64>,
) {
    if awaiting_run_snapshot.is_disposed() {
        return;
    }
    if target == ThreadTarget::NewChat {
        awaiting_run_snapshot.maybe_update(|pending| {
            let before = pending.len();
            pending.retain(|(pending_scope, _)| pending_scope != scope);
            pending.len() != before
        });
        return;
    }
    let conv_id = active_id.or(match target {
        ThreadTarget::Selected(id) => Some(id),
        ThreadTarget::Latest | ThreadTarget::NewChat => None,
    });
    if let Some(conv_id) = conv_id {
        awaiting_run_snapshot.maybe_update(|pending| pending.remove(&(scope.clone(), conv_id)));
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
    context: &ConversationLoadContext,
    mut resp: ManagerConversationResponse,
    ctx: ConversationLoaderCtx,
) -> bool {
    let scope = &context.scope;
    let target = context.target;
    let deleted_ids: Vec<i64> = ctx
        .deleted_conversations
        .try_with_untracked(|deleted| {
            deleted
                .iter()
                .filter_map(|(deleted_scope, cid)| (deleted_scope == scope).then_some(*cid))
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
        set_scope_conversation_id(ctx.role, scope, active_id);
    }
    let Some(current_effort) = ctx.model_state.effort.try_get_untracked() else {
        return false;
    };
    let stored = load_scope_selection(ctx.role, scope);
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
            remember_scope_selection(
                ctx.role,
                scope,
                &next.harness,
                &next.model,
                next.reasoning_effort,
            );
        }
        if !apply_model_selection(ctx.model_state, Some(next)) {
            return false;
        }
    } else if plan.clear_selection && !apply_model_selection(ctx.model_state, None) {
        return false;
    }
    if ctx.set_snapshot.is_disposed() {
        return false;
    }
    ctx.set_snapshot.set(Some(resp));
    ctx.controller.record_snapshot_loaded(context.clone());
    clear_awaiting_snapshot(ctx.awaiting_run_snapshot, scope, target, active_id);
    true
}

struct FetchInFlightGuard {
    controller: ConversationLoadController,
    generation: u64,
    context: ConversationLoadContext,
}

impl Drop for FetchInFlightGuard {
    fn drop(&mut self) {
        if self
            .controller
            .finish_if_generation(self.generation, &self.context)
        {
            web_sys::console::debug_1(&JsValue::from_str("settled aborted conversation fetch"));
        }
    }
}

struct OlderBlocksPrependFinish {
    scroll_ref: NodeRef<Div>,
    scope: ChatScope,
    generation: u64,
    added_blocks: usize,
    has_more_before: bool,
    rtt_ms: f64,
}

#[derive(Clone, Copy)]
struct OlderBlocksPaneProps {
    loading: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    on_load_manual: Callback<()>,
    on_scroll: Callback<()>,
    on_resize: Callback<()>,
    on_wheel_delta_y: Callback<f64>,
    on_reset_motion: Callback<()>,
    on_seed_restored_viewport: Callback<()>,
    on_thread_switch: Callback<()>,
}

#[derive(Clone, Copy)]
struct OlderBlocksReset {
    loading_older_blocks: RwSignal<bool>,
    older_blocks_error: RwSignal<Option<String>>,
    older_blocks_generation: StoredValue<u64>,
    prefetch_estimator: StoredValue<ScrollPrefetchEstimator>,
}

impl OlderBlocksReset {
    fn reset(self) {
        if !self.older_blocks_generation.is_disposed() {
            self.older_blocks_generation
                .update_value(|slot| *slot = slot.wrapping_add(1));
        }
        self.loading_older_blocks.set(false);
        self.older_blocks_error.set(None);
        if !self.prefetch_estimator.is_disposed() {
            self.prefetch_estimator
                .update_value(ScrollPrefetchEstimator::reset_for_thread);
        }
    }
}

#[derive(Clone, Copy)]
struct ConversationLoaderCtx {
    role: ChatSurfaceRole,
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    set_snapshot: WriteSignal<Option<ManagerConversationResponse>>,
    controller: ConversationLoadController,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
    deleted_conversations: RwSignal<HashSet<(ChatScope, i64)>>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    consent: Option<HarnessConsentCtx>,
    model_state: ManagerModelState,
    show_toast: Callback<(String, bool)>,
    live_tail: LiveTail,
}

fn apply_incremental_tail_update(
    context: &ConversationLoadContext,
    tail: beamshift_contracts::ManagerBlocksTailResponse,
    ctx: ConversationLoaderCtx,
) -> Option<bool> {
    let mut merged = ctx.snapshot.try_with_untracked(Clone::clone).flatten()?;
    if !merge_incremental_tail_into_snapshot(&mut merged, tail) {
        return None;
    }
    Some(apply_conversation_snapshot(context, merged, ctx))
}

enum ConversationFetchStep {
    AppliedTail,
    Aborted,
    FullSnapshot(Box<ManagerConversationResponse>),
    Error(ClientApiError),
}

fn full_fetch_step(
    result: Result<ManagerConversationResponse, ClientApiError>,
) -> ConversationFetchStep {
    match result {
        Ok(resp) => ConversationFetchStep::FullSnapshot(Box::new(resp)),
        Err(err) => ConversationFetchStep::Error(err),
    }
}

async fn fetch_conversation_or_tail_step(
    ctx: ConversationLoaderCtx,
    context: &ConversationLoadContext,
    generation: u64,
    requested_id: Option<i64>,
    foreground: bool,
) -> ConversationFetchStep {
    let incremental_target = ctx
        .snapshot
        .try_with_untracked(|snap| {
            ctx.controller.state_signal().with_untracked(|state| {
                resolve_incremental_tail_target(context, foreground, snap.as_ref(), state)
            })
        })
        .flatten();
    let Some(target) = incremental_target else {
        return full_fetch_step(
            api::fetch_conversation(ctx.role, context.scope.project_id(), requested_id).await,
        );
    };
    let live_tails_at_start = ctx.live_tail.applied_count();
    match api::fetch_conversation_tail(
        ctx.role,
        context.scope.project_id(),
        target.conversation_id,
        target.after_block_id,
    )
    .await
    {
        Ok(tail) => {
            if !ctx.controller.is_current_generation(generation)
                || ctx.scope.try_get_untracked().flatten().as_ref() != Some(&context.scope)
            {
                return ConversationFetchStep::Aborted;
            }
            if ctx.live_tail.applied_count() != live_tails_at_start {
                return ConversationFetchStep::AppliedTail;
            }
            if tail_requires_full_reload(context, target.conversation_id, &tail) {
                return full_fetch_step(
                    api::fetch_conversation(ctx.role, context.scope.project_id(), requested_id)
                        .await,
                );
            }
            match apply_incremental_tail_update(context, tail, ctx) {
                Some(true) => ConversationFetchStep::AppliedTail,
                Some(false) => ConversationFetchStep::Aborted,
                None => full_fetch_step(
                    api::fetch_conversation(ctx.role, context.scope.project_id(), requested_id)
                        .await,
                ),
            }
        }
        Err(ClientApiError::Server { status: 404, .. }) if requested_id.is_none() => {
            full_fetch_step(
                api::fetch_conversation(ctx.role, context.scope.project_id(), None).await,
            )
        }
        Err(err) => ConversationFetchStep::Error(err),
    }
}

fn handle_conversation_fetch_error(
    ctx: ConversationLoaderCtx,
    context: &ConversationLoadContext,
    generation: u64,
    requested_id: Option<i64>,
    err: &ClientApiError,
) {
    clear_awaiting_snapshot(
        ctx.awaiting_run_snapshot,
        &context.scope,
        context.target,
        requested_id,
    );
    let message = err.to_string();
    ctx.controller
        .record_fetch_error(generation, context.clone(), message.clone());
    let has_matching_snapshot = ctx
        .snapshot
        .try_with_untracked(|snap| {
            ctx.controller.state_signal().with_untracked(|state| {
                snapshot_for_scope(Some(&context.scope), snap.as_ref(), state).is_some()
                    && (context.target == ThreadTarget::NewChat
                        || snapshot_for_active_target(
                            Some(&context.scope),
                            context.target,
                            context.epoch,
                            snap.as_ref(),
                            state,
                        )
                        .is_some())
            })
        })
        .unwrap_or(false);
    if has_matching_snapshot && !ctx.set_snapshot.is_disposed() {
        ctx.show_toast.run((message, true));
    }
}

fn spawn_conversation_fetch_loop(
    ctx: ConversationLoaderCtx,
    older_blocks_reset: OlderBlocksReset,
    context: ConversationLoadContext,
    generation: u64,
    initial_foreground: bool,
) {
    let requested_id = match context.target {
        ThreadTarget::Selected(id) => Some(id),
        ThreadTarget::Latest | ThreadTarget::NewChat => None,
    };
    spawn_local(async move {
        let in_flight_guard = FetchInFlightGuard {
            controller: ctx.controller,
            generation,
            context: context.clone(),
        };
        let mut foreground = initial_foreground;
        loop {
            let step = fetch_conversation_or_tail_step(
                ctx,
                &context,
                generation,
                requested_id,
                foreground,
            )
            .await;
            foreground = false;

            match step {
                ConversationFetchStep::AppliedTail => {
                    ctx.live_tail.restart_if_inactive(ctx.snapshot);
                    if !ctx.controller.take_dirty_or_finish(generation, &context) {
                        break;
                    }
                    continue;
                }
                ConversationFetchStep::Aborted => break,
                ConversationFetchStep::FullSnapshot(resp) => {
                    if !ctx.controller.is_current_generation(generation)
                        || ctx.scope.try_get_untracked().flatten().as_ref() != Some(&context.scope)
                    {
                        break;
                    }
                    older_blocks_reset.reset();
                    if !apply_conversation_snapshot(&context, *resp, ctx) {
                        break;
                    }
                    ctx.live_tail.restart(ctx.snapshot);
                }
                ConversationFetchStep::Error(ClientApiError::Server { status: 404, .. })
                    if requested_id.is_some() =>
                {
                    if !ctx.controller.is_current_generation(generation)
                        || ctx.scope.try_get_untracked().flatten().as_ref() != Some(&context.scope)
                    {
                        break;
                    }
                    clear_awaiting_snapshot(
                        ctx.awaiting_run_snapshot,
                        &context.scope,
                        context.target,
                        requested_id,
                    );
                    set_scope_conversation_id(ctx.role, &context.scope, None);
                    if ctx.controller.finish_if_generation(generation, &context) {
                        switch_thread_target(
                            ctx.thread_target,
                            ctx.thread_epoch,
                            ThreadTarget::Latest,
                        );
                    }
                    break;
                }
                ConversationFetchStep::Error(err) => {
                    if !ctx.controller.is_current_generation(generation)
                        || ctx.scope.try_get_untracked().flatten().as_ref() != Some(&context.scope)
                    {
                        break;
                    }
                    handle_conversation_fetch_error(ctx, &context, generation, requested_id, &err);
                }
            }
            if !ctx.controller.take_dirty_or_finish(generation, &context) {
                break;
            }
        }
        drop(in_flight_guard);
    });
}

fn setup_conversation_loader(
    loader: ConversationLoaderCtx,
    older_blocks_reset: OlderBlocksReset,
    ledger_rev: ReadSignal<u64>,
    local_refresh: ReadSignal<u64>,
    retry_load_seq: RwSignal<u64>,
) {
    let load_conversation = Effect::new(move |prev: Option<Option<LoaderTrigger>>| {
        let scope = loader.scope.get();
        let retry_seq = retry_load_seq.get();
        let Some(active_scope) = scope else {
            loader.controller.reset_for_empty_project();
            older_blocks_reset.reset();
            loader.set_snapshot.set(None);
            loader.awaiting_run_snapshot.maybe_update(|pending| {
                let had_entries = !pending.is_empty();
                pending.clear();
                had_entries
            });
            return None;
        };
        let target = loader.thread_target.get();
        let epoch = loader.thread_epoch.get();
        ledger_rev.track();
        let trigger = LoaderTrigger {
            context: ConversationLoadContext::new(active_scope, target, epoch),
            retry_seq,
            local_refresh: local_refresh.get(),
        };

        let prev_trigger = prev.flatten();
        if prev_trigger.as_ref() == Some(&trigger) && loader.live_tail.is_live() {
            return Some(trigger);
        }
        let current_context = trigger.context.clone();
        let context_changed = prev_trigger
            .as_ref()
            .is_none_or(|seen| seen.context != current_context);
        let retry_changed = prev_trigger
            .as_ref()
            .is_some_and(|seen| seen.retry_seq != retry_seq);
        let pins_latest = prev_trigger.as_ref().is_some_and(|seen| {
            let loaded_id = loader
                .snapshot
                .with_untracked(|snap| snap.as_ref()?.active_conversation.as_ref().map(|c| c.id));
            current_context.pins_loaded_latest(&seen.context, loaded_id)
        });
        let start = if retry_changed || (context_changed && !pins_latest) {
            ConversationFetchStart::Foreground
        } else if pins_latest {
            ConversationFetchStart::PinnedLatest
        } else {
            ConversationFetchStart::Background
        };
        if context_changed && !pins_latest {
            older_blocks_reset.reset();
        }
        if let Some(generation) = loader
            .controller
            .begin_fetch(current_context.clone(), start)
        {
            spawn_conversation_fetch_loop(
                loader,
                older_blocks_reset,
                current_context,
                generation,
                start.is_foreground(),
            );
        }
        Some(trigger)
    });
    on_cleanup(move || load_conversation.stop());
}

fn derive_draft_key(
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    load_state: RwSignal<ConversationLoadState>,
) -> Memo<Option<DraftKey>> {
    Memo::new(move |_| {
        let active_scope = scope.get()?;
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        match target {
            ThreadTarget::NewChat => Some(DraftKey {
                scope: active_scope,
                conversation_id: None,
            }),
            ThreadTarget::Selected(id) => Some(DraftKey {
                scope: active_scope,
                conversation_id: Some(id),
            }),
            ThreadTarget::Latest => snapshot.with(|snap| {
                load_state.with(|state| {
                    let resp = snapshot_for_active_target(
                        Some(&active_scope),
                        target,
                        epoch,
                        snap.as_ref(),
                        state,
                    )?;
                    Some(DraftKey {
                        scope: active_scope.clone(),
                        conversation_id: resp.active_conversation.as_ref().map(|conv| conv.id),
                    })
                })
            }),
        }
    })
}

fn setup_draft_sync(ctx: &ActionCtx) {
    let role = ctx.role;
    let draft_key = ctx.draft_key;
    let draft_text = ctx.composer.draft_text;
    let draft_sync = ctx.composer.draft_sync;
    let quotes = ctx.composer.quotes;
    let attachments = ctx.composer.attachments;
    let deleting_targets = ctx.deleting_targets;
    let deleted_conversations = ctx.deleted_conversations;

    draft_sync.set_on_remote(move |update| {
        let next_text = update
            .as_ref()
            .map_or_else(String::new, |item| item.snapshot.body.clone());
        let next_quotes = update
            .as_ref()
            .map_or_else(Vec::new, |item| dtos_to_quotes(&item.snapshot.quotes));
        if !draft_text.is_disposed() && draft_text.get_untracked() != next_text {
            draft_text.set(next_text);
        }
        if !quotes.is_disposed() && quotes.get_untracked() != next_quotes {
            quotes.set(next_quotes);
        }
        if let Some(key) = draft_key.try_get_untracked().flatten() {
            let chat_key = key.to_chat_key(role);
            let remote_attachments = update.map_or_else(Vec::new, |item| item.attachments);
            attachments.hydrate_chat_server_attachments(
                &chat_key,
                key.scope.project_id(),
                remote_attachments,
            );
        }
    });

    draft_sync.set_on_deferred_dictation(move |next_text| {
        if !draft_text.is_disposed() && draft_text.get_untracked() != next_text {
            draft_text.set(next_text);
        }
    });

    let sync_draft = Effect::new(move |loaded_key: Option<Option<DraftKey>>| {
        let current_key = draft_key.get();
        let prev_key = loaded_key.flatten();
        if current_key != prev_key {
            let materialized_carry = prev_key.as_ref().is_some_and(|prev| {
                prev.conversation_id.is_none()
                    && current_key.as_ref().is_some_and(|curr| {
                        curr.conversation_id.is_some() && curr.scope == prev.scope
                    })
            });
            if !materialized_carry {
                if !draft_text.get_untracked().is_empty() {
                    draft_text.set(String::new());
                }
                if !quotes.with_untracked(Vec::is_empty) {
                    quotes.set(Vec::new());
                }
            }
            attachments.switch_chat_bucket(current_key.as_ref().map(|key| key.to_chat_key(role)));
            if materialized_carry {
                let text = draft_text.get_untracked();
                let current_quotes = quotes.get_untracked();
                let ready_ids = attachments.ready_attachment_ids_untracked();
                if !text.is_empty() || !current_quotes.is_empty() || !ready_ids.is_empty() {
                    draft_sync.apply_local_snapshot(DraftSnapshot {
                        body: text,
                        title: None,
                        attachment_ids: ready_ids,
                        quotes: quotes_to_dtos(&current_quotes),
                    });
                }
            }
            draft_text.track();
            quotes.track();
            attachments.items.track();
            return current_key;
        }
        let text = draft_text.get();
        let current_quotes = quotes.get();
        let ready_ids = attachments.ready_attachment_ids();
        if let Some(key) = &current_key {
            let blocked_by_delete = key.conversation_id.is_some_and(|cid| {
                is_conversation_deleting_or_deleted(
                    deleting_targets,
                    deleted_conversations,
                    &key.scope,
                    cid,
                )
            });
            if !blocked_by_delete {
                draft_sync.apply_local_snapshot(DraftSnapshot {
                    body: text,
                    title: None,
                    attachment_ids: ready_ids,
                    quotes: quotes_to_dtos(&current_quotes),
                });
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

#[derive(Clone, Copy)]
struct ActiveSnapshotInputs {
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    load_state: RwSignal<ConversationLoadState>,
}

impl ActiveSnapshotInputs {
    fn memo<T>(
        self,
        extract: impl Fn(ThreadTarget, Option<&ManagerConversationResponse>) -> T
        + Send
        + Sync
        + 'static,
    ) -> Memo<T>
    where
        T: PartialEq + Send + Sync + 'static,
    {
        Memo::new(move |_| {
            let scope = self.scope.get();
            let target = self.thread_target.get();
            let epoch = self.thread_epoch.get();
            self.snapshot.with(|snap| {
                self.load_state.with(|state| {
                    let matching = snapshot_for_active_target(
                        scope.as_ref(),
                        target,
                        epoch,
                        snap.as_ref(),
                        state,
                    );
                    extract(target, matching)
                })
            })
        })
    }
}

fn derive_thread_signals(
    inputs: ActiveSnapshotInputs,
    project_id: Memo<String>,
    sending: Memo<bool>,
    awaiting_run_snapshot: RwSignal<HashSet<(ChatScope, i64)>>,
) -> ThreadSignals {
    let ActiveSnapshotInputs {
        scope,
        thread_target,
        thread_epoch,
        snapshot,
        load_state,
    } = inputs;
    let active_conversation =
        inputs.memo(|_, resp| resp.and_then(|item| item.active_conversation.clone()));
    let selected_conversation_id = Memo::new(move |_| match thread_target.get() {
        ThreadTarget::Selected(id) => Some(id),
        ThreadTarget::NewChat => None,
        ThreadTarget::Latest => active_conversation.with(|conv| conv.as_ref().map(|item| item.id)),
    });
    let conversations = Memo::new(move |_| {
        let active_scope = scope.get();
        snapshot.with(|snap| {
            load_state.with(|state| {
                snapshot_for_scope(active_scope.as_ref(), snap.as_ref(), state)
                    .map_or_else(Vec::new, |resp| resp.conversations.clone())
            })
        })
    });
    let blocks = inputs.memo(|_, resp| resp.map_or_else(Vec::new, |item| item.blocks.clone()));
    let has_more_before =
        inputs.memo(|_, resp| resp.is_some_and(|item| item.history.has_more_before));
    let streaming_tails =
        inputs.memo(|_, resp| resp.map_or_else(Vec::new, |item| item.streaming_tails.clone()));
    let queued_messages =
        inputs.memo(|_, resp| resp.map_or_else(Vec::new, |item| item.queued_messages.clone()));
    let queued_parked_by_stop =
        inputs.memo(|_, resp| resp.is_some_and(|item| item.queued_parked_by_stop));
    let activity = inputs.memo(|_, resp| {
        resp.map_or_else(ComposerActivity::default, |item| ComposerActivity {
            turn_running: item.is_running,
            background_work: item.has_background_work,
        })
    });
    let run_status = inputs.memo(|_, resp| {
        resp.and_then(|item| item.is_running.then(|| item.run_status.clone()).flatten())
    });
    let subagents =
        inputs.memo(|_, resp| resp.map_or_else(Vec::new, |item| item.subagents.clone()));
    let recovery = inputs.memo(resolve_snapshot_recovery);
    let owning_vm = inputs.memo(resolve_owning_vm);
    let awaiting_snapshot = Memo::new(move |_| {
        let current_scope = scope.get()?;
        let conv_id = selected_conversation_id.get()?;
        Some(awaiting_run_snapshot.with(|pending| pending.contains(&(current_scope, conv_id))))
    });
    let active_working = Memo::new(move |_| {
        is_foreground_turn_working(
            activity.get(),
            sending.get(),
            awaiting_snapshot.get().unwrap_or(false),
        )
    });
    let has_messages =
        Memo::new(move |_| !blocks.with(Vec::is_empty) || !streaming_tails.with(Vec::is_empty));
    let loading = derive_loading_signals(scope, thread_target, thread_epoch, snapshot, load_state);
    ThreadSignals {
        scope,
        project_id,
        active_conversation,
        selected_conversation_id,
        conversations,
        blocks,
        has_more_before,
        streaming_tails,
        queued_messages,
        queued_parked_by_stop,
        activity,
        run_status,
        subagents,
        recovery,
        owning_vm,
        active_working,
        has_messages,
        is_loading_chats: loading.is_loading_chats,
        is_loading_active_chat: loading.is_loading_active_chat,
        chats_load_error: loading.chats_load_error,
        active_chat_load_error: loading.active_chat_load_error,
    }
}

pub(crate) const fn is_foreground_turn_working(
    activity: ComposerActivity,
    sending: bool,
    awaiting_snapshot: bool,
) -> bool {
    activity.turn_running || sending || awaiting_snapshot
}

fn persist_conversation_settings(
    ctx: &ActionCtx,
    harness: HarnessId,
    model: String,
    effort: ReasoningEffortLevel,
) {
    let ctx = *ctx;
    let Some(conv) = ctx.thread.active_conversation.get_untracked() else {
        return;
    };
    let Some(scope) = ctx.thread.scope.get_untracked() else {
        return;
    };
    let req = UpdateManagerSettingsRequest {
        harness: harness.clone(),
        model,
        reasoning_effort: effort,
    };
    spawn_local(async move {
        let outcome =
            api::update_conversation_settings(ctx.role, scope.project_id(), conv.id, &req).await;
        if ctx.thread.scope.try_get_untracked().flatten().as_ref() != Some(&scope) {
            return;
        }
        match outcome {
            Ok(_) => {
                if ctx.set_local_refresh.is_disposed() {
                    return;
                }
                ctx.set_local_refresh
                    .update(|rev| *rev = rev.wrapping_add(1));
            }
            Err(err) => {
                if !ctx.consent.is_some_and(|consent_ctx| {
                    consent_ctx.handle_consent_required_error(&err, Some(harness), None)
                }) {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        }
    });
}

impl ActionCtx {
    fn build_composer_actions(&self, dictation: ManagerDictation) -> ComposerActions {
        let ctx = *self;
        let model = self.model;
        let open_popover = self.composer.open_popover;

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
            if let Some(active_scope) = ctx.thread.scope.get_untracked() {
                remember_scope_selection(
                    ctx.role,
                    &active_scope,
                    &picked.harness,
                    &picked.id,
                    next_effort,
                );
            }
            ctx.composer.command_error.set(None);
            open_popover.set(ComposerPopover::None);
            persist_conversation_settings(&ctx, picked.harness, picked.id, next_effort);
        });

        let select_effort = Callback::new(move |next_effort: ReasoningEffortLevel| {
            model.set_effort.set(next_effort);
            open_popover.set(ComposerPopover::None);
            let h = model.harness.get_untracked();
            let m = model.model_id.get_untracked();
            if let Some(harness) = h
                && !m.is_empty()
            {
                if let Some(active_scope) = ctx.thread.scope.get_untracked() {
                    remember_scope_selection(ctx.role, &active_scope, &harness, &m, next_effort);
                }
                persist_conversation_settings(&ctx, harness, m, next_effort);
            }
        });

        let schedules_menu_open = self.schedules_menu_open;
        let worktree_menu_open = self.worktree_menu_open;
        let branch_picker_open = self.branch_picker_open;
        let stop_vm_confirm_open = self.stop_vm_confirm_open;

        ComposerActions {
            dictation,
            select_model,
            select_effort,
            refresh_catalog: self.build_refresh_catalog_callback(),
            send: self.build_send_callback(dictation),
            stop: self.build_stop_callback(dictation),
            composer_blur: self.build_composer_blur_callback(dictation),
            close_stage_popovers: Callback::new(move |()| {
                worktree_menu_open.set(false);
                branch_picker_open.set(false);
                close_stage_popovers(schedules_menu_open, stop_vm_confirm_open);
            }),
            show_toast: self.show_toast,
        }
    }

    fn build_refresh_catalog_callback(&self) -> Callback<()> {
        let role = self.role;
        let scope = self.thread.scope;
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
                            role,
                            loaded,
                            scope,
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

    fn build_send_callback(&self, dictation: ManagerDictation) -> Callback<MessageDeliveryMode> {
        let ctx = *self;
        Callback::new(move |delivery_mode: MessageDeliveryMode| {
            if ctx.composer.sending.get_untracked()
                || ctx.composer.deleting_active.get_untracked()
                || ctx.updating_worktree.get_untracked()
                || send_block_reason(
                    ctx.composer.attachments.has_uploading_untracked(),
                    ctx.composer.attachments.has_failed_untracked(),
                )
                .is_some()
            {
                return;
            }
            let Some(scope) = ctx.thread.scope.get_untracked() else {
                return;
            };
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
                    &scope,
                    cid,
                )
            }) {
                return;
            }
            let draft = ctx.composer.draft_text.get_untracked();
            let quotes = ctx.composer.quotes.get_untracked();
            ctx.composer.command_error.set(None);
            if let Some(parsed) = parse_slash_command_input(&draft) {
                if !quotes.is_empty() || ctx.composer.attachments.has_ready_untracked() {
                    ctx.composer.dismissed_slash_draft.set(Some(draft));
                    ctx.composer
                        .command_error
                        .set(Some(String::from(SLASH_COMMAND_EXTRAS_ERROR)));
                    return;
                }
                if ctx.thread.activity.get_untracked().is_active() {
                    ctx.composer.dismissed_slash_draft.set(Some(draft));
                    ctx.composer
                        .command_error
                        .set(Some(String::from(SLASH_COMMAND_BUSY_ERROR)));
                    return;
                }
                dictation.cancel();
                dispatch_slash_command_from_composer(
                    &ctx,
                    scope,
                    origin_thread,
                    origin_epoch,
                    target_conv_id,
                    draft,
                    parsed,
                );
                return;
            }
            dictation.cancel();
            dispatch_message_from_composer(
                &ctx,
                scope,
                origin_thread,
                origin_epoch,
                target_conv_id,
                ComposerMessageInput {
                    draft,
                    quotes,
                    delivery_mode,
                },
            );
        })
    }

    fn build_stop_callback(&self, dictation: ManagerDictation) -> Callback<()> {
        let role = self.role;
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
            let Some(scope) = thread.scope.get_untracked() else {
                return;
            };
            if is_conversation_deleting_or_deleted(
                deleting_targets,
                deleted_conversations,
                &scope,
                conv.id,
            ) {
                return;
            }
            let stop_key = DraftKey {
                scope: scope.clone(),
                conversation_id: Some(conv.id),
            };
            set_stopping.set(true);
            spawn_local(async move {
                let outcome = api::stop_conversation(role, scope.project_id(), conv.id).await;
                let same_scope =
                    thread.scope.try_get_untracked().flatten().as_ref() == Some(&scope);
                let same_conversation =
                    draft_key.try_get_untracked().flatten().as_ref() == Some(&stop_key);
                if same_scope && !set_stopping.is_disposed() {
                    set_stopping.set(false);
                }
                match outcome {
                    Ok(resp) => {
                        let conv_deleted = is_conversation_deleting_or_deleted(
                            deleting_targets,
                            deleted_conversations,
                            &scope,
                            conv.id,
                        );
                        if !conv_deleted && !resp.demoted_messages.is_empty() {
                            apply_demoted_stop_draft(
                                DraftSyncTarget::for_chat(role, scope.project_id(), Some(conv.id)),
                                same_conversation,
                                composer.draft_text,
                                dictation,
                                &resp.demoted_messages,
                                &resp.demoted_attachments,
                            );
                        }
                        if !resp.demoted_attachments.is_empty() {
                            if conv_deleted {
                                composer.attachments.discard_server_attachments(
                                    scope.project_id(),
                                    resp.demoted_attachments,
                                );
                            } else {
                                let stop_chat_key = stop_key.to_chat_key(role);
                                composer.attachments.prepend_server_attachments_for(
                                    &stop_chat_key,
                                    scope.project_id(),
                                    resp.demoted_attachments,
                                );
                            }
                        }
                        if same_scope && !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                    Err(err) => {
                        if same_scope && !set_stopping.is_disposed() {
                            show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        })
    }

    fn build_spine_callbacks(&self) -> SpineCallbacks {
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

        let sidepane = expect_context::<SidepaneCtx>();
        let open_task = Callback::new(move |task_id: i64| {
            let pid = thread.project_id.get_untracked();
            if !pid.is_empty() {
                sidepane.open_item(&pid, BoardItem::Task(task_id));
            }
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
        let role = self.role;
        let thread = self.thread;
        let model = self.model;
        let composer = self.composer;
        let spine_ui = self.spine_ui;
        let thread_target = self.thread_target;
        let thread_epoch = self.thread_epoch;
        let at_bottom_follow = self.at_bottom_follow;
        let awaiting_run_snapshot = self.awaiting_run_snapshot;
        let consent = self.consent;
        let set_local_refresh = self.set_local_refresh;
        let show_toast = self.show_toast;

        let Some(conv) = thread.active_conversation.get_untracked() else {
            return;
        };
        let Some(scope) = thread.scope.get_untracked() else {
            return;
        };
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
            let outcome = api::fork_conversation(role, scope.project_id(), conv.id, &req).await;
            if thread.scope.try_get_untracked().flatten().as_ref() != Some(&scope) {
                return;
            }
            match outcome {
                Ok(resp) => {
                    if let Some(draft) = draft_branch.as_ref() {
                        persist_server_draft_bg(
                            DraftSyncTarget::for_chat(
                                role,
                                scope.project_id(),
                                Some(resp.conversation.id),
                            ),
                            DraftSnapshot {
                                body: draft.content.clone(),
                                ..DraftSnapshot::default()
                            },
                        );
                    }
                    if thread_epoch.try_get_untracked() == Some(origin_epoch) {
                        set_scope_conversation_id(role, &scope, Some(resp.conversation.id));
                        if spine_ui.expanded.try_get_untracked().is_some() {
                            spine_ui.reset();
                        }
                        if !composer.command_error.is_disposed() {
                            composer.command_error.set(None);
                        }
                        if starts_turn && !awaiting_run_snapshot.is_disposed() {
                            awaiting_run_snapshot.maybe_update(|pending| {
                                pending.insert((scope.clone(), resp.conversation.id))
                            });
                        }
                        if !try_switch_thread_target(
                            thread_target,
                            thread_epoch,
                            ThreadTarget::Selected(resp.conversation.id),
                        ) || at_bottom_follow.try_set(true).is_some()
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
        let role = self.role;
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
                let Some(scope) = thread.scope.get_untracked() else {
                    return;
                };
                if thread.activity.get_untracked().turn_running
                    || is_conversation_deleting_or_deleted(
                        deleting_targets,
                        deleted_conversations,
                        &scope,
                        conv.id,
                    )
                {
                    return;
                }
                let key = (scope.clone(), conv.id);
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
                    let outcome =
                        api::recover_conversation(role, scope.project_id(), conv.id, &req).await;
                    if !recovering_targets.is_disposed() {
                        recovering_targets.maybe_update(|pending| pending.remove(&key).is_some());
                    }
                    let same_scope =
                        thread.scope.try_get_untracked().flatten().as_ref() == Some(&scope);
                    match outcome {
                        Ok(_) => {
                            if same_scope && !awaiting_run_snapshot.is_disposed() {
                                awaiting_run_snapshot.maybe_update(|pending| {
                                    pending.insert((scope.clone(), conv.id))
                                });
                            }
                            if same_scope && !set_local_refresh.is_disposed() {
                                set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                            }
                        }
                        Err(err) => {
                            if same_scope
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
        let role = self.role;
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
                let outcome = api::stop_subagent(role, Some(&pid), conv.id, subagent_id).await;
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
            if let Some(active_scope) = ctx.thread.scope.get_untracked() {
                set_scope_conversation_id(ctx.role, &active_scope, Some(cid));
            }
            ctx.composer.command_error.set(None);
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
            let scope = ctx.thread.scope.get_untracked();
            enter_new_chat(&ctx, scope.as_ref(), WorktreeChoice::Default);
        })
    }

    fn build_commit_delete_callback(
        &self,
        dictation: ManagerDictation,
    ) -> Callback<(ChatScope, i64)> {
        let ctx = *self;
        Callback::new(move |(scope, cid): (ChatScope, i64)| {
            let already_deleting = ctx
                .deleting_targets
                .with_untracked(|pending| pending.contains(&(scope.clone(), cid)));
            if already_deleting {
                return;
            }
            ctx.deleting_targets
                .maybe_update(|pending| pending.insert((scope.clone(), cid)));
            spawn_local(async move {
                let outcome = api::delete_conversation(ctx.role, scope.project_id(), cid).await;
                if !ctx.deleting_targets.is_disposed() {
                    ctx.deleting_targets
                        .maybe_update(|pending| pending.remove(&(scope.clone(), cid)));
                }
                let same_scope =
                    ctx.thread.scope.try_get_untracked().flatten().as_ref() == Some(&scope);
                match outcome {
                    Ok(()) => {
                        apply_deleted_conversation(&ctx, dictation, &scope, cid, same_scope, true);
                    }
                    Err(err) => {
                        let recovery = plan_delete_failure_recovery(same_scope);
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
    ) -> Callback<(ChatScope, i64)> {
        let ctx = *self;
        Callback::new(move |(scope, cid): (ChatScope, i64)| {
            api::delete_conversation_keepalive(ctx.role, scope.project_id(), cid);
            let same_scope =
                ctx.thread.scope.try_get_untracked().flatten().as_ref() == Some(&scope);
            apply_deleted_conversation(&ctx, dictation, &scope, cid, same_scope, false);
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
            if pid.is_empty() {
                return;
            }
            let scope = ChatScope::Project(pid.clone());
            if toggling.with_untracked(|pending| pending.contains(&cid))
                || is_conversation_deleting_or_deleted(
                    deleting_targets,
                    deleted_conversations,
                    &scope,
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
        pending_targets: RwSignal<HashSet<(ChatScope, i64)>>,
        cid: i64,
        request: impl FnOnce(ChatScope, i64) -> F + 'static,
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

        let Some(scope) = thread.scope.get_untracked() else {
            return;
        };
        let key = (scope.clone(), cid);
        if pending_targets.with_untracked(|pending| pending.contains(&key))
            || is_conversation_deleting_or_deleted(
                deleting_targets,
                deleted_conversations,
                &scope,
                cid,
            )
            || scope.project_id().is_some_and(|pid| {
                transferring_targets
                    .with_untracked(|pending| pending.iter().any(|(p, c)| p == pid && *c == cid))
            })
        {
            return;
        }
        pending_targets.maybe_update(|pending| pending.insert(key.clone()));
        spawn_local(async move {
            let outcome = request(scope.clone(), cid).await;
            if !pending_targets.is_disposed() {
                pending_targets.maybe_update(|pending| pending.remove(&key));
            }
            let same_scope = thread.scope.try_get_untracked().flatten().as_ref() == Some(&scope);
            match outcome {
                Ok(next_title) => {
                    if same_scope {
                        apply_conversation_title_locally(set_snapshot, cid, &next_title);
                        if !set_local_refresh.is_disposed() {
                            set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                        }
                    }
                }
                Err(err) => {
                    if same_scope && !pending_targets.is_disposed() {
                        show_toast.run((err.to_string(), true));
                    }
                }
            }
        });
    }

    fn build_rename_conversation_callback(&self) -> Callback<(i64, String)> {
        let ctx = *self;
        Callback::new(move |(cid, title): (i64, String)| {
            ctx.run_title_mutation(
                ctx.renaming_targets,
                cid,
                move |scope, conv_id| async move {
                    api::rename_conversation(ctx.role, scope.project_id(), conv_id, &title)
                        .await
                        .map(|response| response.title)
                },
            );
        })
    }

    fn build_regenerate_title_callback(&self) -> Callback<i64> {
        let ctx = *self;
        Callback::new(move |cid: i64| {
            ctx.run_title_mutation(
                ctx.regenerating_title_targets,
                cid,
                move |scope, conv_id| async move {
                    api::regenerate_conversation_title(ctx.role, scope.project_id(), conv_id)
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

fn migrate_moved_conversation_draft(
    ctx: &ActionCtx,
    source_pid: &str,
    source_conv_id: i64,
    target_pid: &str,
    target_conv_id: i64,
    demoted_messages: &[String],
    demoted_attachments: Vec<beamshift_contracts::ManagerAttachmentUploadResponse>,
) -> bool {
    let source_key = DraftKey {
        scope: ChatScope::Project(source_pid.to_owned()),
        conversation_id: Some(source_conv_id),
    };
    let source_chat_key = source_key.to_chat_key(ctx.role);
    let target_chat_key = ChatDraftKey::new(ctx.role, Some(target_pid), Some(target_conv_id));
    let on_source = ctx.draft_key.try_get_untracked().flatten().as_ref() == Some(&source_key);
    let existing_draft = if on_source {
        ctx.composer
            .draft_text
            .try_get_untracked()
            .unwrap_or_default()
    } else {
        String::new()
    };
    let existing_quotes = if on_source {
        ctx.composer.quotes.try_get_untracked().unwrap_or_default()
    } else {
        Vec::new()
    };
    let merged_draft = merge_moved_draft(&existing_draft, demoted_messages);
    let mut moved_attachment_ids: Vec<String> = demoted_attachments
        .iter()
        .map(|att| att.id.clone())
        .collect();
    let discarded_draft_attachments = if source_pid == target_pid {
        if on_source {
            for id in ctx.composer.attachments.ready_attachment_ids_untracked() {
                if !moved_attachment_ids.contains(&id) {
                    moved_attachment_ids.push(id);
                }
            }
        }
        ctx.composer.attachments.migrate_chat_bucket(
            &source_chat_key,
            &target_chat_key,
            true,
            false,
        );
        false
    } else {
        ctx.composer
            .attachments
            .has_any_for_chat_key(&source_chat_key)
    };
    let snapshot = DraftSnapshot {
        body: merged_draft,
        title: None,
        attachment_ids: moved_attachment_ids,
        quotes: quotes_to_dtos(&existing_quotes),
    };
    let source_target = DraftSyncTarget::for_chat(ctx.role, Some(source_pid), Some(source_conv_id));
    let target = DraftSyncTarget::for_chat(ctx.role, Some(target_pid), Some(target_conv_id));
    if on_source {
        if !snapshot.is_empty() {
            merge_and_persist_server_draft_bg(target, snapshot, true);
        }
        delete_server_draft_bg(source_target, None);
    } else {
        merge_source_into_target_server_draft_bg(source_target, target, snapshot, true, true);
    }
    if !demoted_attachments.is_empty() {
        ctx.composer.attachments.prepend_server_attachments_for(
            &target_chat_key,
            Some(target_pid),
            demoted_attachments,
        );
    }
    discarded_draft_attachments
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
        ctx.deleted_conversations.maybe_update(|deleted| {
            deleted.remove(&(ChatScope::Project(target_pid.clone()), target_conv_id))
        });
    }

    let discarded_draft_attachments = if completed.mode == TransferMode::Move {
        let discarded = migrate_moved_conversation_draft(
            ctx,
            &source_pid,
            completed.source_conv_id,
            &target_pid,
            target_conv_id,
            &completed.demoted_messages,
            completed.demoted_attachments,
        );
        let source_scope = ChatScope::Project(source_pid.clone());
        apply_deleted_conversation(
            ctx,
            dictation,
            &source_scope,
            completed.source_conv_id,
            current_pid == source_pid,
            true,
        );
        discarded
    } else {
        false
    };

    if completed.should_navigate {
        ProjectUiState::update(&target_pid, |state| {
            state.set_stage(Stage::Manager);
            state.set_chat_conversation_id(ctx.role, Some(target_conv_id));
        });
        if !ctx.transfer_modal_conv_id.is_disposed()
            && ctx.transfer_modal_conv_id.get_untracked() == Some(completed.source_conv_id)
        {
            ctx.transfer_modal_conv_id.set(None);
        }
        if target_pid == current_pid {
            if !ctx.thread_target.is_disposed() {
                if !ctx.composer.command_error.is_disposed() {
                    ctx.composer.command_error.set(None);
                }
                ctx.spine_ui.reset();
                switch_thread_target(
                    ctx.thread_target,
                    ctx.thread_epoch,
                    ThreadTarget::Selected(target_conv_id),
                );
                ctx.at_bottom_follow.set(true);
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
        TransferMode::Move if discarded_draft_attachments => {
            format!(
                "Moved Chat #{target_conv_id} to {target_name} — draft attachments aren't carried across projects"
            )
        }
        TransferMode::Move => format!("Moved Chat #{target_conv_id} to {target_name}"),
        TransferMode::Fork => format!("Forked Chat #{target_conv_id} to {target_name}"),
    };
    ctx.show_toast.run((toast, false));
}

fn clear_snapshot_active_fields(resp: &mut ManagerConversationResponse) {
    resp.active_conversation = None;
    resp.blocks.clear();
    resp.history = ManagerHistoryWindowDto::default();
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
    resp.available_commands.clear();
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

fn reset_deleted_active_conversation_ui(ctx: &ActionCtx, dictation: ManagerDictation) {
    dictation.cancel();
    ctx.composer.draft_text.set(String::new());
    ctx.composer.quotes.set(Vec::new());
    ctx.composer.open_popover.set(ComposerPopover::None);
    ctx.composer.command_error.set(None);
    ctx.quote_popover.set(None);
    ctx.at_bottom_follow.set(true);
    ctx.set_stopping.set(false);
    ctx.spine_ui.reset();
    ctx.inspected_subagent_id.set(None);
    ctx.inspected_subagent_detail.set(None);
}

fn apply_deleted_conversation(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    scope: &ChatScope,
    cid: i64,
    same_scope: bool,
    refresh_snapshot: bool,
) {
    if !ctx.deleted_conversations.is_disposed() {
        ctx.deleted_conversations
            .maybe_update(|deleted| deleted.insert((scope.clone(), cid)));
    }
    let deleted_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), Some(cid));
    ctx.composer
        .attachments
        .delete_chat_bucket(&deleted_chat_key);
    delete_server_draft_bg(
        DraftSyncTarget::for_chat(ctx.role, scope.project_id(), Some(cid)),
        None,
    );
    if !ctx.awaiting_run_snapshot.is_disposed() {
        ctx.awaiting_run_snapshot
            .maybe_update(|pending| pending.remove(&(scope.clone(), cid)));
    }
    if !ctx.sending_targets.is_disposed() {
        ctx.sending_targets.maybe_update(|pending| {
            pending
                .remove(&(scope.clone(), ThreadTarget::Selected(cid)))
                .is_some()
        });
    }
    if !ctx.recovering_targets.is_disposed() {
        ctx.recovering_targets
            .maybe_update(|pending| pending.remove(&(scope.clone(), cid)).is_some());
    }
    if !same_scope || ctx.set_snapshot.is_disposed() {
        clear_scope_conversation_id_if_matches(ctx.role, scope, cid);
        return;
    }

    let current_context = ctx.thread_target.try_get_untracked().map(|target| {
        ConversationLoadContext::new(
            scope.clone(),
            target,
            ctx.thread_epoch.try_get_untracked().unwrap_or(0),
        )
    });
    ctx.load_controller
        .cancel_in_flight_for_delete(current_context);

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
        reset_deleted_active_conversation_ui(ctx, dictation);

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

        set_scope_conversation_id(ctx.role, scope, next_conv_id);

        ctx.set_snapshot.update(|snap| {
            if let Some(resp) = snap.as_mut() {
                prune_conversation_from_list(&mut resp.conversations, cid);
                clear_snapshot_active_fields(resp);
            }
        });

        let next_target = next_conv_id.map_or(ThreadTarget::NewChat, ThreadTarget::Selected);
        switch_thread_target(ctx.thread_target, ctx.thread_epoch, next_target);
    } else {
        clear_scope_conversation_id_if_matches(ctx.role, scope, cid);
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
    attachments: Option<StagedSendAttachments>,
}

fn join_in_flight_materialization(ctx: &ActionCtx, scope: &ChatScope) {
    let (Some(current_target), Some(origin_epoch)) = (
        ctx.thread_target.try_get_untracked(),
        ctx.thread_epoch.try_get_untracked(),
    ) else {
        return;
    };
    let origin_persisted = current_target.to_persisted();
    let Some(joined) = ctx
        .materializer
        .join_in_flight(ctx.role, scope, origin_persisted)
    else {
        return;
    };
    let ctx = *ctx;
    let scope = scope.clone();
    spawn_local(async move {
        if let MaterializationOutcome::Created {
            conversation,
            owner,
        } = joined.waiter.await
            && owner == MaterializationOwner::JoinedView(joined.join_id)
        {
            apply_materialized_conversation(
                &ctx,
                &scope,
                &MaterializationOrigin {
                    attempt: joined.attempt,
                    epoch: origin_epoch,
                    persisted: origin_persisted,
                    draft: &joined.origin_draft,
                },
                *conversation,
                joined.settings,
            );
        }
    });
}

fn current_new_chat_block(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    scope: &ChatScope,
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
    } else if ctx.materializer.is_in_flight(ctx.role, scope) {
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
    let (worktree_id, branch, create_worktree) = match (ctx.role, ctx.session_props) {
        (ChatSurfaceRole::CodingSession, Some(sp)) => {
            let git_backed = sp.is_managed_git.try_get_untracked().unwrap_or(false);
            let is_local = sp.is_local_project.try_get_untracked().unwrap_or(false);
            let choice = ctx.pending_worktree.try_get_untracked().unwrap_or_default();
            sp.worktrees
                .try_with_untracked(|list| {
                    choice.to_create_worktree_fields_for_project(git_backed, is_local, list)
                })
                .unwrap_or((None, None, false))
        }
        _ => (None, None, false),
    };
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
                worktree_id,
                branch,
                create_worktree,
            },
            settings,
        ))
    } else {
        Some((
            CreateManagerConversationRequest {
                worktree_id,
                branch,
                create_worktree,
                ..CreateManagerConversationRequest::default()
            },
            None,
        ))
    }
}

fn materialize_new_chat(
    ctx: &ActionCtx,
    dictation: ManagerDictation,
    focus: ComposerFocusTransition,
) {
    if ctx.role == ChatSurfaceRole::CodingSession
        && ctx
            .pending_worktree
            .try_with_untracked(WorktreeChoice::creates_new_worktree)
            == Some(true)
    {
        return;
    }
    let Some(draft_key) = ctx.draft_key.try_get_untracked() else {
        return;
    };
    let Some(scope) = ctx.thread.scope.try_get_untracked().flatten() else {
        return;
    };
    let Some(draft) = ctx.composer.draft_text.try_get_untracked() else {
        return;
    };
    let Some(quotes) = ctx.composer.quotes.try_get_untracked() else {
        return;
    };
    let has_attachments = ctx.composer.attachments.has_ready_untracked();
    let Some(block) = current_new_chat_block(ctx, dictation, &scope) else {
        return;
    };
    let content = ComposerDraftContent {
        draft_text: &draft,
        has_quotes: !quotes.is_empty(),
        has_attachments,
    };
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
    let origin_snapshot = OriginDraftSnapshot {
        text: draft.clone(),
        quotes: quotes.clone(),
    };
    let Some((attempt, handle)) = ctx.materializer.begin(
        ctx.role,
        &scope,
        origin_persisted,
        origin_snapshot.clone(),
        settings.clone(),
    ) else {
        return;
    };
    ctx.composer.draft_sync.flush_now();
    let ctx = *ctx;
    spawn_local(async move {
        let outcome = api::create_conversation(ctx.role, scope.project_id(), &req).await;
        ctx.materializer.finish(ctx.role, &scope, attempt);
        match outcome {
            Ok(resp) => {
                let created = resp.conversation;
                let owner = handle.resolve(created.clone());
                if owner == MaterializationOwner::Creator {
                    apply_materialized_conversation(
                        &ctx,
                        &scope,
                        &MaterializationOrigin {
                            attempt,
                            epoch: origin_epoch,
                            persisted: origin_persisted,
                            draft: &origin_snapshot,
                        },
                        created,
                        settings,
                    );
                }
            }
            Err(err) => {
                handle.fail();
                let detached = ctx.materializer.take_detached_attachments(attempt);
                ctx.composer
                    .attachments
                    .discard_detached_materialization_bucket(
                        scope.project_id(),
                        attempt,
                        detached.as_deref().unwrap_or(&[]),
                    );
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "new chat materialization failed: {err}"
                )));
            }
        }
    });
}

fn activate_materialized_in_view(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin_draft: &OriginDraftSnapshot,
    created: ManagerConversationDto,
    settings: Option<ManagerConversationSettingsDto>,
) {
    let created_id = created.id;
    let created_worktree_id = created.worktree_id.clone();
    let from_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), None);
    let to_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), Some(created_id));
    let live_draft = ctx.composer.draft_text.try_get_untracked();
    let live_quotes = ctx.composer.quotes.try_get_untracked();
    let attachment_ids = ctx.composer.attachments.ready_attachment_ids_untracked();
    migrate_new_chat_draft_storage(MigrateNewChatDraftArgs {
        role: ctx.role,
        scope,
        conversation_id: created_id,
        live_draft: live_draft.as_deref(),
        live_quotes: live_quotes.as_deref(),
        attachment_ids,
        origin: origin_draft,
        clear_new_chat_slot: true,
    });
    ctx.composer
        .attachments
        .migrate_chat_bucket(&from_chat_key, &to_chat_key, true, true);
    set_scope_conversation_id(ctx.role, scope, Some(created_id));
    if !ctx.set_snapshot.is_disposed() {
        ctx.set_snapshot.update(|snap| {
            apply_materialized_conversation_to_snapshot(snap, created, settings);
        });
    }
    let prev_epoch = ctx.thread_epoch.try_get_untracked().unwrap_or(0);
    if let Some(pid) = scope.project_id()
        && !ctx.materialized_from_epoch.is_disposed()
    {
        ctx.materialized_from_epoch
            .set_value(Some((pid.to_owned(), prev_epoch, created_id)));
    }
    switch_thread_target(
        ctx.thread_target,
        ctx.thread_epoch,
        ThreadTarget::Selected(created_id),
    );
    if let Some(pid) = scope.project_id() {
        reconcile_materialized_worktree(ctx, pid, created_id, created_worktree_id.as_deref());
    }
}

struct MaterializationOrigin<'a> {
    attempt: u64,
    epoch: u64,
    persisted: PersistedManagerTarget,
    draft: &'a OriginDraftSnapshot,
}

fn apply_materialized_conversation(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin: &MaterializationOrigin<'_>,
    created: ManagerConversationDto,
    settings: Option<ManagerConversationSettingsDto>,
) {
    let created_id = created.id;
    let detached = ctx.materializer.take_detached_attachments(origin.attempt);
    let live_scope = ctx.thread.scope.try_get_untracked().flatten();
    let live_target = ctx.thread_target.try_get_untracked();
    let live_epoch = ctx.thread_epoch.try_get_untracked();
    let saved_persisted = load_scope_target(ctx.role, scope);

    match plan_materialization_completion(
        scope,
        origin.epoch,
        origin.persisted,
        live_scope.as_ref(),
        live_target,
        live_epoch,
        saved_persisted,
    ) {
        MaterializationCompletion::ActivateInView => {
            activate_materialized_in_view(ctx, scope, origin.draft, created, settings);
        }
        MaterializationCompletion::KeepCurrentView {
            clear_new_chat_slot,
        } => {
            migrate_detached_materialization(
                ctx,
                scope,
                origin,
                created_id,
                clear_new_chat_slot,
                detached,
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
            let clear_new_chat_slot = detached.is_none();
            migrate_detached_materialization(
                ctx,
                scope,
                origin,
                created_id,
                clear_new_chat_slot,
                detached,
            );
            if update_persisted_target {
                set_scope_conversation_id(ctx.role, scope, Some(created_id));
            }
        }
    }
}

fn migrate_detached_materialization(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin: &MaterializationOrigin<'_>,
    created_id: i64,
    clear_new_chat_slot: bool,
    detached: Option<Vec<crate::client_state::PersistedStagedAttachment>>,
) {
    let from_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), None);
    let to_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), Some(created_id));
    let detached_ids = detached
        .as_ref()
        .map(|items| items.iter().map(|i| i.server_id.clone()).collect())
        .unwrap_or_default();
    migrate_new_chat_draft_storage(MigrateNewChatDraftArgs {
        role: ctx.role,
        scope,
        conversation_id: created_id,
        live_draft: None,
        live_quotes: None,
        attachment_ids: detached_ids,
        origin: origin.draft,
        clear_new_chat_slot,
    });
    if let Some(detached_items) = detached {
        ctx.composer
            .attachments
            .migrate_detached_materialization_bucket(
                scope.project_id(),
                origin.attempt,
                &to_chat_key,
                &detached_items,
            );
    } else if clear_new_chat_slot {
        ctx.composer
            .attachments
            .migrate_chat_bucket(&from_chat_key, &to_chat_key, true, false);
    }
}

fn apply_demoted_stop_draft(
    target: DraftSyncTarget,
    same_conversation: bool,
    draft_text: RwSignal<String>,
    dictation: ManagerDictation,
    demoted_messages: &[String],
    demoted_attachments: &[beamshift_contracts::ManagerAttachmentUploadResponse],
) {
    if same_conversation && !draft_text.is_disposed() {
        let existing = draft_text.try_get_untracked().unwrap_or_default();
        let (merged, added_prefix_utf16) = prepend_demoted_messages(&existing, demoted_messages);
        let merged_utf16 = merged.encode_utf16().count();
        draft_text.set(merged);
        dictation.shift_insert_offset(added_prefix_utf16, merged_utf16);
    } else {
        let (demoted_body, _) = prepend_demoted_messages("", demoted_messages);
        let attachment_ids = demoted_attachments
            .iter()
            .map(|att| att.id.clone())
            .collect();
        merge_and_persist_server_draft_bg(
            target,
            DraftSnapshot {
                body: demoted_body,
                title: None,
                attachment_ids,
                quotes: Vec::new(),
            },
            true,
        );
    }
}

fn reconcile_materialized_worktree(
    ctx: &ActionCtx,
    pid: &str,
    created_id: i64,
    created_worktree_id: Option<&str>,
) {
    if ctx.role != ChatSurfaceRole::CodingSession {
        return;
    }
    let Some(sp) = ctx.session_props else {
        return;
    };
    let chosen = ctx.pending_worktree.try_get_untracked().unwrap_or_default();
    if !ctx.pending_worktree.is_disposed() {
        ctx.pending_worktree.set(WorktreeChoice::Default);
    }
    if !ctx.updating_worktree.try_get_untracked().unwrap_or(false)
        && let Some(patch_req) = worktree_reconciliation_request(&chosen, created_worktree_id)
    {
        spawn_session_worktree_update(
            ctx,
            sp.on_worktrees_changed,
            pid.to_owned(),
            created_id,
            patch_req,
        );
    }
}

struct SendOrigin<'a> {
    scope: &'a ChatScope,
    thread: ThreadTarget,
    epoch: u64,
    draft_key: Option<&'a DraftKey>,
    materialized: Option<ManagerConversationDto>,
    requested_harness: Option<HarnessId>,
    send_clear: Option<SendClearToken>,
    thread_at_send: Option<ThreadAtSend>,
}

struct DeliveredSend {
    conversation_id: i64,
    conversation: Option<ManagerConversationDto>,
    cleared_draft_revision: Option<i64>,
}

struct SessionWorktreeCreateArgs {
    choice: WorktreeChoice,
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    on_worktrees_changed: Callback<()>,
}

fn derive_available_commands(
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    load_state: RwSignal<ConversationLoadState>,
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    selected_harness: ReadSignal<Option<HarnessId>>,
) -> Memo<Vec<SlashCommandDescriptor>> {
    Memo::new(move |_| {
        let active_scope = scope.get();
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        let harness = selected_harness.get();
        catalog.with(|cat| {
            if target == ThreadTarget::NewChat {
                resolve_available_commands(None, cat.as_ref(), harness.as_ref())
            } else {
                snapshot.with(|snap| {
                    load_state.with(|state| {
                        let matching_snap = snapshot_for_active_target(
                            active_scope.as_ref(),
                            target,
                            epoch,
                            snap.as_ref(),
                            state,
                        );
                        resolve_available_commands(matching_snap, cat.as_ref(), harness.as_ref())
                    })
                })
            }
        })
    })
}

fn build_send_request(
    ctx: &ActionCtx,
    target_conv_id: Option<i64>,
    content: String,
    attachment_ids: Vec<String>,
    delivery_mode: MessageDeliveryMode,
    draft_target_id: Option<String>,
    draft_revision: Option<i64>,
) -> SendManagerMessageRequest {
    let harness = ctx.model.harness.get_untracked();
    let model = ctx.model.model_id.get_untracked();
    let effort = ctx.model.effort.get_untracked();
    SendManagerMessageRequest {
        conversation_id: target_conv_id,
        content,
        harness,
        model: (!model.is_empty()).then_some(model),
        reasoning_effort: (effort != ReasoningEffortLevel::Unknown).then_some(effort),
        attachment_ids,
        delivery_mode,
        draft_target_id,
        draft_revision,
    }
}

fn build_slash_command_request(
    ctx: &ActionCtx,
    target_conv_id: Option<i64>,
    parsed: ParsedSlashCommand,
) -> SendSlashCommandRequest {
    let harness = ctx.model.harness.get_untracked();
    let model = ctx.model.model_id.get_untracked();
    let effort = ctx.model.effort.get_untracked();
    SendSlashCommandRequest {
        conversation_id: target_conv_id,
        name: parsed.name,
        args: parsed.args,
        harness,
        model: (!model.is_empty()).then_some(model),
        reasoning_effort: (effort != ReasoningEffortLevel::Unknown).then_some(effort),
    }
}

fn begin_sent_message_reveal(
    ctx: &ActionCtx,
    delivery_mode: MessageDeliveryMode,
) -> Option<ThreadAtSend> {
    ctx.sent_message_reveal.set(SentMessageReveal::ScrollNow);
    let starts_soon = delivery_mode == MessageDeliveryMode::Steer
        || !ctx.thread.activity.get_untracked().turn_running;
    starts_soon.then(|| {
        let direct_scroll_seq = ctx.direct_scroll_seq.get_value();
        ctx.thread.blocks.with_untracked(|blocks| {
            ctx.thread
                .streaming_tails
                .with_untracked(|tails| ThreadAtSend::capture(blocks, tails, direct_scroll_seq))
        })
    })
}

fn await_sent_message_reveal(ctx: &ActionCtx, at_send: ThreadAtSend, conversation_id: i64) {
    let reveal = ctx
        .direct_scroll_seq
        .try_get_value()
        .and_then(|scroll_seq| at_send.await_sent_message(conversation_id, scroll_seq));
    if let Some(reveal) = reveal
        && !ctx.sent_message_reveal.is_disposed()
    {
        ctx.sent_message_reveal.set(reveal);
    }
}

struct ComposerMessageInput {
    draft: String,
    quotes: Vec<String>,
    delivery_mode: MessageDeliveryMode,
}

fn dispatch_message_from_composer(
    ctx: &ActionCtx,
    scope: ChatScope,
    origin_thread: ThreadTarget,
    origin_epoch: u64,
    target_conv_id: Option<i64>,
    input: ComposerMessageInput,
) {
    let ctx = *ctx;
    let ComposerMessageInput {
        draft,
        quotes,
        delivery_mode,
    } = input;
    let content = compose_message_content(&quotes, &draft);
    if content.trim().is_empty() && !ctx.composer.attachments.has_ready_untracked() {
        return;
    }
    let staged_attachments = ctx.composer.attachments.take_ready_for_send();
    let attachment_ids = staged_attachments.attachment_ids();
    let saved = SavedComposerInput {
        draft,
        quotes,
        attachments: Some(staged_attachments),
    };
    let origin_draft_key = ctx.draft_key.get_untracked();
    let origin_draft_target_id = origin_draft_key
        .as_ref()
        .map(|key| chat_draft_target_id(key.conversation_id));
    let origin_draft_revision = Some(ctx.composer.draft_sync.synced_revision().unwrap_or(0));
    let pending_materialization = target_conv_id
        .is_none()
        .then(|| ctx.materializer.claim_for_send(ctx.role, &scope))
        .flatten();
    let req = build_send_request(
        &ctx,
        target_conv_id,
        content,
        attachment_ids,
        delivery_mode,
        origin_draft_target_id,
        origin_draft_revision,
    );
    let session_worktree_fields = capture_session_worktree_fields(&ctx, target_conv_id);
    ctx.composer.draft_text.set(String::new());
    ctx.composer.quotes.set(Vec::new());
    let send_clear = ctx.composer.draft_sync.begin_send_clear();
    let thread_at_send = begin_sent_message_reveal(&ctx, delivery_mode);
    ctx.sending_targets.maybe_update(|pending| {
        pending.insert((scope.clone(), origin_thread), delivery_mode) != Some(delivery_mode)
    });
    ctx.composer.open_popover.set(ComposerPopover::None);
    ctx.worktree_menu_open.set(false);
    ctx.branch_picker_open.set(false);
    spawn_local(async move {
        let (mut req, materialized_conv, outcome) = dispatch_conversation_send(
            &ctx,
            &scope,
            origin_epoch,
            req,
            pending_materialization,
            session_worktree_fields,
        )
        .await;
        let origin = SendOrigin {
            scope: &scope,
            thread: origin_thread,
            epoch: origin_epoch,
            draft_key: origin_draft_key.as_ref(),
            materialized: materialized_conv,
            requested_harness: req.harness.take(),
            send_clear,
            thread_at_send,
        };
        handle_send_outcome(
            &ctx,
            origin,
            saved,
            outcome.map(|resp| DeliveredSend {
                conversation_id: resp.conversation_id,
                conversation: None,
                cleared_draft_revision: resp.cleared_draft_revision,
            }),
            SendErrorDisplay::Toast,
        );
    });
}

fn dispatch_slash_command_from_composer(
    ctx: &ActionCtx,
    scope: ChatScope,
    origin_thread: ThreadTarget,
    origin_epoch: u64,
    target_conv_id: Option<i64>,
    draft: String,
    parsed: ParsedSlashCommand,
) {
    if ctx.role.requires_conversation_before_send()
        && target_conv_id.is_none()
        && ctx.composer.catalog.with_untracked(Option::is_some)
    {
        let available = ctx.composer.available_commands.get_untracked();
        let selected_harness = ctx.model.harness.get_untracked();
        let harness_name = ctx.composer.catalog.with_untracked(|cat| {
            resolve_harness_display_name(cat.as_ref(), selected_harness.as_ref())
        });
        if let Some(error) =
            validate_new_session_slash_command(&parsed, &available, harness_name.as_deref())
        {
            ctx.composer.dismissed_slash_draft.set(Some(draft));
            ctx.composer.command_error.set(Some(error));
            return;
        }
    }
    let ctx = *ctx;
    let saved = SavedComposerInput {
        draft,
        quotes: Vec::new(),
        attachments: None,
    };
    let origin_draft_key = ctx.draft_key.get_untracked();
    let pending_materialization = target_conv_id
        .is_none()
        .then(|| ctx.materializer.claim_for_send(ctx.role, &scope))
        .flatten();
    let req = build_slash_command_request(&ctx, target_conv_id, parsed);
    let session_worktree_fields = capture_session_worktree_fields(&ctx, target_conv_id);
    ctx.composer.draft_text.set(String::new());
    ctx.composer.draft_sync.clear_now(true);
    let thread_at_send = begin_sent_message_reveal(&ctx, MessageDeliveryMode::Queue);
    ctx.sending_targets.maybe_update(|pending| {
        pending.insert((scope.clone(), origin_thread), MessageDeliveryMode::Queue)
            != Some(MessageDeliveryMode::Queue)
    });
    ctx.composer.open_popover.set(ComposerPopover::None);
    ctx.worktree_menu_open.set(false);
    ctx.branch_picker_open.set(false);
    spawn_local(async move {
        let (mut req, materialized_conv, outcome) = dispatch_slash_command_send(
            &ctx,
            &scope,
            origin_epoch,
            req,
            pending_materialization,
            session_worktree_fields,
        )
        .await;
        let origin = SendOrigin {
            scope: &scope,
            thread: origin_thread,
            epoch: origin_epoch,
            draft_key: origin_draft_key.as_ref(),
            materialized: materialized_conv,
            requested_harness: req.harness.take(),
            send_clear: None,
            thread_at_send,
        };
        handle_send_outcome(
            &ctx,
            origin,
            saved,
            outcome.map(|resp| DeliveredSend {
                conversation_id: resp.conversation.id,
                conversation: Some(resp.conversation),
                cleared_draft_revision: None,
            }),
            SendErrorDisplay::InlineCommandError,
        );
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendErrorDisplay {
    Toast,
    InlineCommandError,
}

struct SendConversationSelection<'a> {
    harness: Option<&'a HarnessId>,
    model: Option<&'a str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
}

enum EnsureSendConversation {
    Ready(Option<ManagerConversationDto>),
    Failed {
        materialized: Option<ManagerConversationDto>,
        error: ClientApiError,
    },
}

async fn ensure_send_conversation(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin_epoch: u64,
    conversation_id: &mut Option<i64>,
    selection: SendConversationSelection<'_>,
    pending_materialization: Option<MaterializationWaiter>,
    session_worktree_fields: Option<SessionWorktreeCreateArgs>,
) -> EnsureSendConversation {
    let mut materialized_conv = None;
    if let Some(waiter) = pending_materialization
        && let MaterializationOutcome::Created { conversation, .. } = waiter.await
    {
        let mut conversation = *conversation;
        *conversation_id = Some(conversation.id);
        if ctx.role == ChatSurfaceRole::CodingSession
            && let Some(pid) = scope.project_id()
            && let Some(fields) = &session_worktree_fields
            && let Some(patch_req) =
                worktree_reconciliation_request(&fields.choice, conversation.worktree_id.as_deref())
        {
            match api::update_session_worktree(pid, conversation.id, &patch_req).await {
                Ok(updated) => {
                    if patch_req.create_worktree {
                        fields.on_worktrees_changed.run(());
                    }
                    reset_pending_worktree_if_same_origin(ctx, pid, origin_epoch);
                    conversation = updated.conversation;
                }
                Err(error) => {
                    return EnsureSendConversation::Failed {
                        materialized: Some(conversation),
                        error,
                    };
                }
            }
        }
        materialized_conv = Some(conversation);
    }
    if ctx.role.requires_conversation_before_send() && conversation_id.is_none() {
        let (worktree_id, branch, create_worktree, on_worktrees_changed) =
            match session_worktree_fields {
                Some(fields) => (
                    fields.worktree_id,
                    fields.branch,
                    fields.create_worktree,
                    Some(fields.on_worktrees_changed),
                ),
                None => (None, None, false, None),
            };
        let create_req = CreateManagerConversationRequest {
            harness: selection.harness.cloned(),
            model: selection.model.map(str::to_owned),
            reasoning_effort: selection.reasoning_effort,
            worktree_id,
            branch,
            create_worktree,
        };
        match api::create_conversation(ctx.role, scope.project_id(), &create_req).await {
            Ok(created) => {
                if create_worktree && let Some(on_changed) = on_worktrees_changed {
                    on_changed.run(());
                }
                if let Some(pid) = scope.project_id() {
                    reset_pending_worktree_if_same_origin(ctx, pid, origin_epoch);
                }
                *conversation_id = Some(created.conversation.id);
                materialized_conv = Some(created.conversation);
            }
            Err(error) => {
                return EnsureSendConversation::Failed {
                    materialized: None,
                    error,
                };
            }
        }
    }
    EnsureSendConversation::Ready(materialized_conv)
}

fn capture_session_worktree_fields(
    ctx: &ActionCtx,
    target_conv_id: Option<i64>,
) -> Option<SessionWorktreeCreateArgs> {
    if ctx.role != ChatSurfaceRole::CodingSession || target_conv_id.is_some() {
        return None;
    }
    let sp = ctx.session_props?;
    let git_backed = sp.is_managed_git.try_get_untracked().unwrap_or(false);
    let is_local = sp.is_local_project.try_get_untracked().unwrap_or(false);
    let choice = ctx.pending_worktree.try_get_untracked().unwrap_or_default();
    let (worktree_id, branch, create_worktree) = sp
        .worktrees
        .try_with_untracked(|list| {
            choice.to_create_worktree_fields_for_project(git_backed, is_local, list)
        })
        .unwrap_or((None, None, false));
    Some(SessionWorktreeCreateArgs {
        choice,
        worktree_id,
        branch,
        create_worktree,
        on_worktrees_changed: sp.on_worktrees_changed,
    })
}

fn reset_pending_worktree_if_same_origin(ctx: &ActionCtx, pid: &str, origin_epoch: u64) {
    let same_project = ctx.thread.project_id.try_get_untracked().as_deref() == Some(pid);
    let same_epoch = ctx.thread_epoch.try_get_untracked() == Some(origin_epoch);
    if same_project && same_epoch && !ctx.pending_worktree.is_disposed() {
        ctx.pending_worktree.set(WorktreeChoice::Default);
    }
}

async fn dispatch_conversation_send(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin_epoch: u64,
    mut req: SendManagerMessageRequest,
    pending_materialization: Option<MaterializationWaiter>,
    session_worktree_fields: Option<SessionWorktreeCreateArgs>,
) -> (
    SendManagerMessageRequest,
    Option<ManagerConversationDto>,
    Result<beamshift_contracts::SendManagerMessageResponse, ClientApiError>,
) {
    let materialized_conv = match ensure_send_conversation(
        ctx,
        scope,
        origin_epoch,
        &mut req.conversation_id,
        SendConversationSelection {
            harness: req.harness.as_ref(),
            model: req.model.as_deref(),
            reasoning_effort: req.reasoning_effort,
        },
        pending_materialization,
        session_worktree_fields,
    )
    .await
    {
        EnsureSendConversation::Ready(conv) => conv,
        EnsureSendConversation::Failed {
            materialized,
            error,
        } => return (req, materialized, Err(error)),
    };
    let outcome = api::send_conversation_message(ctx.role, scope.project_id(), &req).await;
    (req, materialized_conv, outcome)
}

async fn dispatch_slash_command_send(
    ctx: &ActionCtx,
    scope: &ChatScope,
    origin_epoch: u64,
    mut req: SendSlashCommandRequest,
    pending_materialization: Option<MaterializationWaiter>,
    session_worktree_fields: Option<SessionWorktreeCreateArgs>,
) -> (
    SendSlashCommandRequest,
    Option<ManagerConversationDto>,
    Result<beamshift_contracts::SendSlashCommandResponse, ClientApiError>,
) {
    let materialized_conv = match ensure_send_conversation(
        ctx,
        scope,
        origin_epoch,
        &mut req.conversation_id,
        SendConversationSelection {
            harness: req.harness.as_ref(),
            model: req.model.as_deref(),
            reasoning_effort: req.reasoning_effort,
        },
        pending_materialization,
        session_worktree_fields,
    )
    .await
    {
        EnsureSendConversation::Ready(conv) => conv,
        EnsureSendConversation::Failed {
            materialized,
            error,
        } => return (req, materialized, Err(error)),
    };
    let outcome = api::send_slash_command(ctx.role, scope.project_id(), &req).await;
    (req, materialized_conv, outcome)
}

fn handle_send_outcome(
    ctx: &ActionCtx,
    mut origin: SendOrigin<'_>,
    saved: SavedComposerInput,
    outcome: Result<DeliveredSend, ClientApiError>,
    error_display: SendErrorDisplay,
) {
    let scope = origin.scope;
    let origin_thread = origin.thread;
    let live_scope = ctx.thread.scope.try_get_untracked().flatten();
    let same_scope = live_scope.as_ref() == Some(scope);
    if let Some(token) = origin.send_clear.take() {
        let clear_outcome =
            outcome
                .as_ref()
                .map_or(SendClearOutcome::NotSent, |sent| SendClearOutcome::Sent {
                    cleared_revision: sent.cleared_draft_revision,
                });
        ctx.composer
            .draft_sync
            .finish_send_clear(token, clear_outcome);
    }
    let send_key = (scope.clone(), origin_thread);
    if !ctx.sending_targets.is_disposed() {
        ctx.sending_targets
            .maybe_update(|pending| pending.remove(&send_key).is_some());
    }
    match outcome {
        Ok(DeliveredSend {
            conversation_id,
            conversation: outcome_dto,
            ..
        }) => {
            drop(saved);
            let resp_deleted = is_conversation_deleting_or_deleted(
                ctx.deleting_targets,
                ctx.deleted_conversations,
                scope,
                conversation_id,
            );
            if resp_deleted {
                return;
            }
            if let Some(persist_id) = plan_unmounted_send_persistence(
                scope,
                origin_thread.to_persisted(),
                live_scope.as_ref(),
                load_scope_target(ctx.role, scope),
                conversation_id,
            ) {
                set_scope_conversation_id(ctx.role, scope, Some(persist_id));
                return;
            }
            if !same_scope {
                return;
            }
            if !ctx.awaiting_run_snapshot.is_disposed() {
                ctx.awaiting_run_snapshot
                    .maybe_update(|pending| pending.insert((scope.clone(), conversation_id)));
            }
            if ctx.thread_epoch.try_get_untracked() == Some(origin.epoch) {
                set_scope_conversation_id(ctx.role, scope, Some(conversation_id));
                let created_dto = outcome_dto.or_else(|| origin.materialized.take());
                if !ctx.set_snapshot.is_disposed() {
                    ctx.set_snapshot.update(|snap| {
                        seed_optimistic_sent_conversation(
                            snap,
                            scope,
                            origin_thread,
                            conversation_id,
                            created_dto,
                        );
                    });
                }
                let active_conversation_id = ctx
                    .thread
                    .active_conversation
                    .try_with_untracked(|conv| conv.as_ref().map(|item| item.id))
                    .flatten();
                if !show_sent_conversation(
                    ctx.thread_target,
                    ctx.thread_epoch,
                    active_conversation_id,
                    conversation_id,
                ) {
                    return;
                }
                if let Some(at_send) = origin.thread_at_send {
                    await_sent_message_reveal(ctx, at_send, conversation_id);
                }
            }
            if ctx.set_local_refresh.is_disposed() {
                return;
            }
            ctx.set_local_refresh
                .update(|rev| *rev = rev.wrapping_add(1));
        }
        Err(err) => {
            handle_send_error(ctx, origin, same_scope, saved, &err, error_display);
        }
    }
}

fn build_retry_plan_after_restore(
    ctx: &ActionCtx,
    origin: &SendOrigin<'_>,
    still_on_origin: bool,
    restored_conv_id: Option<i64>,
    saved_retry: (String, Vec<String>, Vec<String>),
) -> SendAuthRetryPlan {
    let post_restore_thread = if still_on_origin {
        ctx.thread_target
            .try_get_untracked()
            .unwrap_or(origin.thread)
    } else if let Some(cid) = restored_conv_id {
        ThreadTarget::Selected(cid)
    } else {
        origin.thread
    };
    let post_restore_epoch = if still_on_origin {
        ctx.thread_epoch.try_get_untracked().unwrap_or(origin.epoch)
    } else {
        origin.epoch
    };
    let post_restore_conv_id = restored_conv_id.or_else(|| match post_restore_thread {
        ThreadTarget::Selected(cid) => Some(cid),
        ThreadTarget::Latest | ThreadTarget::NewChat => {
            origin.draft_key.and_then(|key| key.conversation_id)
        }
    });
    let (draft, quotes, attachment_ids) = saved_retry;
    SendAuthRetryPlan {
        scope: origin.scope.clone(),
        thread: post_restore_thread,
        epoch: post_restore_epoch,
        conversation_id: post_restore_conv_id,
        draft,
        quotes,
        attachment_ids,
        harness: origin
            .requested_harness
            .clone()
            .or_else(|| ctx.model.harness.try_get_untracked().flatten()),
        model: ctx
            .model
            .model_id
            .try_get_untracked()
            .filter(|id| !id.is_empty()),
        reasoning_effort: ctx
            .model
            .effort
            .try_get_untracked()
            .filter(|level| *level != ReasoningEffortLevel::Unknown),
    }
}

fn handle_send_error(
    ctx: &ActionCtx,
    mut origin: SendOrigin<'_>,
    same_scope: bool,
    saved: SavedComposerInput,
    err: &ClientApiError,
    error_display: SendErrorDisplay,
) {
    let still_on_origin = same_scope
        && if origin.materialized.is_some() {
            ctx.thread_epoch.try_get_untracked() == Some(origin.epoch)
        } else {
            ctx.draft_key.try_get_untracked().flatten().as_ref() == origin.draft_key
        };
    let origin_deleted = origin
        .draft_key
        .and_then(|key| key.conversation_id.map(|cid| (&key.scope, cid)))
        .is_some_and(|(key_scope, cid)| {
            is_conversation_deleting_or_deleted(
                ctx.deleting_targets,
                ctx.deleted_conversations,
                key_scope,
                cid,
            )
        });
    let restored_conv_id = origin.materialized.as_ref().map(|conv| conv.id);
    let saved_retry = (
        saved.draft.clone(),
        saved.quotes.clone(),
        saved
            .attachments
            .as_ref()
            .map(crate::staged_attachments::StagedSendAttachments::attachment_ids)
            .unwrap_or_default(),
    );
    let verify_key = if origin_deleted {
        if let Some(attachments) = saved.attachments {
            attachments.discard_on_server();
        }
        None
    } else if let Some(created) = origin.materialized.take() {
        Some(restore_failed_send_into_materialized(
            ctx,
            &origin,
            same_scope,
            still_on_origin,
            created,
            saved,
        ))
    } else {
        restore_failed_send_draft(
            ctx.role,
            &ctx.composer,
            still_on_origin,
            origin.draft_key,
            saved,
        )
    };
    if err.is_server_code(404, "attachment_not_found")
        && let Some(key) = verify_key
    {
        ctx.composer.attachments.verify_bucket_attachments(&key);
    }
    if still_on_origin
        && !origin_deleted
        && error_display == SendErrorDisplay::InlineCommandError
        && !ctx.composer.dismissed_slash_draft.is_disposed()
        && let Some(restored) = ctx.composer.draft_text.try_get_untracked()
        && !restored.is_empty()
    {
        ctx.composer.dismissed_slash_draft.set(Some(restored));
    }
    if same_scope
        && !origin_deleted
        && !ctx.sending_targets.is_disposed()
        && !ctx.consent.is_some_and(|consent_ctx| {
            consent_ctx.handle_consent_required_error(err, origin.requested_harness.clone(), None)
        })
        && !ctx.harness_auth.is_some_and(|auth_ctx| {
            let plan = build_retry_plan_after_restore(
                ctx,
                &origin,
                still_on_origin,
                restored_conv_id,
                saved_retry.clone(),
            );
            let model_hint = plan.model.clone();
            let retry_cb = build_send_auth_retry_callback(ctx, auth_ctx, plan);
            auth_ctx.handle_auth_required_error(err, model_hint, Some(retry_cb))
        })
    {
        match error_display {
            SendErrorDisplay::InlineCommandError
                if still_on_origin && !ctx.composer.command_error.is_disposed() =>
            {
                ctx.composer.command_error.set(Some(err.to_string()));
            }
            SendErrorDisplay::Toast | SendErrorDisplay::InlineCommandError => {
                ctx.show_toast.run((err.to_string(), true));
            }
        }
    }
}

struct SendAuthRetryPlan {
    scope: ChatScope,
    thread: ThreadTarget,
    epoch: u64,
    conversation_id: Option<i64>,
    draft: String,
    quotes: Vec<String>,
    attachment_ids: Vec<String>,
    harness: Option<HarnessId>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffortLevel>,
}

fn dispatch_detached_auth_retry(
    role: ChatSurfaceRole,
    auth_ctx: HarnessAuthCtx,
    show_toast: Callback<(String, bool)>,
    plan: SendAuthRetryPlan,
) {
    let set_url_state = auth_ctx.set_url_state();
    spawn_local(async move {
        let mut target_conv_id = plan.conversation_id;
        if role.requires_conversation_before_send() && target_conv_id.is_none() {
            let create_req = CreateManagerConversationRequest {
                harness: plan.harness.clone(),
                model: plan.model.clone(),
                reasoning_effort: plan.reasoning_effort,
                worktree_id: None,
                branch: None,
                create_worktree: false,
            };
            match api::create_conversation(role, plan.scope.project_id(), &create_req).await {
                Ok(created) => target_conv_id = Some(created.conversation.id),
                Err(err) => {
                    show_toast.run((err.to_string(), true));
                    return;
                }
            }
        }
        let outcome = if let Some(parsed) = parse_slash_command_input(&plan.draft) {
            let req = SendSlashCommandRequest {
                conversation_id: target_conv_id,
                name: parsed.name,
                args: parsed.args,
                harness: plan.harness.clone(),
                model: plan.model.clone(),
                reasoning_effort: plan.reasoning_effort,
            };
            api::send_slash_command(role, plan.scope.project_id(), &req)
                .await
                .map(|resp| resp.conversation.id)
        } else {
            let content = compose_message_content(&plan.quotes, &plan.draft);
            if content.trim().is_empty() && plan.attachment_ids.is_empty() {
                show_toast.run((String::from("Signed in."), false));
                return;
            }
            let draft_target_id = Some(chat_draft_target_id(target_conv_id));
            let req = SendManagerMessageRequest {
                conversation_id: target_conv_id,
                content,
                harness: plan.harness.clone(),
                model: plan.model.clone(),
                reasoning_effort: plan.reasoning_effort,
                attachment_ids: plan.attachment_ids.clone(),
                delivery_mode: MessageDeliveryMode::Queue,
                draft_target_id,
                draft_revision: Some(0),
            };
            api::send_conversation_message(role, plan.scope.project_id(), &req)
                .await
                .map(|resp| resp.conversation_id)
        };
        match outcome {
            Ok(sent_conv_id) => {
                delete_server_draft_bg(
                    DraftSyncTarget::for_chat(role, plan.scope.project_id(), target_conv_id),
                    None,
                );
                set_scope_conversation_id(role, &plan.scope, Some(sent_conv_id));
                if !set_url_state.is_disposed() {
                    let scope = plan.scope.clone();
                    set_url_state.update(|current| match (role, scope) {
                        (ChatSurfaceRole::Manager, ChatScope::Project(pid)) => {
                            current.open_project_manager_chat(
                                pid,
                                ChatRouteTarget::Selected(sent_conv_id),
                            );
                        }
                        (ChatSurfaceRole::CodingSession, ChatScope::Project(pid)) => {
                            current.open_project_headless_chat(pid, Some(sent_conv_id));
                        }
                        (ChatSurfaceRole::ScratchSession, ChatScope::Scratch) => {
                            current
                                .open_scratch_chat_target(ChatRouteTarget::Selected(sent_conv_id));
                        }
                        _ => {}
                    });
                }
                auth_ctx.bump_ledger_rev();
            }
            Err(err) => {
                if !auth_ctx.handle_auth_required_error(&err, plan.model.clone(), None) {
                    show_toast.run((err.to_string(), true));
                }
            }
        }
    });
}

fn build_send_auth_retry_callback(
    ctx: &ActionCtx,
    auth_ctx: HarnessAuthCtx,
    plan: SendAuthRetryPlan,
) -> AuthRetryAction {
    let retry_ctx = *ctx;
    let role = ctx.role;
    let show_toast = ctx.show_toast;
    std::rc::Rc::new(move || {
        let plan = SendAuthRetryPlan {
            scope: plan.scope.clone(),
            thread: plan.thread,
            epoch: plan.epoch,
            conversation_id: plan.conversation_id,
            draft: plan.draft.clone(),
            quotes: plan.quotes.clone(),
            attachment_ids: plan.attachment_ids.clone(),
            harness: plan.harness.clone(),
            model: plan.model.clone(),
            reasoning_effort: plan.reasoning_effort,
        };
        let Some(live_scope) = retry_ctx.thread.scope.try_get_untracked().flatten() else {
            dispatch_detached_auth_retry(role, auth_ctx, show_toast, plan);
            return;
        };
        let live_epoch = retry_ctx.thread_epoch.try_get_untracked();
        if live_scope != plan.scope || live_epoch != Some(plan.epoch) {
            show_toast.run((String::from("Signed in."), false));
            return;
        }
        let draft = retry_ctx
            .composer
            .draft_text
            .try_get_untracked()
            .unwrap_or_default();
        let quotes = retry_ctx
            .composer
            .quotes
            .try_get_untracked()
            .unwrap_or_default();
        let target_conv_id = retry_ctx
            .thread
            .active_conversation
            .try_get_untracked()
            .flatten()
            .map(|conv| conv.id)
            .or(plan.conversation_id);
        if let Some(parsed) = parse_slash_command_input(&draft) {
            dispatch_slash_command_from_composer(
                &retry_ctx,
                plan.scope,
                plan.thread,
                plan.epoch,
                target_conv_id,
                draft,
                parsed,
            );
        } else if !draft.trim().is_empty()
            || !quotes.is_empty()
            || retry_ctx.composer.attachments.has_ready_untracked()
        {
            dispatch_message_from_composer(
                &retry_ctx,
                plan.scope,
                plan.thread,
                plan.epoch,
                target_conv_id,
                ComposerMessageInput {
                    draft,
                    quotes,
                    delivery_mode: MessageDeliveryMode::Queue,
                },
            );
        }
    })
}

fn restore_failed_send_into_materialized(
    ctx: &ActionCtx,
    origin: &SendOrigin<'_>,
    same_scope: bool,
    still_on_origin: bool,
    created: ManagerConversationDto,
    saved: SavedComposerInput,
) -> ChatDraftKey {
    if still_on_origin {
        restore_failed_send_into_materialized_in_view(ctx, origin.scope, created, saved)
    } else {
        restore_failed_send_into_materialized_detached(ctx, origin, same_scope, created, saved)
    }
}

fn restore_failed_send_into_materialized_in_view(
    ctx: &ActionCtx,
    scope: &ChatScope,
    created: ManagerConversationDto,
    saved: SavedComposerInput,
) -> ChatDraftKey {
    let created_id = created.id;
    let from_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), None);
    let target_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), Some(created_id));

    let live_draft = ctx
        .composer
        .draft_text
        .try_get_untracked()
        .unwrap_or_default();
    let target_draft = merge_failed_send_draft(&saved.draft, &live_draft);
    let live_quotes = ctx.composer.quotes.try_get_untracked().unwrap_or_default();
    let target_quotes = merge_draft_quotes(&saved.quotes, &live_quotes);
    let mut restored_attachment_ids = saved
        .attachments
        .as_ref()
        .map(crate::staged_attachments::StagedSendAttachments::attachment_ids)
        .unwrap_or_default();
    for id in ctx.composer.attachments.ready_attachment_ids_untracked() {
        if !restored_attachment_ids.contains(&id) {
            restored_attachment_ids.push(id);
        }
    }
    delete_server_draft_bg(
        DraftSyncTarget::for_chat(ctx.role, scope.project_id(), None),
        None,
    );
    let restored_snapshot = DraftSnapshot {
        body: target_draft.clone(),
        title: None,
        attachment_ids: restored_attachment_ids,
        quotes: quotes_to_dtos(&target_quotes),
    };
    if !restored_snapshot.is_empty() {
        merge_and_persist_server_draft_bg(
            DraftSyncTarget::for_chat(ctx.role, scope.project_id(), Some(created_id)),
            restored_snapshot,
            true,
        );
    }

    ctx.composer
        .attachments
        .migrate_chat_bucket(&from_chat_key, &target_chat_key, true, true);
    if let Some(staged) = saved.attachments {
        ctx.composer
            .attachments
            .restore_after_failed_send_for(&target_chat_key, staged);
    }

    set_scope_conversation_id(ctx.role, scope, Some(created_id));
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
    if !target_quotes.is_empty() {
        drop(ctx.composer.quotes.try_set(target_quotes));
    }
    target_chat_key
}

fn restore_failed_send_into_materialized_detached(
    ctx: &ActionCtx,
    origin: &SendOrigin<'_>,
    same_scope: bool,
    created: ManagerConversationDto,
    saved: SavedComposerInput,
) -> ChatDraftKey {
    let scope = origin.scope;
    let created_id = created.id;
    let from_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), None);
    let target_chat_key = ChatDraftKey::new(ctx.role, scope.project_id(), Some(created_id));

    let clear_new_chat_slot =
        !same_scope || ctx.thread_target.try_get_untracked() != Some(ThreadTarget::NewChat);
    let restored_attachment_ids = saved
        .attachments
        .as_ref()
        .map(crate::staged_attachments::StagedSendAttachments::attachment_ids)
        .unwrap_or_default();
    let restored_snapshot = DraftSnapshot {
        body: saved.draft,
        title: None,
        attachment_ids: restored_attachment_ids,
        quotes: quotes_to_dtos(&saved.quotes),
    };
    if !restored_snapshot.is_empty() {
        merge_and_persist_server_draft_bg(
            DraftSyncTarget::for_chat(ctx.role, scope.project_id(), Some(created_id)),
            restored_snapshot,
            true,
        );
    }
    if clear_new_chat_slot {
        delete_server_draft_bg(
            DraftSyncTarget::for_chat(ctx.role, scope.project_id(), None),
            None,
        );
        ctx.composer
            .attachments
            .migrate_chat_bucket(&from_chat_key, &target_chat_key, true, false);
    }
    if let Some(staged) = saved.attachments {
        ctx.composer
            .attachments
            .restore_after_failed_send_for(&target_chat_key, staged);
    }
    if same_scope {
        if !ctx.set_snapshot.is_disposed() {
            ctx.set_snapshot.update(|snap| {
                append_conversation_to_snapshot(snap, created);
            });
        }
        if !ctx.set_local_refresh.is_disposed() {
            ctx.set_local_refresh
                .update(|rev| *rev = rev.wrapping_add(1));
        }
    } else if load_scope_target(ctx.role, scope) == origin.thread.to_persisted() {
        set_scope_conversation_id(ctx.role, scope, Some(created_id));
    }
    target_chat_key
}

fn restore_failed_send_draft(
    role: ChatSurfaceRole,
    composer: &ComposerSignals,
    still_on_origin: bool,
    origin_draft_key: Option<&DraftKey>,
    saved: SavedComposerInput,
) -> Option<ChatDraftKey> {
    if still_on_origin {
        if let Some(cur_draft) = composer.draft_text.try_get_untracked() {
            let merged = merge_failed_send_draft(&saved.draft, &cur_draft);
            if merged != cur_draft {
                drop(composer.draft_text.try_set(merged));
            }
        }
        if let Some(cur_quotes) = composer.quotes.try_get_untracked() {
            let merged_quotes = merge_draft_quotes(&saved.quotes, &cur_quotes);
            if merged_quotes != cur_quotes {
                drop(composer.quotes.try_set(merged_quotes));
            }
        }
        if let Some(staged) = saved.attachments {
            if let Some(key) = origin_draft_key {
                let chat_key = key.to_chat_key(role);
                composer
                    .attachments
                    .restore_after_failed_send_for(&chat_key, staged);
                return Some(chat_key);
            }
            staged.discard_on_server();
        }
        return origin_draft_key.map(|key| key.to_chat_key(role));
    }

    if let Some(key) = origin_draft_key {
        let chat_key = key.to_chat_key(role);
        let attachment_ids = saved
            .attachments
            .as_ref()
            .map(crate::staged_attachments::StagedSendAttachments::attachment_ids)
            .unwrap_or_default();
        let restored = DraftSnapshot {
            body: saved.draft,
            title: None,
            attachment_ids,
            quotes: quotes_to_dtos(&saved.quotes),
        };
        if !restored.is_empty() {
            merge_and_persist_server_draft_bg(
                DraftSyncTarget::for_chat(role, key.scope.project_id(), key.conversation_id),
                restored,
                true,
            );
        }
        if let Some(staged) = saved.attachments {
            composer
                .attachments
                .restore_after_failed_send_for(&chat_key, staged);
        }
        return Some(chat_key);
    }
    if let Some(staged) = saved.attachments {
        staged.discard_on_server();
    }
    None
}

#[derive(Clone, Copy)]
enum QueuedAction {
    Withdraw,
    Steer,
}

fn build_queued_action_callback(
    action: QueuedAction,
    role: ChatSurfaceRole,
    thread: ThreadSignals,
    busy_blocks: RwSignal<HashSet<i64>>,
    set_local_refresh: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
) -> Callback<i64> {
    Callback::new(move |block_id: i64| {
        if busy_blocks.with_untracked(|set| set.contains(&block_id)) {
            return;
        }
        let Some(conv) = thread.active_conversation.get_untracked() else {
            return;
        };
        let Some(scope) = thread.scope.get_untracked() else {
            return;
        };
        busy_blocks.maybe_update(|set| set.insert(block_id));
        spawn_local(async move {
            let outcome = match action {
                QueuedAction::Withdraw => {
                    api::withdraw_conversation_queued_message(
                        role,
                        scope.project_id(),
                        conv.id,
                        block_id,
                    )
                    .await
                }
                QueuedAction::Steer => {
                    api::steer_conversation_queued_message(
                        role,
                        scope.project_id(),
                        conv.id,
                        block_id,
                    )
                    .await
                }
            };
            if !busy_blocks.is_disposed() {
                busy_blocks.maybe_update(|set| set.remove(&block_id));
            }
            if thread.scope.try_get_untracked().flatten().as_ref() != Some(&scope) {
                return;
            }
            match outcome {
                Ok(()) => {
                    if set_local_refresh.is_disposed() {
                        return;
                    }
                    set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                }
                Err(err)
                    if matches!(action, QueuedAction::Steer)
                        && (err.is_server_code(409, "no_active_turn")
                            || err.is_server_code(409, "turn_starting")) =>
                {
                    if !set_local_refresh.is_disposed() {
                        set_local_refresh.update(|rev| *rev = rev.wrapping_add(1));
                    }
                    show_toast.run((err.to_string(), false));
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

#[component]
fn ScrollableThreadPane(
    role: ChatSurfaceRole,
    scroll_ref: NodeRef<Div>,
    active_project: Memo<Option<ProjectRecord>>,
    thread: ThreadSignals,
    thread_epoch: RwSignal<u64>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    at_bottom_follow: RwSignal<bool>,
    sent_message_reveal: RwSignal<SentMessageReveal>,
    direct_scroll_seq: StoredValue<u64>,
    quotes: RwSignal<Vec<String>>,
    quote_popover: RwSignal<Option<QuoteSelection>>,
    spine_ui: SpineUiState,
    spine_callbacks: SpineCallbacks,
    recovering_mode: Memo<Option<RecoverManagerTurnMode>>,
    subagent_spine_ctx: SubagentSpineContext,
    older_blocks: OlderBlocksPaneProps,
    on_retry: Callback<()>,
    on_edit_project: Option<Callback<ProjectRecord>>,
) -> impl IntoView {
    let thread_ref = NodeRef::<Div>::new();

    let scroll_key = Memo::new(move |_| {
        let scope = thread.scope.get()?;
        let cid = thread
            .active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id))?;
        let scope_key = scope.project_id().unwrap_or("scratch");
        Some(format!("chat:{}:{scope_key}:{cid}", role.route_segment()))
    });
    let scroll_ready = Memo::new(move |_| {
        !thread.is_loading_active_chat.get()
            && thread.active_chat_load_error.with(Option::is_none)
            && thread.has_messages.get()
    });
    let loaded_block_count = Memo::new(move |_| thread.blocks.with(Vec::len));
    let is_far_from_bottom = RwSignal::new(false);
    let sync_follow_to_position = Callback::new(move |()| {
        if let Some(el) = scroll_ref.try_get_untracked().flatten()
            && !at_bottom_follow.is_disposed()
        {
            let viewport = ThreadViewport::measure(el.as_ref());
            at_bottom_follow.set(viewport.is_at_bottom());
            is_far_from_bottom.set(viewport.needs_jump_button());
        }
    });

    let scroll_restore = setup_paginated_scroll_restore(
        Callback::new(move |()| {
            scroll_ref
                .try_get_untracked()
                .flatten()
                .map(|el| -> Element {
                    let elem: &Element = el.as_ref();
                    elem.clone()
                })
        }),
        scroll_key,
        scroll_ready,
        ScrollRestoreAxis::BottomAnchored,
        Some(Callback::new(
            move |outcome: ScrollRestoreOutcome| match outcome {
                ScrollRestoreOutcome::SettlingAtDefault => {
                    if !at_bottom_follow.is_disposed() {
                        at_bottom_follow.set(true);
                        is_far_from_bottom.set(false);
                    }
                }
                ScrollRestoreOutcome::Restoring(_) => sync_follow_to_position.run(()),
                ScrollRestoreOutcome::Restored(_) => {
                    sync_follow_to_position.run(());
                    older_blocks.on_seed_restored_viewport.run(());
                }
                ScrollRestoreOutcome::SettledAtDefault => {
                    if !at_bottom_follow.is_disposed() {
                        at_bottom_follow.set(true);
                        is_far_from_bottom.set(false);
                    }
                    older_blocks.on_seed_restored_viewport.run(());
                }
            },
        )),
        ScrollRestorePagination {
            has_more_before: thread.has_more_before,
            loading_older_blocks: older_blocks.loading,
            loaded_block_count,
            on_request_older_page: older_blocks.on_load_manual,
        },
    );

    let scroll_to_bottom = move || {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        scroll_restore.on_user_interact();
        older_blocks.on_reset_motion.run(());
        scroll_element_to_bottom(el.as_ref());
        at_bottom_follow.set(true);
        is_far_from_bottom.set(false);
        scroll_restore.flush();
        older_blocks.on_seed_restored_viewport.run(());
    };

    let follow_tracker = StoredValue::new(BottomFollowTracker::default());
    let reset_on_thread_switch = Effect::new(move |prev: Option<(u64, Option<i64>, bool)>| {
        let current = (
            thread_epoch.get(),
            thread
                .active_conversation
                .with(|conv| conv.as_ref().map(|item| item.id)),
            thread.is_loading_active_chat.get(),
        );
        if let Some((prev_epoch, prev_cid, prev_loading)) = prev {
            let entered_loading = !prev_loading && current.2;
            let switched = prev_epoch != current.0 || prev_cid != current.1 || entered_loading;
            if switched {
                scroll_restore.cancel_pending_save();
                follow_tracker.set_value(BottomFollowTracker::default());
                older_blocks.on_thread_switch.run(());
                if let Some(el) = scroll_ref.get_untracked() {
                    scroll_element_to_bottom(el.as_ref());
                }
                if !at_bottom_follow.get_untracked() {
                    at_bottom_follow.set(true);
                }
                is_far_from_bottom.set(false);
            }
        }
        current
    });

    let sync_follow = Callback::new(move |is_dragging: bool| {
        let Some(el) = scroll_ref.try_get_untracked().flatten() else {
            return;
        };
        let viewport = ThreadViewport::measure(el.as_ref());
        if scroll_restore.is_restoring() || !scroll_ready.try_get_untracked().unwrap_or(false) {
            follow_tracker
                .try_update_value(|tracker| tracker.record_without_following(viewport))
                .unwrap_or_default();
            return;
        }
        let was_following = at_bottom_follow.try_get_untracked() == Some(true);
        let Some(step) = follow_tracker
            .try_update_value(|tracker| tracker.observe(viewport, was_following, is_dragging))
        else {
            return;
        };
        if step.scroll_to_bottom {
            scroll_element_to_bottom(el.as_ref());
        }
        if step.is_following != was_following {
            at_bottom_follow.set(step.is_following);
        }
        let is_far = !step.scroll_to_bottom && viewport.needs_jump_button();
        if is_far_from_bottom.try_get_untracked() == Some(!is_far) {
            is_far_from_bottom.set(is_far);
        }
        if !step.is_following && step.content_resized {
            scroll_restore.on_content_resized();
        }
    });
    let drag = ThreadDrag::new(Callback::new(move |()| {
        request_animation_frame(move || {
            if !follow_tracker.is_disposed() {
                sync_follow.run(false);
            }
        });
    }));
    observe_thread_resize(scroll_ref, move || {
        sync_follow.run(drag.is_active());
        if !scroll_restore.is_restoring() && scroll_ready.try_get_untracked().unwrap_or(false) {
            older_blocks.on_resize.run(());
        }
    });

    let autofill_on_history_available = Effect::new(move |_| {
        let ready = scroll_ready.get();
        let has_more = thread.has_more_before.get();
        if !ready || !has_more || scroll_restore.is_restoring() {
            return;
        }
        request_animation_frame(move || {
            if !scroll_restore.is_restoring()
                && scroll_ready.try_get_untracked().unwrap_or(false)
                && thread.has_more_before.try_get_untracked().unwrap_or(false)
            {
                older_blocks.on_resize.run(());
            }
        });
    });

    let reveal_sent_message = Effect::new(move |_| {
        let reveal = sent_message_reveal.get();
        if reveal == SentMessageReveal::Idle {
            return;
        }
        let active_id = thread
            .active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id));
        let step = thread.blocks.with(|blocks| {
            thread
                .streaming_tails
                .with(|tails| reveal.clone().advance(active_id, blocks, tails))
        });
        if step.next != reveal {
            sent_message_reveal.set(step.next);
        }
        if step.scroll_to_bottom {
            request_animation_frame(move || {
                if !drag.is_active() {
                    scroll_to_bottom();
                }
            });
        }
    });

    let on_direct_scroll_input = move || {
        if scroll_restore.is_restoring() {
            sync_follow_to_position.run(());
        }
        scroll_restore.on_user_interact();
        direct_scroll_seq.update_value(|seq| *seq = seq.wrapping_add(1));
        if sent_message_reveal.get_untracked() != SentMessageReveal::Idle {
            sent_message_reveal.set(SentMessageReveal::Idle);
        }
    };

    on_cleanup(move || {
        reset_on_thread_switch.stop();
        autofill_on_history_available.stop();
        reveal_sent_message.stop();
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
                class="absolute inset-0 flex flex-col overflow-y-auto overflow-x-hidden overscroll-contain [overflow-anchor:none]"
                on:wheel=move |event| {
                    on_direct_scroll_input();
                    older_blocks.on_wheel_delta_y.run(event.delta_y());
                }
                on:touchstart=move |event| {
                    drag.begin_touch(&event);
                    on_direct_scroll_input();
                }
                on:pointerdown=move |event| {
                    drag.begin_pointer(&event);
                    on_direct_scroll_input();
                }
                on:keydown=move |event| {
                    if scrolls_thread_with_key(&event) {
                        on_direct_scroll_input();
                    }
                }
                on:scroll=move |_| {
                    quote_popover.set(None);
                    if scroll_restore.is_restoring() || !scroll_ready.get_untracked() {
                        return;
                    }
                    scroll_restore.on_scroll();
                    sync_follow.run(drag.is_active());
                    older_blocks.on_scroll.run(());
                }
                on:mouseup=move |_| update_quote_selection.run(())
                on:keyup=move |_| update_quote_selection.run(())
            >
                <div class="min-w-0 w-full min-h-full flex-none flex flex-col">
                    <Show
                        when=move || {
                            !thread.is_loading_active_chat.get()
                                && thread.active_chat_load_error.with(Option::is_none)
                                && (thread.has_messages.get()
                                    || thread.active_conversation.with(|conv| {
                                        conv.as_ref().is_some_and(|c| c.imported_origin.is_some())
                                    }))
                        }
                        fallback=move || {
                            view! {
                                <Show
                                    when=move || thread.is_loading_active_chat.get()
                                    fallback=move || {
                                        view! {
                                            {move || match thread.active_chat_load_error.get() {
                                                Some(error) => view! {
                                                    <ChatLoadErrorState
                                                        error=error
                                                        on_retry=on_retry
                                                    />
                                                }
                                                .into_any(),
                                                None => view! {
                                                    <ChatEmptyState
                                                        role=role
                                                        active_project=active_project
                                                        on_edit_project=on_edit_project
                                                    />
                                                }
                                                .into_any(),
                                            }}
                                        }
                                    }
                                >
                                    <ChatLoadingState />
                                </Show>
                            }
                        }
                    >
                        <div node_ref=thread_ref class="min-w-0">
                            <Show when=move || thread.has_more_before.get()>
                                <div class="w-[min(780px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto pt-4">
                                    <div class="min-h-[44px] flex items-center justify-center">
                                    {move || {
                                        if older_blocks.loading.get() {
                                            view! {
                                                <div
                                                    class="w-full max-w-[260px] flex flex-col items-center gap-2 py-1"
                                                    role="status"
                                                    aria-live="polite"
                                                >
                                                    <div
                                                        class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} w-full rounded-full")
                                                        aria-hidden="true"
                                                    ></div>
                                                    <span class="bs-shimmer-live text-[12px] font-medium">
                                                        "Loading earlier messages\u{2026}"
                                                    </span>
                                                </div>
                                            }
                                            .into_any()
                                        } else if let Some(error_msg) = older_blocks.error.get() {
                                            let error_title = error_msg.clone();
                                            view! {
                                                <div
                                                    class="bs-rim-left w-full max-w-[460px] px-3.5 py-2.5 flex flex-wrap items-center justify-between gap-2.5 text-[12px]"
                                                    data-tone=RimTone::Failed.as_data_tone()
                                                    role="alert"
                                                    on:pointermove=move |event| {
                                                        crate::dom_events::update_rim_pointer(&event);
                                                    }
                                                >
                                                    <div class="flex items-center gap-2 min-w-0 flex-1">
                                                        <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none" />
                                                        <span class="text-text-muted truncate" title=error_title>
                                                            {error_msg}
                                                        </span>
                                                    </div>
                                                    <button
                                                        type="button"
                                                        class=format!("{BTN} h-7 min-h-7 px-2.5 rounded-full text-[12px] flex-none")
                                                        on:click=move |event| {
                                                            event.stop_propagation();
                                                            older_blocks.on_load_manual.run(());
                                                        }
                                                    >
                                                        <IconRefreshCw class="!w-3 !h-3" />
                                                        <span>"Retry loading earlier messages"</span>
                                                    </button>
                                                </div>
                                            }
                                            .into_any()
                                        } else {
                                            ().into_any()
                                        }
                                    }}
                                    </div>
                                </div>
                            </Show>
                            {move || {
                                (!thread.has_more_before.get())
                                    .then(|| {
                                        thread.active_conversation.with(|conv| {
                                            conv.as_ref().and_then(|c| c.imported_origin.clone())
                                        })
                                    })
                                    .flatten()
                                    .map(|origin| {
                                        let label = format_imported_origin_banner(&origin);
                                        view! {
                                            <div class="w-[min(780px,calc(100%-48px))] max-md:w-[calc(100%-24px)] mx-auto pt-4 pb-1">
                                                <div
                                                    class="bs-rim-left inline-flex items-center gap-[7px] px-2.5 py-[5px] rounded-[8px] text-[12px] leading-[1.4] text-text"
                                                    data-tone=RimTone::Info.as_data_tone()
                                                    on:pointermove=move |event| {
                                                        crate::dom_events::update_rim_pointer(&event);
                                                    }
                                                >
                                                    <IconTerminal class="!w-[13px] !h-[13px] text-info flex-none" />
                                                    <span>{label}</span>
                                                </div>
                                            </div>
                                        }
                                    })
                            }}
                            <ManagerThreadView
                                role=role
                                blocks=thread.blocks
                                streaming_tails=thread.streaming_tails
                                active_working=thread.active_working
                                run_status=thread.run_status
                                project_id=thread.project_id
                                project_root=project_root
                                worktree_id=worktree_id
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
            </div>

            <ScrollToLatestButton
                visible=Signal::derive(move || {
                    !thread.is_loading_active_chat.get()
                        && thread.active_chat_load_error.with(Option::is_none)
                        && thread.has_messages.get()
                        && is_far_from_bottom.get()
                        && !at_bottom_follow.get()
                })
                on_click=Callback::new(move |()| scroll_to_bottom())
            />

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
fn ChatLoadingState() -> impl IntoView {
    view! {
        <div
            class="flex-1 w-[min(680px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto flex flex-col items-center justify-center py-10"
            role="status"
            aria-live="polite"
        >
            <div class="w-full max-w-[340px] flex flex-col items-center gap-3.5">
                <div class="w-full flex flex-col gap-2" aria-hidden="true">
                    <span class="self-end w-[52%] h-3 rounded-full bg-active motion-safe:animate-pulse"></span>
                    <span class="w-[86%] h-2.5 rounded-full bg-hover motion-safe:animate-pulse"></span>
                    <span class="w-[68%] h-2.5 rounded-full bg-hover motion-safe:animate-pulse"></span>
                </div>
                <div
                    class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} rounded-full")
                    aria-hidden="true"
                ></div>
                <span class="bs-shimmer-live text-[12.5px] font-medium">"Loading chat…"</span>
            </div>
        </div>
    }
}

#[component]
fn ChatLoadErrorState(error: String, on_retry: Callback<()>) -> impl IntoView {
    view! {
        <div
            class="flex-1 w-[min(520px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto flex flex-col items-center justify-center py-10"
            role="alert"
        >
            <div
                class="bs-rim-left w-full p-4 flex flex-col gap-3 text-[12.5px]"
                data-tone=RimTone::Failed.as_data_tone()
                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
            >
                <div class="flex items-start gap-2.5">
                    <IconAlertCircle class="!w-4 !h-4 text-danger-text flex-none mt-0.5" />
                    <div class="min-w-0 flex-1 flex flex-col gap-1">
                        <span class="font-semibold text-text-strong">"Could not load chat"</span>
                        <span class="font-mono text-[11.5px] text-text-muted [overflow-wrap:anywhere]">
                            {error}
                        </span>
                    </div>
                </div>
                <div class="pl-[26px]">
                    <button
                        type="button"
                        class=BTN
                        on:click=move |_| on_retry.run(())
                    >
                        <IconRefreshCw class="!w-3.5 !h-3.5" />
                        <span>"Retry"</span>
                    </button>
                </div>
            </div>
        </div>
    }
}

#[component]
fn ChatEmptyState(
    role: ChatSurfaceRole,
    active_project: Memo<Option<ProjectRecord>>,
    on_edit_project: Option<Callback<ProjectRecord>>,
) -> impl IntoView {
    view! {
        <div class="flex-1 w-[min(680px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto flex flex-col items-center justify-center text-center gap-3 py-10">
            <div
                class="w-11 h-11 rounded-xl bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text"
                aria-hidden="true"
            >
                {match role {
                    ChatSurfaceRole::Manager => view! { <IconMessageSquare class="!w-5 !h-5" /> }.into_any(),
                    ChatSurfaceRole::CodingSession => view! { <IconTerminal class="!w-5 !h-5" /> }.into_any(),
                    ChatSurfaceRole::ScratchSession => view! { <IconSquareDashed class="!w-5 !h-5" /> }.into_any(),
                }}
            </div>
            <div class="flex flex-col items-center gap-1.5 max-w-full">
                <h1 class="font-display text-[20px] font-semibold tracking-[-0.018em] text-text-strong">
                    {role.empty_state_heading()}
                </h1>
                {match role {
                    ChatSurfaceRole::ScratchSession => view! {
                        <span class="px-2 py-0.5 rounded-md bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-xs text-text-muted">
                            "Temporary folder · Cleaned up on stop"
                        </span>
                    }
                    .into_any(),
                    ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => view! {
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
                    }
                    .into_any(),
                }}
            </div>
            <p class="text-[13.5px] text-text-muted max-w-[44ch] leading-relaxed">
                {role.empty_state_description()}
            </p>
            {on_edit_project.map(|edit_project| {
                view! {
                    <div class="pt-1">
                        <button
                            type="button"
                            class=BTN
                            on:click=move |event| {
                                event.stop_propagation();
                                if let Some(current) = active_project.get_untracked() {
                                    edit_project.run(current);
                                }
                            }
                        >
                            <IconPencil class="!w-3.5 !h-3.5" />
                            <span>"Configure project"</span>
                        </button>
                    </div>
                }
            })}
        </div>
    }
}

fn is_turn_starting(run_status: Option<&ManagerRunStatusDto>) -> bool {
    run_status.is_some_and(|status| status.stage != ManagerRunStage::Working)
}

#[component]
fn WaitingQueueStrip(
    messages: Memo<Vec<ManagerQueuedMessageDto>>,
    parked_by_stop: Memo<bool>,
    turn_running: Memo<bool>,
    turn_starting: Memo<bool>,
    busy_block_ids: RwSignal<HashSet<i64>>,
    on_steer: Callback<i64>,
    on_withdraw: Callback<i64>,
) -> impl IntoView {
    let can_steer = Memo::new(move |_| turn_running.get() && !parked_by_stop.get());
    let steer_title = move || {
        if turn_starting.get() {
            "Wait for turn to start"
        } else {
            "Steer active turn"
        }
    };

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
                        let row_busy = Memo::new(move |_| {
                            busy_block_ids.with(|set| set.contains(&block_id))
                        });
                        view! {
                            <div class="flex items-center gap-1.5 pl-2.5 pr-1 py-1 rounded-[8px] bg-hover text-[12.5px] text-text min-w-0">
                                <div class="flex-1 min-w-0 flex flex-col gap-1">
                                    {has_attachments.then(|| view! {
                                        <QueuedAttachmentBadges attachments=item.attachments />
                                    })}
                                    {has_text.then(|| view! {
                                        <span class="truncate">{item.content}</span>
                                    })}
                                </div>
                                <Show when=move || can_steer.get()>
                                    <button
                                        type="button"
                                        disabled=move || row_busy.get() || turn_starting.get()
                                        aria-label=steer_title
                                        title=steer_title
                                        class="h-7 px-2.5 rounded-[6px] inline-flex items-center gap-1 text-[11.5px] font-medium text-text-muted hover:bg-active hover:text-text-strong hover:shadow-[inset_0_0_0_1px_var(--border)] disabled:opacity-45 disabled:cursor-default flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                        on:click=move |_| on_steer.run(block_id)
                                    >
                                        <IconZap class="!w-3 !h-3 flex-none" />
                                        <span>"Steer"</span>
                                    </button>
                                </Show>
                                <button
                                    type="button"
                                    disabled=move || row_busy.get()
                                    aria-label="Withdraw queued message"
                                    title="Withdraw queued message"
                                    class="w-7 h-7 rounded-[6px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text disabled:opacity-45 disabled:cursor-default flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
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
        ManagerConversationDto, ManagerConversationResponse, ManagerHistoryWindowDto,
        ManagerOwningVmDto, ManagerOwningVmState,
    };
    use leptos::prelude::*;

    use super::{
        DeleteFailureRecovery, ThreadTarget, WorktreeChoice, apply_stop_vm_snapshot_outcome,
        close_stage_popovers, dismiss_all_stage_popovers, merge_moved_draft,
        plan_delete_failure_recovery, prune_conversation_from_list,
        resolve_inbound_url_thread_target, resolve_owning_vm, worktree_reconciliation_request,
    };
    use crate::client_state::PersistedManagerTarget;
    use crate::manager::composer::{ComposerPopover, toggle_composer_popover};
    use crate::manager::owning_vm::close_siblings_for_stop_vm;

    fn sample_conv(id: i64, parent_id: Option<i64>) -> ManagerConversationDto {
        ManagerConversationDto {
            id,
            project_id: Some(String::from("proj-1")),
            scratch: None,
            parent_id,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 1_000,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: Some(1_000),
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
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
            history: ManagerHistoryWindowDto::default(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            available_commands: Vec::new(),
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
            history: ManagerHistoryWindowDto::default(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            available_commands: Vec::new(),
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

            close_siblings_for_stop_vm(Some(schedules_open), composer_popover);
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

    #[test]
    fn inbound_url_sync_preserves_latest_on_outbound_write_and_resets_selected_on_back() {
        use crate::url_state::ChatRouteTarget;

        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Latest,
                ChatRouteTarget::Selected(5),
                ThreadTarget::Latest,
                Some(5),
            ),
            None
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Latest,
                ChatRouteTarget::Selected(9),
                ThreadTarget::Latest,
                Some(5),
            ),
            Some(ThreadTarget::Selected(9))
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::Latest,
                ThreadTarget::Selected(5),
                Some(5),
            ),
            Some(ThreadTarget::Latest)
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::NewChat,
                ThreadTarget::NewChat,
                None,
            ),
            None
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::NewChat,
                ThreadTarget::Selected(5),
                Some(5),
            ),
            Some(ThreadTarget::NewChat)
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::Latest,
                ThreadTarget::Latest,
                Some(5),
            ),
            None
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::Selected(8),
                ThreadTarget::Selected(5),
                Some(5),
            ),
            Some(ThreadTarget::Selected(8))
        );
        assert_eq!(
            resolve_inbound_url_thread_target(
                ChatRouteTarget::Selected(5),
                ChatRouteTarget::Selected(5),
                ThreadTarget::Selected(5),
                Some(5),
            ),
            None
        );
    }

    #[test]
    fn worktree_reconciliation_only_patches_when_choice_diverges_from_created() {
        assert_eq!(
            worktree_reconciliation_request(&WorktreeChoice::Default, Some("wt-1")),
            None
        );
        assert_eq!(
            worktree_reconciliation_request(
                &WorktreeChoice::Existing(String::from("wt-1")),
                Some("wt-1"),
            ),
            None
        );
        let switched = worktree_reconciliation_request(
            &WorktreeChoice::Existing(String::from("wt-2")),
            Some("wt-1"),
        );
        assert!(switched.is_some_and(|req| {
            req.worktree_id.as_deref() == Some("wt-2")
                && req.branch.is_none()
                && !req.create_worktree
        }));
        let created_new = worktree_reconciliation_request(
            &WorktreeChoice::CreateNew {
                branch: Some(String::from("feat/reconcile")),
            },
            Some("wt-1"),
        );
        assert!(created_new.is_some_and(|req| {
            req.worktree_id.is_none()
                && req.branch.as_deref() == Some("feat/reconcile")
                && req.create_worktree
        }));
    }

    #[test]
    fn derive_draft_key_scopes_composer_state_per_project_and_conversation() {
        use crate::chat_role::ChatScope;

        use super::{
            ConversationLoadContext, ConversationLoadController, DraftKey, derive_draft_key,
        };

        let root_owner = Owner::new();
        root_owner.with(|| {
            let scope_raw = RwSignal::new(Some(ChatScope::Project(String::from("proj-1"))));
            let scope = Memo::new(move |_| scope_raw.get());
            let thread_target = RwSignal::new(ThreadTarget::Selected(10));
            let thread_epoch = RwSignal::new(0_u64);
            let (snapshot, set_snapshot) = signal(Option::<ManagerConversationResponse>::None);
            let controller = ConversationLoadController::new();
            let draft_key = derive_draft_key(
                scope,
                thread_target,
                thread_epoch,
                snapshot,
                controller.state_signal(),
            );

            assert_eq!(
                draft_key.get_untracked(),
                Some(DraftKey {
                    scope: ChatScope::Project(String::from("proj-1")),
                    conversation_id: Some(10),
                })
            );

            thread_target.set(ThreadTarget::Selected(20));
            assert_eq!(
                draft_key.get_untracked(),
                Some(DraftKey {
                    scope: ChatScope::Project(String::from("proj-1")),
                    conversation_id: Some(20),
                })
            );

            thread_target.set(ThreadTarget::NewChat);
            assert_eq!(
                draft_key.get_untracked(),
                Some(DraftKey {
                    scope: ChatScope::Project(String::from("proj-1")),
                    conversation_id: None,
                })
            );

            thread_target.set(ThreadTarget::Latest);
            assert_eq!(draft_key.get_untracked(), None);

            set_snapshot.set(Some(sample_snapshot(42, None)));
            controller.record_snapshot_loaded(ConversationLoadContext::new(
                ChatScope::Project(String::from("proj-1")),
                ThreadTarget::Latest,
                0,
            ));
            assert_eq!(
                draft_key.get_untracked(),
                Some(DraftKey {
                    scope: ChatScope::Project(String::from("proj-1")),
                    conversation_id: Some(42),
                })
            );

            scope_raw.set(Some(ChatScope::Project(String::from("proj-2"))));
            assert_eq!(draft_key.get_untracked(), None);

            scope_raw.set(Some(ChatScope::Scratch));
            thread_target.set(ThreadTarget::NewChat);
            assert_eq!(
                draft_key.get_untracked(),
                Some(DraftKey {
                    scope: ChatScope::Scratch,
                    conversation_id: None,
                })
            );
        });
    }

    #[test]
    fn is_turn_starting_distinguishes_startup_stages_from_working() {
        use beamshift_contracts::{ManagerRunStage, ManagerRunStatusDto};

        use super::is_turn_starting;

        let preparing = ManagerRunStatusDto {
            stage: ManagerRunStage::Preparing,
            harness: None,
            progress_bps: None,
            nix: None,
        };
        let working = ManagerRunStatusDto {
            stage: ManagerRunStage::Working,
            harness: None,
            progress_bps: None,
            nix: None,
        };
        assert!(!is_turn_starting(None));
        assert!(is_turn_starting(Some(&preparing)));
        assert!(!is_turn_starting(Some(&working)));
    }

    #[test]
    fn foreground_turn_working_excludes_idle_background_activity() {
        use std::collections::HashSet;

        use super::{ComposerActivity, derive_thread_signals, is_foreground_turn_working};

        let idle_bg = ComposerActivity {
            turn_running: false,
            background_work: true,
        };
        assert!(idle_bg.is_active());
        assert!(!is_foreground_turn_working(idle_bg, false, false));
        assert!(is_foreground_turn_working(idle_bg, true, false));
        assert!(is_foreground_turn_working(idle_bg, false, true));

        let running_fg = ComposerActivity {
            turn_running: true,
            background_work: false,
        };
        assert!(is_foreground_turn_working(running_fg, false, false));

        let running_both = ComposerActivity {
            turn_running: true,
            background_work: true,
        };
        assert!(is_foreground_turn_working(running_both, false, false));

        let root_owner = Owner::new();
        root_owner.with(|| {
            let pid = RwSignal::new(String::from("proj-1"));
            let project_id = Memo::new(move |_| pid.get());
            let scope = Memo::new(move |_| Some(crate::chat_role::ChatScope::Project(pid.get())));
            let thread_target = RwSignal::new(ThreadTarget::Selected(10));
            let thread_epoch = RwSignal::new(0_u64);
            let mut snap = sample_snapshot(10, None);
            snap.is_running = false;
            snap.has_background_work = true;
            let (snapshot, set_snapshot) = signal(Some(snap));
            let load_state = RwSignal::new(super::ConversationLoadState::new());
            let sending_raw = RwSignal::new(false);
            let sending = Memo::new(move |_| sending_raw.get());
            let awaiting_run_snapshot =
                RwSignal::new(HashSet::<(crate::chat_role::ChatScope, i64)>::new());

            let signals = derive_thread_signals(
                super::ActiveSnapshotInputs {
                    scope,
                    thread_target,
                    thread_epoch,
                    snapshot,
                    load_state,
                },
                project_id,
                sending,
                awaiting_run_snapshot,
            );
            assert!(signals.activity.get_untracked().background_work);
            assert!(signals.activity.get_untracked().is_active());
            assert!(!signals.active_working.get_untracked());

            set_snapshot.update(|entry| {
                if let Some(resp) = entry.as_mut() {
                    resp.is_running = true;
                }
            });
            assert!(signals.active_working.get_untracked());
        });
    }

    #[test]
    fn send_from_latest_pins_the_loaded_conversation_without_a_new_epoch() {
        use super::show_sent_conversation;

        let root_owner = Owner::new();
        root_owner.with(|| {
            for (current, active_id, expected_epoch) in [
                (ThreadTarget::Latest, Some(10), 3),
                (ThreadTarget::Selected(10), Some(10), 3),
                (ThreadTarget::Latest, Some(20), 4),
                (ThreadTarget::Latest, None, 4),
                (ThreadTarget::NewChat, Some(10), 4),
            ] {
                let thread_target = RwSignal::new(current);
                let thread_epoch = RwSignal::new(3_u64);
                assert!(show_sent_conversation(
                    thread_target,
                    thread_epoch,
                    active_id,
                    10
                ));
                assert_eq!(thread_target.get_untracked(), ThreadTarget::Selected(10));
                assert_eq!(
                    thread_epoch.get_untracked(),
                    expected_epoch,
                    "{current:?} {active_id:?}"
                );
            }
        });
    }
}
