// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerConversationResponse;
use leptos::prelude::*;

use crate::chat_role::ChatScope;

use super::ThreadTarget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConversationLoadContext {
    pub(super) scope: ChatScope,
    pub(super) target: ThreadTarget,
    pub(super) epoch: u64,
}

impl ConversationLoadContext {
    pub(super) const fn new(scope: ChatScope, target: ThreadTarget, epoch: u64) -> Self {
        Self {
            scope,
            target,
            epoch,
        }
    }

    pub(super) fn pins_loaded_latest(
        &self,
        previous: &Self,
        loaded_conversation_id: Option<i64>,
    ) -> bool {
        previous.target == ThreadTarget::Latest
            && matches!(self.target, ThreadTarget::Selected(id) if Some(id) == loaded_conversation_id)
            && previous.scope == self.scope
            && previous.epoch == self.epoch
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConversationFetchStart {
    Foreground,
    Background,
    PinnedLatest,
}

impl ConversationFetchStart {
    const fn replaces_running_fetch(self) -> bool {
        matches!(self, Self::Foreground | Self::PinnedLatest)
    }

    pub(super) const fn is_foreground(self) -> bool {
        matches!(self, Self::Foreground)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConversationLoadPhase {
    Pending,
    InFlight(ConversationLoadContext),
    Settled(ConversationLoadContext),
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

    fn reset_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.status = LoaderStatus::Idle;
    }

    fn begin_or_mark_dirty(&mut self, restart: bool) -> Option<u64> {
        if !restart && matches!(self.status, LoaderStatus::InFlight { .. }) {
            self.status = LoaderStatus::InFlight { dirty: true };
            return None;
        }
        if restart {
            self.generation = self.generation.wrapping_add(1);
        }
        self.status = LoaderStatus::InFlight { dirty: false };
        Some(self.generation)
    }

    fn take_dirty_or_idle(&mut self, generation: u64) -> Option<bool> {
        if self.generation != generation {
            return None;
        }
        match self.status {
            LoaderStatus::InFlight { dirty: true } => {
                self.status = LoaderStatus::InFlight { dirty: false };
                Some(true)
            }
            LoaderStatus::InFlight { dirty: false } | LoaderStatus::Idle => {
                self.status = LoaderStatus::Idle;
                Some(false)
            }
        }
    }

    fn finish_if_generation(&mut self, generation: u64) -> bool {
        if self.generation != generation || !matches!(self.status, LoaderStatus::InFlight { .. }) {
            return false;
        }
        self.status = LoaderStatus::Idle;
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConversationLoadState {
    phase: ConversationLoadPhase,
    loaded_scope: Option<ChatScope>,
    loaded_context: Option<ConversationLoadContext>,
    error: Option<(ConversationLoadContext, String)>,
}

impl ConversationLoadState {
    pub(super) const fn new() -> Self {
        Self {
            phase: ConversationLoadPhase::Pending,
            loaded_scope: None,
            loaded_context: None,
            error: None,
        }
    }

    fn begin_fetch(&mut self, context: ConversationLoadContext, foreground: bool) {
        if foreground {
            self.phase = ConversationLoadPhase::InFlight(context);
            self.error = None;
            return;
        }
        match &self.phase {
            ConversationLoadPhase::Pending => {
                self.phase = ConversationLoadPhase::InFlight(context);
            }
            ConversationLoadPhase::Settled(settled) if *settled != context => {
                self.phase = ConversationLoadPhase::InFlight(context);
                self.error = None;
            }
            ConversationLoadPhase::InFlight(_) | ConversationLoadPhase::Settled(_) => {}
        }
    }

    fn record_snapshot_loaded(&mut self, context: ConversationLoadContext) {
        self.loaded_scope = Some(context.scope.clone());
        self.loaded_context = Some(context);
        self.error = None;
    }

    fn record_error(&mut self, context: ConversationLoadContext, message: String) {
        self.error = Some((context, message));
    }

    fn settle(&mut self, context: ConversationLoadContext) {
        self.phase = ConversationLoadPhase::Settled(context);
    }

    fn reconcile_cancelled_in_flight(&mut self, fallback_context: Option<ConversationLoadContext>) {
        match &self.phase {
            ConversationLoadPhase::InFlight(in_flight) => {
                self.phase = ConversationLoadPhase::Settled(in_flight.clone());
            }
            ConversationLoadPhase::Pending => {
                if let Some(ctx) = fallback_context {
                    self.phase = ConversationLoadPhase::Settled(ctx);
                }
            }
            ConversationLoadPhase::Settled(_) => {}
        }
    }

    fn reset_for_project_switch(&mut self) {
        self.phase = ConversationLoadPhase::Pending;
        self.loaded_scope = None;
        self.loaded_context = None;
        self.error = None;
    }

    fn is_fetching_context(
        &self,
        scope: Option<&ChatScope>,
        target: ThreadTarget,
        epoch: u64,
    ) -> bool {
        let Some(scope) = scope else {
            return false;
        };
        match &self.phase {
            ConversationLoadPhase::Pending | ConversationLoadPhase::InFlight(_) => true,
            ConversationLoadPhase::Settled(settled) => {
                settled.scope != *scope || settled.target != target || settled.epoch != epoch
            }
        }
    }

    fn error_for_context(
        &self,
        scope: &ChatScope,
        target: ThreadTarget,
        epoch: u64,
    ) -> Option<&str> {
        let (err_ctx, msg) = self.error.as_ref()?;
        (err_ctx.scope == *scope && err_ctx.target == target && err_ctx.epoch == epoch)
            .then_some(msg.as_str())
    }

    fn error_for_scope(&self, scope: &ChatScope) -> Option<&str> {
        let (err_ctx, msg) = self.error.as_ref()?;
        (err_ctx.scope == *scope).then_some(msg.as_str())
    }
}

#[derive(Clone, Copy)]
pub(super) struct ConversationLoadController {
    loader: StoredValue<LoaderState>,
    state: RwSignal<ConversationLoadState>,
}

impl ConversationLoadController {
    pub(super) fn new() -> Self {
        Self {
            loader: StoredValue::new(LoaderState::new()),
            state: RwSignal::new(ConversationLoadState::new()),
        }
    }

    pub(super) const fn state_signal(self) -> RwSignal<ConversationLoadState> {
        self.state
    }

    pub(super) fn is_current_generation(self, generation: u64) -> bool {
        self.loader
            .try_get_value()
            .is_some_and(|slot| slot.generation == generation)
    }

    pub(super) fn begin_fetch(
        self,
        context: ConversationLoadContext,
        start: ConversationFetchStart,
    ) -> Option<u64> {
        let generation = self
            .loader
            .try_update_value(|slot| slot.begin_or_mark_dirty(start.replaces_running_fetch()))
            .flatten()?;
        if !self.state.is_disposed() {
            self.state.update(|slot| {
                slot.begin_fetch(context, start.is_foreground());
            });
        }
        Some(generation)
    }

    pub(super) fn record_snapshot_loaded(self, context: ConversationLoadContext) {
        if !self.state.is_disposed() {
            self.state.update(|slot| {
                slot.record_snapshot_loaded(context);
            });
        }
    }

    pub(super) fn record_fetch_error(
        self,
        generation: u64,
        context: ConversationLoadContext,
        message: String,
    ) {
        if !self.is_current_generation(generation) || self.state.is_disposed() {
            return;
        }
        self.state.update(|slot| {
            slot.record_error(context, message);
        });
    }

    pub(super) fn take_dirty_or_finish(
        self,
        generation: u64,
        context: &ConversationLoadContext,
    ) -> bool {
        match self
            .loader
            .try_update_value(|slot| slot.take_dirty_or_idle(generation))
            .flatten()
        {
            Some(true) => true,
            Some(false) => {
                if !self.state.is_disposed() {
                    let settled = context.clone();
                    self.state.update(|slot| slot.settle(settled));
                }
                false
            }
            None => false,
        }
    }

    pub(super) fn finish_if_generation(
        self,
        generation: u64,
        context: &ConversationLoadContext,
    ) -> bool {
        let finished_current = self
            .loader
            .try_update_value(|slot| slot.finish_if_generation(generation))
            .unwrap_or(false);
        if finished_current && !self.state.is_disposed() {
            let settled = context.clone();
            self.state.update(|slot| slot.settle(settled));
        }
        finished_current
    }

    pub(super) fn cancel_in_flight_for_delete(
        self,
        fallback_context: Option<ConversationLoadContext>,
    ) {
        if self
            .loader
            .try_update_value(LoaderState::reset_generation)
            .is_none()
        {
            return;
        }
        if !self.state.is_disposed() {
            self.state.update(|slot| {
                slot.reconcile_cancelled_in_flight(fallback_context);
            });
        }
    }

    pub(super) fn reset_for_empty_project(self) {
        if self
            .loader
            .try_update_value(LoaderState::reset_generation)
            .is_none()
        {
            return;
        }
        if !self.state.is_disposed() {
            self.state.set(ConversationLoadState::new());
        }
    }

    pub(super) fn reset_for_project_switch(self) {
        if !self.state.is_disposed() {
            self.state
                .update(ConversationLoadState::reset_for_project_switch);
        }
    }
}

fn snapshot_matches_scope(
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
    scope: Option<&ChatScope>,
) -> bool {
    let Some(scope) = scope else {
        return false;
    };
    let Some(resp) = snapshot else {
        return false;
    };
    if load_state.loaded_scope.as_ref() == Some(scope) {
        return true;
    }
    resp.active_conversation
        .as_ref()
        .is_some_and(|conv| conv.project_id.as_deref() == scope.project_id())
        || resp
            .conversations
            .first()
            .is_some_and(|conv| conv.project_id.as_deref() == scope.project_id())
}

fn snapshot_matches_active_target(
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
) -> bool {
    let Some(active_scope) = scope else {
        return false;
    };
    if !snapshot_matches_scope(snapshot, load_state, Some(active_scope)) {
        return false;
    }
    match target {
        ThreadTarget::NewChat => true,
        ThreadTarget::Selected(id) => snapshot.is_some_and(|resp| {
            resp.active_conversation
                .as_ref()
                .is_some_and(|conv| conv.id == id)
        }),
        ThreadTarget::Latest => load_state.loaded_context.as_ref().is_some_and(|loaded| {
            loaded.scope == *active_scope
                && loaded.target == ThreadTarget::Latest
                && loaded.epoch == epoch
        }),
    }
}

pub(super) fn snapshot_for_scope<'a>(
    scope: Option<&ChatScope>,
    snapshot: Option<&'a ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> Option<&'a ManagerConversationResponse> {
    snapshot_matches_scope(snapshot, load_state, scope)
        .then_some(snapshot)
        .flatten()
}

pub(super) fn snapshot_for_active_target<'a>(
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
    snapshot: Option<&'a ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> Option<&'a ManagerConversationResponse> {
    if target == ThreadTarget::NewChat {
        return None;
    }
    snapshot_matches_active_target(snapshot, load_state, scope, target, epoch)
        .then_some(snapshot)
        .flatten()
}

fn is_loading_chats_state(
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> bool {
    scope.is_some()
        && !snapshot_matches_scope(snapshot, load_state, scope)
        && load_state.is_fetching_context(scope, target, epoch)
}

fn is_loading_active_chat_state(
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> bool {
    scope.is_some()
        && target != ThreadTarget::NewChat
        && !snapshot_matches_active_target(snapshot, load_state, scope, target, epoch)
        && load_state.is_fetching_context(scope, target, epoch)
}

fn chats_load_error_state(
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> Option<String> {
    let active_scope = scope?;
    if snapshot_matches_scope(snapshot, load_state, Some(active_scope))
        || load_state.is_fetching_context(Some(active_scope), target, epoch)
    {
        return None;
    }
    load_state.error_for_scope(active_scope).map(str::to_owned)
}

fn active_chat_load_error_state(
    scope: Option<&ChatScope>,
    target: ThreadTarget,
    epoch: u64,
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> Option<String> {
    let active_scope = scope?;
    if target == ThreadTarget::NewChat
        || snapshot_matches_active_target(snapshot, load_state, Some(active_scope), target, epoch)
        || load_state.is_fetching_context(Some(active_scope), target, epoch)
    {
        return None;
    }
    load_state
        .error_for_context(active_scope, target, epoch)
        .map(str::to_owned)
}

#[derive(Clone, Copy)]
pub(super) struct LoadingSignals {
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) is_loading_active_chat: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) active_chat_load_error: Memo<Option<String>>,
}

pub(super) fn derive_loading_signals(
    scope: Memo<Option<ChatScope>>,
    thread_target: RwSignal<ThreadTarget>,
    thread_epoch: RwSignal<u64>,
    snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    load_state: RwSignal<ConversationLoadState>,
) -> LoadingSignals {
    let is_loading_chats = Memo::new(move |_| {
        let active_scope = scope.get();
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        snapshot.with(|snap| {
            load_state.with(|state| {
                is_loading_chats_state(active_scope.as_ref(), target, epoch, snap.as_ref(), state)
            })
        })
    });
    let is_loading_active_chat = Memo::new(move |_| {
        let active_scope = scope.get();
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        snapshot.with(|snap| {
            load_state.with(|state| {
                is_loading_active_chat_state(
                    active_scope.as_ref(),
                    target,
                    epoch,
                    snap.as_ref(),
                    state,
                )
            })
        })
    });
    let chats_load_error = Memo::new(move |_| {
        let active_scope = scope.get();
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        snapshot.with(|snap| {
            load_state.with(|state| {
                chats_load_error_state(active_scope.as_ref(), target, epoch, snap.as_ref(), state)
            })
        })
    });
    let active_chat_load_error = Memo::new(move |_| {
        let active_scope = scope.get();
        let target = thread_target.get();
        let epoch = thread_epoch.get();
        snapshot.with(|snap| {
            load_state.with(|state| {
                active_chat_load_error_state(
                    active_scope.as_ref(),
                    target,
                    epoch,
                    snap.as_ref(),
                    state,
                )
            })
        })
    });
    LoadingSignals {
        is_loading_chats,
        is_loading_active_chat,
        chats_load_error,
        active_chat_load_error,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use beamshift_contracts::{
        HarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerConversationDto,
        ManagerConversationResponse, ManagerHistoryWindowDto, ManagerQueuedMessageDto, ManagerRole,
        ManagerSubagentDto, ManagerSubagentStatus, ReasoningEffortLevel,
    };
    use leptos::prelude::*;

    use super::{
        ConversationFetchStart, ConversationLoadContext, ConversationLoadController,
        ConversationLoadState, active_chat_load_error_state, chats_load_error_state,
        is_loading_active_chat_state, is_loading_chats_state,
    };
    use crate::chat_role::ChatScope;
    use crate::manager::new_chat::seed_optimistic_sent_conversation;
    use crate::manager::pagination::resolve_incremental_tail_target;
    use crate::manager::{ThreadTarget, derive_thread_signals};

    fn scope_for(project_id: &str) -> ChatScope {
        ChatScope::Project(project_id.to_owned())
    }

    fn conv_for(project_id: &str, id: i64) -> ManagerConversationDto {
        ManagerConversationDto {
            id,
            project_id: Some(project_id.to_owned()),
            scratch: None,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 1_000,
            board_notifications_enabled: false,
            title: Some(format!("Chat {id}")),
            preview: String::new(),
            last_activity_at: Some(1_000),
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
        }
    }

    fn empty_snapshot() -> ManagerConversationResponse {
        ManagerConversationResponse {
            conversations: Vec::new(),
            active_conversation: None,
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
            background_tasks: Vec::new(),
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
        }
    }

    fn snapshot_with_active(project_id: &str, active_id: i64) -> ManagerConversationResponse {
        let active = conv_for(project_id, active_id);
        ManagerConversationResponse {
            conversations: vec![active.clone()],
            active_conversation: Some(active),
            ..empty_snapshot()
        }
    }

    fn rich_snapshot_with_active(
        project_id: &str,
        active_id: i64,
    ) -> Result<ManagerConversationResponse, beamshift_contracts::InvalidHarnessId> {
        let active = conv_for(project_id, active_id);
        let sibling = conv_for(project_id, active_id + 10);
        Ok(ManagerConversationResponse {
            conversations: vec![active.clone(), sibling],
            active_conversation: Some(active),
            blocks: vec![ManagerBlockDto {
                id: 101,
                created_at: 1_000,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("hello from chat 10"),
                    queued_from: None,
                },
            }],
            queued_messages: vec![ManagerQueuedMessageDto {
                block_id: 102,
                content: String::from("queued on 10"),
                attachments: Vec::new(),
            }],
            queued_parked_by_stop: true,
            is_running: true,
            has_background_work: true,
            subagents: vec![ManagerSubagentDto {
                id: 501,
                parent_conversation_id: active_id,
                parent_subagent_id: None,
                role: String::from("researcher"),
                workspace_subdir: String::new(),
                harness: HarnessId::parse("pi")?,
                model: String::from("model-a"),
                reasoning_effort: ReasoningEffortLevel::High,
                status: ManagerSubagentStatus::Running,
                depth: 0,
                nudge_count: 0,
                summary: None,
                error_message: None,
                has_result: false,
                latest_activity: Some(String::from("inspecting")),
                created_at: 1_000,
                updated_at: 1_010,
                finished_at: None,
                review: None,
            }],
            ..empty_snapshot()
        })
    }

    #[test]
    fn initial_load_with_latest_loads_chats_and_active_chat() {
        let p1 = scope_for("proj-1");
        let pending = ConversationLoadState::new();
        assert!(is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &pending
        ));
        assert!(is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &pending
        ));

        let mut in_flight = ConversationLoadState::new();
        in_flight.begin_fetch(
            ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 0),
            true,
        );
        assert!(is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &in_flight
        ));
        assert!(is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &in_flight
        ));

        assert!(!is_loading_chats_state(
            None,
            ThreadTarget::Latest,
            0,
            None,
            &pending
        ));
        assert!(!is_loading_active_chat_state(
            None,
            ThreadTarget::Latest,
            0,
            None,
            &pending
        ));
    }

    #[test]
    fn explicit_new_chat_never_loads_active_chat_even_while_list_loads() {
        let p1 = scope_for("proj-1");
        let mut in_flight = ConversationLoadState::new();
        in_flight.begin_fetch(
            ConversationLoadContext::new(p1.clone(), ThreadTarget::NewChat, 0),
            true,
        );

        assert!(is_loading_chats_state(
            Some(&p1),
            ThreadTarget::NewChat,
            0,
            None,
            &in_flight
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::NewChat,
            0,
            None,
            &in_flight
        ));

        let snap = snapshot_with_active("proj-1", 10);
        in_flight.record_snapshot_loaded(ConversationLoadContext::new(
            p1.clone(),
            ThreadTarget::NewChat,
            0,
        ));
        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::NewChat,
            0,
            Some(&snap),
            &in_flight
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::NewChat,
            0,
            Some(&snap),
            &in_flight
        ));
    }

    #[test]
    fn switching_to_selected_conversation_loads_active_chat_without_reloading_list() {
        let p1 = scope_for("proj-1");
        let snap = snapshot_with_active("proj-1", 10);
        let mut state = ConversationLoadState::new();
        let initial_ctx = ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 0);
        state.record_snapshot_loaded(initial_ctx.clone());
        state.settle(initial_ctx);

        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&snap),
            &state
        ));
        assert!(is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&snap),
            &state
        ));

        state.begin_fetch(
            ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(20), 1),
            true,
        );
        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&snap),
            &state
        ));
        assert!(is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&snap),
            &state
        ));

        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Selected(10),
            1,
            Some(&snap),
            &state
        ));

        let next_snap = snapshot_with_active("proj-1", 20);
        let settled_20 = ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(20), 1);
        state.record_snapshot_loaded(settled_20.clone());
        state.settle(settled_20);
        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&next_snap),
            &state
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Selected(20),
            1,
            Some(&next_snap),
            &state
        ));
    }

    #[test]
    fn loaded_empty_snapshot_stops_loading_and_shows_empty_state() {
        let p1 = scope_for("proj-1");
        let p2 = scope_for("proj-2");
        let empty = empty_snapshot();
        let mut state = ConversationLoadState::new();
        let ctx = ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 0);
        state.begin_fetch(ctx.clone(), true);
        state.record_snapshot_loaded(ctx.clone());
        state.settle(ctx);

        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            Some(&empty),
            &state
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            Some(&empty),
            &state
        ));
        assert_eq!(
            chats_load_error_state(Some(&p1), ThreadTarget::Latest, 0, Some(&empty), &state),
            None
        );

        assert!(is_loading_chats_state(
            Some(&p2),
            ThreadTarget::Latest,
            1,
            Some(&empty),
            &state
        ));
        assert!(is_loading_active_chat_state(
            Some(&p2),
            ThreadTarget::Latest,
            1,
            Some(&empty),
            &state
        ));
    }

    #[test]
    fn background_refresh_on_loaded_snapshot_does_not_flash_loading() {
        let p1 = scope_for("proj-1");
        let snap = snapshot_with_active("proj-1", 10);
        let mut state = ConversationLoadState::new();
        let latest_ctx = ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 0);
        state.record_snapshot_loaded(latest_ctx.clone());
        state.settle(latest_ctx.clone());
        state.begin_fetch(latest_ctx, false);

        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            Some(&snap),
            &state
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            Some(&snap),
            &state
        ));

        state.begin_fetch(
            ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(10), 1),
            true,
        );
        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Selected(10),
            1,
            Some(&snap),
            &state
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Selected(10),
            1,
            Some(&snap),
            &state
        ));
    }

    #[test]
    fn not_found_fallback_to_latest_with_prior_snapshot_keeps_loading_until_latest_returns()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let snap_10 = rich_snapshot_with_active("proj-1", 10)?;
        let root_owner = Owner::new();
        root_owner.with(|| {
            let p1 = scope_for("proj-1");
            let scope_sig = RwSignal::new(Some(p1.clone()));
            let scope = Memo::new(move |_| scope_sig.get());
            let pid = RwSignal::new(String::from("proj-1"));
            let project_id = Memo::new(move |_| pid.get());
            let thread_target = RwSignal::new(ThreadTarget::Selected(10));
            let thread_epoch = RwSignal::new(0_u64);
            let (snapshot, set_snapshot) = signal(Option::<ManagerConversationResponse>::None);
            let controller = ConversationLoadController::new();
            let sending_raw = RwSignal::new(false);
            let sending = Memo::new(move |_| sending_raw.get());
            let awaiting_run_snapshot = RwSignal::new(HashSet::<(ChatScope, i64)>::new());

            let signals = derive_thread_signals(
                crate::manager::ActiveSnapshotInputs {
                    scope,
                    thread_target,
                    thread_epoch,
                    snapshot,
                    load_state: controller.state_signal(),
                },
                project_id,
                sending,
                awaiting_run_snapshot,
            );

            let ctx_10 = ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(10), 0);
            let gen_10 = controller.begin_fetch(ctx_10.clone(), ConversationFetchStart::Foreground);
            assert!(gen_10.is_some());
            set_snapshot.set(Some(snap_10));
            controller.record_snapshot_loaded(ctx_10.clone());
            if let Some(generation) = gen_10 {
                assert!(controller.finish_if_generation(generation, &ctx_10));
            }
            assert!(!signals.is_loading_active_chat.get_untracked());
            assert_eq!(
                signals
                    .active_conversation
                    .get_untracked()
                    .map(|conv| conv.id),
                Some(10)
            );

            thread_epoch.set(1);
            thread_target.set(ThreadTarget::Selected(404));
            let ctx_404 = ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(404), 1);
            let gen_404 =
                controller.begin_fetch(ctx_404.clone(), ConversationFetchStart::Foreground);
            assert!(gen_404.is_some());
            assert!(signals.is_loading_active_chat.get_untracked());
            assert!(signals.active_conversation.get_untracked().is_none());

            if let Some(generation) = gen_404 {
                assert!(controller.finish_if_generation(generation, &ctx_404));
            }
            thread_epoch.set(2);
            thread_target.set(ThreadTarget::Latest);

            assert!(signals.is_loading_active_chat.get_untracked());
            assert!(!signals.is_loading_chats.get_untracked());
            assert!(signals.active_conversation.get_untracked().is_none());
            assert!(signals.blocks.get_untracked().is_empty());
            assert!(signals.queued_messages.get_untracked().is_empty());
            assert!(signals.subagents.get_untracked().is_empty());
            assert!(!signals.activity.get_untracked().is_active());
            assert_eq!(signals.selected_conversation_id.get_untracked(), None);

            let ctx_latest = ConversationLoadContext::new(p1, ThreadTarget::Latest, 2);
            let gen_latest =
                controller.begin_fetch(ctx_latest.clone(), ConversationFetchStart::Foreground);
            assert!(gen_latest.is_some());
            assert!(signals.is_loading_active_chat.get_untracked());

            set_snapshot.set(Some(snapshot_with_active("proj-1", 25)));
            controller.record_snapshot_loaded(ctx_latest.clone());
            if let Some(generation) = gen_latest {
                assert!(controller.finish_if_generation(generation, &ctx_latest));
            }
            assert!(!signals.is_loading_active_chat.get_untracked());
            assert_eq!(
                signals
                    .active_conversation
                    .get_untracked()
                    .map(|conv| conv.id),
                Some(25)
            );
            assert_eq!(signals.selected_conversation_id.get_untracked(), Some(25));
        });
        Ok(())
    }

    #[test]
    fn pinning_latest_keeps_the_loaded_thread_and_replaces_the_running_fetch() {
        let root_owner = Owner::new();
        root_owner.with(|| {
            let p1 = scope_for("proj-1");
            let latest = ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 3);
            let pinned = ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(10), 3);
            assert!(pinned.pins_loaded_latest(&latest, Some(10)));
            assert!(!pinned.pins_loaded_latest(&latest, Some(20)));
            assert!(!pinned.pins_loaded_latest(&latest, None));
            assert!(!latest.pins_loaded_latest(&pinned, Some(10)));
            assert!(
                !ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(10), 4)
                    .pins_loaded_latest(&latest, Some(10))
            );

            let snapshot = snapshot_with_active("proj-1", 10);
            let controller = ConversationLoadController::new();
            let latest_generation =
                controller.begin_fetch(latest.clone(), ConversationFetchStart::Foreground);
            controller.record_snapshot_loaded(latest);
            let pinned_generation =
                controller.begin_fetch(pinned.clone(), ConversationFetchStart::PinnedLatest);
            assert!(pinned_generation.is_some());
            assert_ne!(pinned_generation, latest_generation);
            assert!(
                latest_generation
                    .is_some_and(|generation| !controller.is_current_generation(generation))
            );

            let state = controller.state_signal().get_untracked();
            assert!(!is_loading_active_chat_state(
                Some(&p1),
                pinned.target,
                pinned.epoch,
                Some(&snapshot),
                &state
            ));
            assert_eq!(
                resolve_incremental_tail_target(
                    &pinned,
                    ConversationFetchStart::PinnedLatest.is_foreground(),
                    Some(&snapshot),
                    &state,
                )
                .map(|target| target.conversation_id),
                Some(10)
            );
        });
    }

    #[test]
    fn pagehide_delete_generation_reset_never_leaves_loading_stuck() {
        let root_owner = Owner::new();
        root_owner.with(|| {
            let p1 = scope_for("proj-1");
            let scope_sig = RwSignal::new(Some(p1.clone()));
            let scope = Memo::new(move |_| scope_sig.get());
            let pid = RwSignal::new(String::from("proj-1"));
            let project_id = Memo::new(move |_| pid.get());
            let thread_target = RwSignal::new(ThreadTarget::Selected(20));
            let thread_epoch = RwSignal::new(1_u64);
            let (snapshot, _set_snapshot) = signal(Some(snapshot_with_active("proj-1", 10)));
            let controller = ConversationLoadController::new();
            let sending_raw = RwSignal::new(false);
            let sending = Memo::new(move |_| sending_raw.get());
            let awaiting_run_snapshot = RwSignal::new(HashSet::<(ChatScope, i64)>::new());

            let signals = derive_thread_signals(
                crate::manager::ActiveSnapshotInputs {
                    scope,
                    thread_target,
                    thread_epoch,
                    snapshot,
                    load_state: controller.state_signal(),
                },
                project_id,
                sending,
                awaiting_run_snapshot,
            );

            let ctx = ConversationLoadContext::new(p1, ThreadTarget::Selected(20), 1);
            let fetch_gen = controller.begin_fetch(ctx.clone(), ConversationFetchStart::Foreground);
            assert!(fetch_gen.is_some());
            assert!(signals.is_loading_active_chat.get_untracked());

            controller.cancel_in_flight_for_delete(Some(ctx.clone()));
            assert!(!signals.is_loading_active_chat.get_untracked());

            if let Some(stale_gen) = fetch_gen {
                assert!(!controller.is_current_generation(stale_gen));
                assert!(!controller.finish_if_generation(stale_gen, &ctx));
            }
            assert!(!signals.is_loading_active_chat.get_untracked());
        });
    }

    #[test]
    fn first_send_from_new_chat_to_selected_does_not_flash_loader()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let snap_10 = rich_snapshot_with_active("proj-1", 10)?;
        let root_owner = Owner::new();
        root_owner.with(|| {
            let p1 = scope_for("proj-1");
            let scope_sig = RwSignal::new(Some(p1.clone()));
            let scope = Memo::new(move |_| scope_sig.get());
            let pid = RwSignal::new(String::from("proj-1"));
            let project_id = Memo::new(move |_| pid.get());
            let thread_target = RwSignal::new(ThreadTarget::NewChat);
            let thread_epoch = RwSignal::new(1_u64);
            let (snapshot, set_snapshot) = signal(Some(snap_10));
            let controller = ConversationLoadController::new();
            let sending_raw = RwSignal::new(false);
            let sending = Memo::new(move |_| sending_raw.get());
            let awaiting_run_snapshot = RwSignal::new(HashSet::<(ChatScope, i64)>::new());

            let signals = derive_thread_signals(
                crate::manager::ActiveSnapshotInputs {
                    scope,
                    thread_target,
                    thread_epoch,
                    snapshot,
                    load_state: controller.state_signal(),
                },
                project_id,
                sending,
                awaiting_run_snapshot,
            );

            let initial_ctx = ConversationLoadContext::new(p1.clone(), ThreadTarget::NewChat, 1);
            controller.record_snapshot_loaded(initial_ctx.clone());
            assert!(!signals.is_loading_active_chat.get_untracked());

            set_snapshot.update(|snap| {
                seed_optimistic_sent_conversation(snap, &p1, ThreadTarget::NewChat, 42, None);
            });
            awaiting_run_snapshot.update(|pending| {
                assert!(pending.insert((p1.clone(), 42)));
            });
            thread_epoch.set(2);
            thread_target.set(ThreadTarget::Selected(42));

            assert!(!signals.is_loading_active_chat.get_untracked());
            assert!(!signals.is_loading_chats.get_untracked());
            assert_eq!(signals.active_chat_load_error.get_untracked(), None);
            assert_eq!(
                signals
                    .active_conversation
                    .get_untracked()
                    .map(|conv| conv.id),
                Some(42)
            );
            assert!(signals.blocks.get_untracked().is_empty());
            assert!(signals.queued_messages.get_untracked().is_empty());
            assert!(signals.subagents.get_untracked().is_empty());
            assert!(signals.active_working.get_untracked());

            let fetch_ctx = ConversationLoadContext::new(p1, ThreadTarget::Selected(42), 2);
            let fetch_gen =
                controller.begin_fetch(fetch_ctx.clone(), ConversationFetchStart::Foreground);
            assert!(fetch_gen.is_some());
            assert!(!signals.is_loading_active_chat.get_untracked());
        });
        Ok(())
    }

    #[test]
    fn failed_switch_shows_error_blocks_stale_chat_bleed_avoids_refresh_flicker_and_retries()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let snap_10 = rich_snapshot_with_active("proj-1", 10)?;
        let root_owner = Owner::new();
        root_owner.with(|| {
            let p1 = scope_for("proj-1");
            let scope_sig = RwSignal::new(Some(p1.clone()));
            let scope = Memo::new(move |_| scope_sig.get());
            let pid = RwSignal::new(String::from("proj-1"));
            let project_id = Memo::new(move |_| pid.get());
            let thread_target = RwSignal::new(ThreadTarget::Selected(10));
            let thread_epoch = RwSignal::new(0_u64);
            let (snapshot, set_snapshot) = signal(Option::<ManagerConversationResponse>::None);
            let controller = ConversationLoadController::new();
            let sending_raw = RwSignal::new(false);
            let sending = Memo::new(move |_| sending_raw.get());
            let awaiting_run_snapshot = RwSignal::new(HashSet::<(ChatScope, i64)>::new());

            let signals = derive_thread_signals(
                crate::manager::ActiveSnapshotInputs {
                    scope,
                    thread_target,
                    thread_epoch,
                    snapshot,
                    load_state: controller.state_signal(),
                },
                project_id,
                sending,
                awaiting_run_snapshot,
            );

            let ctx_10 = ConversationLoadContext::new(p1.clone(), ThreadTarget::Selected(10), 0);
            let gen_10 = controller.begin_fetch(ctx_10.clone(), ConversationFetchStart::Foreground);
            set_snapshot.set(Some(snap_10));
            controller.record_snapshot_loaded(ctx_10.clone());
            if let Some(generation) = gen_10 {
                assert!(controller.finish_if_generation(generation, &ctx_10));
            }
            assert_eq!(signals.blocks.get_untracked().len(), 1);
            assert_eq!(signals.queued_messages.get_untracked().len(), 1);
            assert_eq!(signals.subagents.get_untracked().len(), 1);
            assert!(signals.activity.get_untracked().turn_running);

            thread_epoch.set(1);
            thread_target.set(ThreadTarget::Selected(20));
            let ctx_20 = ConversationLoadContext::new(p1, ThreadTarget::Selected(20), 1);
            let gen_20 = controller.begin_fetch(ctx_20.clone(), ConversationFetchStart::Foreground);
            assert!(gen_20.is_some());
            assert!(signals.is_loading_active_chat.get_untracked());
            assert_eq!(signals.selected_conversation_id.get_untracked(), Some(20));
            assert!(signals.active_conversation.get_untracked().is_none());
            assert!(signals.blocks.get_untracked().is_empty());
            assert!(signals.queued_messages.get_untracked().is_empty());
            assert!(!signals.queued_parked_by_stop.get_untracked());
            assert!(signals.subagents.get_untracked().is_empty());
            assert!(!signals.activity.get_untracked().is_active());
            assert!(!signals.active_working.get_untracked());
            assert_eq!(signals.conversations.get_untracked().len(), 2);

            if let Some(generation) = gen_20 {
                controller.record_fetch_error(
                    generation,
                    ctx_20.clone(),
                    String::from("server returned 500"),
                );
                assert!(controller.finish_if_generation(generation, &ctx_20));
            }

            assert!(!signals.is_loading_active_chat.get_untracked());
            assert!(!signals.is_loading_chats.get_untracked());
            assert_eq!(signals.chats_load_error.get_untracked(), None);
            assert_eq!(
                signals.active_chat_load_error.get_untracked().as_deref(),
                Some("server returned 500")
            );
            assert!(signals.active_conversation.get_untracked().is_none());
            assert!(signals.blocks.get_untracked().is_empty());
            assert!(signals.queued_messages.get_untracked().is_empty());
            assert!(signals.subagents.get_untracked().is_empty());
            assert!(!signals.activity.get_untracked().is_active());
            assert_eq!(signals.selected_conversation_id.get_untracked(), Some(20));

            let bg_gen = controller.begin_fetch(ctx_20.clone(), ConversationFetchStart::Background);
            assert!(bg_gen.is_some());
            assert!(!signals.is_loading_active_chat.get_untracked());
            assert_eq!(
                signals.active_chat_load_error.get_untracked().as_deref(),
                Some("server returned 500")
            );
            if let Some(generation) = bg_gen {
                controller.record_fetch_error(
                    generation,
                    ctx_20.clone(),
                    String::from("server returned 500"),
                );
                assert!(controller.finish_if_generation(generation, &ctx_20));
            }
            assert!(!signals.is_loading_active_chat.get_untracked());
            assert_eq!(
                signals.active_chat_load_error.get_untracked().as_deref(),
                Some("server returned 500")
            );

            let retry_gen =
                controller.begin_fetch(ctx_20.clone(), ConversationFetchStart::Foreground);
            assert!(retry_gen.is_some());
            assert!(signals.is_loading_active_chat.get_untracked());
            assert_eq!(signals.active_chat_load_error.get_untracked(), None);

            set_snapshot.set(Some(snapshot_with_active("proj-1", 20)));
            controller.record_snapshot_loaded(ctx_20.clone());
            if let Some(generation) = retry_gen {
                assert!(controller.finish_if_generation(generation, &ctx_20));
            }
            assert!(!signals.is_loading_active_chat.get_untracked());
            assert_eq!(signals.active_chat_load_error.get_untracked(), None);
            assert_eq!(
                signals
                    .active_conversation
                    .get_untracked()
                    .map(|conv| conv.id),
                Some(20)
            );
        });
        Ok(())
    }

    #[test]
    fn initial_project_fetch_error_surfaces_in_both_chat_list_and_active_pane() {
        let p1 = scope_for("proj-1");
        let mut state = ConversationLoadState::new();
        let ctx = ConversationLoadContext::new(p1.clone(), ThreadTarget::Latest, 0);
        state.begin_fetch(ctx.clone(), true);
        state.record_error(ctx.clone(), String::from("network down"));
        state.settle(ctx);

        assert!(!is_loading_chats_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &state
        ));
        assert!(!is_loading_active_chat_state(
            Some(&p1),
            ThreadTarget::Latest,
            0,
            None,
            &state
        ));
        assert_eq!(
            chats_load_error_state(Some(&p1), ThreadTarget::Latest, 0, None, &state).as_deref(),
            Some("network down")
        );
        assert_eq!(
            active_chat_load_error_state(Some(&p1), ThreadTarget::Latest, 0, None, &state)
                .as_deref(),
            Some("network down")
        );
    }
}
