// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use beamshift_contracts::{
    ManagerConversationDto, ManagerConversationResponse, ManagerConversationSettingsDto,
};
use leptos::prelude::{LocalStorage, StoredValue, UpdateValue, WithValue};

use super::{DraftKey, ThreadTarget};
use crate::chat_role::ChatSurfaceRole;
use crate::client_state::{
    PersistedManagerTarget, PersistedStagedAttachment, load_chat_draft, load_chat_draft_extras,
    save_chat_draft, update_chat_draft_extras,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerFocusTransition {
    StayedInside,
    LeftComposer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NewChatActivityBlock {
    None,
    Sending,
    Deleting,
    Dictating,
    AlreadyMaterializing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ComposerDraftContent<'a> {
    pub draft_text: &'a str,
    pub has_quotes: bool,
    pub has_attachments: bool,
}

impl ComposerDraftContent<'_> {
    pub(super) fn has_persisted_content(self) -> bool {
        !self.draft_text.trim().is_empty() || self.has_quotes || self.has_attachments
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct OriginDraftSnapshot {
    pub text: String,
    pub quotes: Vec<String>,
}

pub(super) fn should_materialize_on_blur(
    draft_key: Option<&DraftKey>,
    focus: ComposerFocusTransition,
    block: NewChatActivityBlock,
    content: ComposerDraftContent<'_>,
) -> bool {
    draft_key.is_some_and(|key| !key.project_id.is_empty() && key.conversation_id.is_none())
        && focus == ComposerFocusTransition::LeftComposer
        && block == NewChatActivityBlock::None
        && content.has_persisted_content()
}

pub(super) fn plan_draft_migration(
    live_draft: Option<&str>,
    stored_new_draft: &str,
    existing_target_draft: &str,
) -> Option<String> {
    let candidate = live_draft.unwrap_or(stored_new_draft);
    if !candidate.is_empty() && existing_target_draft.is_empty() {
        Some(candidate.to_owned())
    } else {
        None
    }
}

pub(super) fn merge_draft_quotes(first: &[String], second: &[String]) -> Vec<String> {
    let mut merged = Vec::with_capacity(first.len() + second.len());
    for quote in first.iter().chain(second.iter()) {
        if !quote.is_empty() && !merged.iter().any(|existing| existing == quote) {
            merged.push(quote.clone());
        }
    }
    merged
}

pub(super) fn plan_quotes_migration(
    live_quotes: Option<&[String]>,
    stored_new_quotes: &[String],
    existing_target_quotes: &[String],
) -> Option<Vec<String>> {
    let candidate = live_quotes.unwrap_or(stored_new_quotes);
    if !candidate.is_empty() && existing_target_quotes.is_empty() {
        Some(merge_draft_quotes(candidate, &[]))
    } else {
        None
    }
}

pub(super) fn migrate_new_chat_draft_storage(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: i64,
    live_draft: Option<&str>,
    live_quotes: Option<&[String]>,
    origin: &OriginDraftSnapshot,
    clear_new_chat_slot: bool,
) {
    let existing_target = load_chat_draft(role, project_id, Some(conversation_id));
    let migrated = if clear_new_chat_slot {
        let stored_new = load_chat_draft(role, project_id, None);
        let fallback = if stored_new.is_empty() {
            origin.text.as_str()
        } else {
            &stored_new
        };
        plan_draft_migration(live_draft, fallback, &existing_target)
    } else {
        plan_draft_migration(None, &origin.text, &existing_target)
    };
    if let Some(text) = migrated {
        save_chat_draft(role, project_id, Some(conversation_id), &text);
    }

    let existing_target_quotes =
        load_chat_draft_extras(role, project_id, Some(conversation_id)).quotes;
    let migrated_quotes = if clear_new_chat_slot {
        let stored_new_quotes = load_chat_draft_extras(role, project_id, None).quotes;
        let fallback_quotes = if stored_new_quotes.is_empty() {
            origin.quotes.as_slice()
        } else {
            stored_new_quotes.as_slice()
        };
        plan_quotes_migration(live_quotes, fallback_quotes, &existing_target_quotes)
    } else {
        plan_quotes_migration(None, &origin.quotes, &existing_target_quotes)
    };
    if let Some(quotes) = migrated_quotes {
        update_chat_draft_extras(role, project_id, Some(conversation_id), |extras| {
            extras.quotes = quotes;
        });
    }

    if clear_new_chat_slot {
        save_chat_draft(role, project_id, None, "");
        update_chat_draft_extras(role, project_id, None, |extras| {
            extras.quotes.clear();
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MaterializationCompletion {
    ActivateInView,
    KeepCurrentView { clear_new_chat_slot: bool },
    PersistDetached { update_persisted_target: bool },
}

pub(super) fn plan_materialization_completion(
    origin_project: &str,
    origin_epoch: u64,
    origin_persisted: PersistedManagerTarget,
    live_project: Option<&str>,
    live_target: Option<ThreadTarget>,
    live_epoch: Option<u64>,
    saved_persisted_target: PersistedManagerTarget,
) -> MaterializationCompletion {
    if live_project == Some(origin_project) {
        if live_epoch == Some(origin_epoch) {
            MaterializationCompletion::ActivateInView
        } else {
            MaterializationCompletion::KeepCurrentView {
                clear_new_chat_slot: live_target != Some(ThreadTarget::NewChat),
            }
        }
    } else {
        MaterializationCompletion::PersistDetached {
            update_persisted_target: saved_persisted_target == origin_persisted,
        }
    }
}

pub(super) fn plan_unmounted_send_persistence(
    origin_project: &str,
    origin_persisted: PersistedManagerTarget,
    live_project: Option<&str>,
    saved_persisted_target: PersistedManagerTarget,
    response_conversation_id: i64,
) -> Option<i64> {
    if live_project == Some(origin_project) {
        return None;
    }
    let already_selected =
        saved_persisted_target == PersistedManagerTarget::Selected(response_conversation_id);
    if saved_persisted_target == origin_persisted && !already_selected {
        Some(response_conversation_id)
    } else {
        None
    }
}

pub(super) fn merge_failed_send_draft(saved_draft: &str, live_draft: &str) -> String {
    match (saved_draft.trim().is_empty(), live_draft.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => saved_draft.to_owned(),
        (true, false) => live_draft.to_owned(),
        (false, false) => {
            if saved_draft == live_draft {
                saved_draft.to_owned()
            } else {
                format!("{saved_draft}\n\n{live_draft}")
            }
        }
    }
}

pub(super) fn apply_materialized_conversation_to_snapshot(
    snapshot: &mut Option<ManagerConversationResponse>,
    created: ManagerConversationDto,
    settings: Option<ManagerConversationSettingsDto>,
) {
    match snapshot.as_mut() {
        Some(resp) => {
            if !resp.conversations.iter().any(|conv| conv.id == created.id) {
                resp.conversations.push(created.clone());
            }
            resp.active_conversation = Some(created);
            resp.blocks.clear();
            resp.has_more_before = false;
            resp.oldest_loaded_block_id = None;
            resp.newest_loaded_block_id = None;
            resp.streaming_tails.clear();
            resp.queued_messages.clear();
            resp.queued_parked_by_stop = false;
            if let Some(updated) = settings.as_ref() {
                resp.latest_project_settings = Some(updated.clone());
            }
            resp.settings = settings;
            resp.is_running = false;
            resp.has_background_work = false;
            resp.run_status = None;
            resp.subagents.clear();
            resp.recovery = None;
            resp.owning_vm = None;
            resp.available_commands.clear();
        }
        None => {
            *snapshot = Some(ManagerConversationResponse {
                conversations: vec![created.clone()],
                active_conversation: Some(created),
                blocks: Vec::new(),
                has_more_before: false,
                oldest_loaded_block_id: None,
                newest_loaded_block_id: None,
                streaming_tails: Vec::new(),
                queued_messages: Vec::new(),
                queued_parked_by_stop: false,
                latest_project_settings: settings.clone(),
                settings,
                available_commands: Vec::new(),
                is_running: false,
                has_background_work: false,
                run_status: None,
                subagents: Vec::new(),
                recovery: None,
                owning_vm: None,
            });
        }
    }
}

pub(super) fn append_conversation_to_snapshot(
    snapshot: &mut Option<ManagerConversationResponse>,
    created: ManagerConversationDto,
) {
    if let Some(resp) = snapshot.as_mut()
        && !resp.conversations.iter().any(|conv| conv.id == created.id)
    {
        resp.conversations.push(created);
    }
}

pub(super) fn seed_optimistic_sent_conversation(
    snapshot: &mut Option<ManagerConversationResponse>,
    project_id: &str,
    origin_thread: ThreadTarget,
    conversation_id: i64,
    created: Option<ManagerConversationDto>,
) {
    let already_active = snapshot.as_ref().is_some_and(|resp| {
        resp.active_conversation
            .as_ref()
            .is_some_and(|conv| conv.id == conversation_id && conv.project_id == project_id)
    });
    if already_active {
        return;
    }
    let should_seed = origin_thread == ThreadTarget::NewChat
        || created.is_some()
        || snapshot
            .as_ref()
            .is_none_or(|resp| resp.active_conversation.is_none());
    if !should_seed {
        return;
    }
    let dto = created
        .filter(|conv| conv.id == conversation_id)
        .unwrap_or_else(|| ManagerConversationDto {
            id: conversation_id,
            project_id: project_id.to_owned(),
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 0,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: None,
            is_running: true,
            worktree_id: None,
            worktree_branch: None,
            imported_origin: None,
        });
    apply_materialized_conversation_to_snapshot(snapshot, dto, None);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum MaterializationOwner {
    #[default]
    Creator,
    JoinedView(u64),
    Send,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MaterializationOutcome {
    Created {
        conversation: ManagerConversationDto,
        owner: MaterializationOwner,
    },
    Failed,
}

#[derive(Debug, Default)]
enum MaterializationState {
    #[default]
    Pending,
    Resolved(MaterializationOutcome),
}

#[derive(Debug, Default)]
struct MaterializationSlot {
    state: MaterializationState,
    owner: MaterializationOwner,
    waiters: Vec<Waker>,
}

#[derive(Debug, Clone)]
pub(super) struct MaterializationWaiter {
    slot: Rc<RefCell<MaterializationSlot>>,
}

impl Future for MaterializationWaiter {
    type Output = MaterializationOutcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = self.slot.borrow_mut();
        match &slot.state {
            MaterializationState::Pending => {
                slot.waiters.push(cx.waker().clone());
                Poll::Pending
            }
            MaterializationState::Resolved(outcome) => Poll::Ready(outcome.clone()),
        }
    }
}

pub(super) struct MaterializationHandle {
    slot: Rc<RefCell<MaterializationSlot>>,
}

impl MaterializationHandle {
    pub(super) fn fail(self) {
        let waiters = {
            let mut slot = self.slot.borrow_mut();
            if !matches!(slot.state, MaterializationState::Pending) {
                return;
            }
            slot.state = MaterializationState::Resolved(MaterializationOutcome::Failed);
            std::mem::take(&mut slot.waiters)
        };
        for waker in waiters {
            waker.wake();
        }
    }

    pub(super) fn resolve(self, conversation: ManagerConversationDto) -> MaterializationOwner {
        let (owner, waiters) = {
            let mut slot = self.slot.borrow_mut();
            let owner = slot.owner;
            if !matches!(slot.state, MaterializationState::Pending) {
                return owner;
            }
            slot.state = MaterializationState::Resolved(MaterializationOutcome::Created {
                conversation,
                owner,
            });
            (owner, std::mem::take(&mut slot.waiters))
        };
        for waker in waiters {
            waker.wake();
        }
        owner
    }
}

impl Drop for MaterializationHandle {
    fn drop(&mut self) {
        let waiters = {
            let mut slot = self.slot.borrow_mut();
            if !matches!(slot.state, MaterializationState::Pending) {
                return;
            }
            slot.state = MaterializationState::Resolved(MaterializationOutcome::Failed);
            std::mem::take(&mut slot.waiters)
        };
        for waker in waiters {
            waker.wake();
        }
    }
}

pub(super) struct JoinedMaterialization {
    pub attempt: u64,
    pub join_id: u64,
    pub waiter: MaterializationWaiter,
    pub origin_draft: OriginDraftSnapshot,
    pub settings: Option<ManagerConversationSettingsDto>,
}

struct InFlightEntry {
    attempt: u64,
    origin_persisted: PersistedManagerTarget,
    origin_draft: OriginDraftSnapshot,
    settings: Option<ManagerConversationSettingsDto>,
    slot: Rc<RefCell<MaterializationSlot>>,
    waiter: MaterializationWaiter,
}

#[derive(Default)]
pub(super) struct MaterializationTracker {
    next_attempt: u64,
    next_join_id: u64,
    in_flight: HashMap<(ChatSurfaceRole, String), InFlightEntry>,
    detached_attachments: HashMap<u64, Vec<PersistedStagedAttachment>>,
    skip_dictation_cancel_for: Option<(ChatSurfaceRole, i64)>,
}

impl MaterializationTracker {
    pub(super) fn is_in_flight(&self, role: ChatSurfaceRole, project_id: &str) -> bool {
        self.in_flight.contains_key(&(role, project_id.to_owned()))
    }

    pub(super) fn begin(
        &mut self,
        role: ChatSurfaceRole,
        project_id: &str,
        origin_persisted: PersistedManagerTarget,
        origin_draft: OriginDraftSnapshot,
        settings: Option<ManagerConversationSettingsDto>,
    ) -> Option<(u64, MaterializationHandle)> {
        let key = (role, project_id.to_owned());
        if self.in_flight.contains_key(&key) {
            return None;
        }
        self.next_attempt = self.next_attempt.wrapping_add(1);
        let attempt = self.next_attempt;
        let slot = Rc::new(RefCell::new(MaterializationSlot::default()));
        let handle = MaterializationHandle {
            slot: Rc::clone(&slot),
        };
        let waiter = MaterializationWaiter {
            slot: Rc::clone(&slot),
        };
        drop(self.in_flight.insert(
            key,
            InFlightEntry {
                attempt,
                origin_persisted,
                origin_draft,
                settings,
                slot,
                waiter,
            },
        ));
        Some((attempt, handle))
    }

    pub(super) fn join_in_flight(
        &mut self,
        role: ChatSurfaceRole,
        project_id: &str,
        current_persisted: PersistedManagerTarget,
    ) -> Option<JoinedMaterialization> {
        let entry = self.in_flight.get(&(role, project_id.to_owned()))?;
        if entry.origin_persisted != current_persisted {
            return None;
        }
        let mut slot = entry.slot.borrow_mut();
        if slot.owner == MaterializationOwner::Send {
            return None;
        }
        self.next_join_id = self.next_join_id.wrapping_add(1);
        let join_id = self.next_join_id;
        slot.owner = MaterializationOwner::JoinedView(join_id);
        drop(slot);
        Some(JoinedMaterialization {
            attempt: entry.attempt,
            join_id,
            waiter: entry.waiter.clone(),
            origin_draft: entry.origin_draft.clone(),
            settings: entry.settings.clone(),
        })
    }

    pub(super) fn claim_for_send(
        &mut self,
        role: ChatSurfaceRole,
        project_id: &str,
    ) -> Option<MaterializationWaiter> {
        let entry = self.in_flight.get(&(role, project_id.to_owned()))?;
        entry.slot.borrow_mut().owner = MaterializationOwner::Send;
        Some(entry.waiter.clone())
    }

    pub(super) fn detach_for_new_chat(
        &mut self,
        role: ChatSurfaceRole,
        project_id: &str,
    ) -> Option<u64> {
        self.in_flight
            .remove(&(role, project_id.to_owned()))
            .map(|entry| entry.attempt)
    }

    pub(super) fn record_detached_attachments(
        &mut self,
        attempt: u64,
        attachments: Vec<PersistedStagedAttachment>,
    ) {
        drop(self.detached_attachments.insert(attempt, attachments));
    }

    pub(super) fn take_detached_attachments(
        &mut self,
        attempt: u64,
    ) -> Option<Vec<PersistedStagedAttachment>> {
        self.detached_attachments.remove(&attempt)
    }

    pub(super) fn finish(&mut self, role: ChatSurfaceRole, project_id: &str, attempt: u64) {
        let key = (role, project_id.to_owned());
        let matches = self
            .in_flight
            .get(&key)
            .is_some_and(|entry| entry.attempt == attempt);
        if matches {
            drop(self.in_flight.remove(&key));
        }
    }

    pub(super) fn mark_materialized_transition(
        &mut self,
        role: ChatSurfaceRole,
        conversation_id: i64,
    ) {
        self.skip_dictation_cancel_for = Some((role, conversation_id));
    }

    pub(super) fn take_skip_dictation_cancel(
        &mut self,
        role: ChatSurfaceRole,
        conversation_id: i64,
    ) -> bool {
        if self.skip_dictation_cancel_for == Some((role, conversation_id)) {
            self.skip_dictation_cancel_for = None;
            true
        } else {
            false
        }
    }
}

#[derive(Clone, Copy)]
pub struct ManagerMaterializerCtx {
    tracker: StoredValue<MaterializationTracker, LocalStorage>,
}

impl ManagerMaterializerCtx {
    pub fn new() -> Self {
        Self {
            tracker: StoredValue::new_local(MaterializationTracker::default()),
        }
    }

    pub(super) fn is_in_flight(self, role: ChatSurfaceRole, project_id: &str) -> bool {
        self.tracker
            .try_with_value(|tracker| tracker.is_in_flight(role, project_id))
            .unwrap_or(false)
    }

    pub(super) fn begin(
        self,
        role: ChatSurfaceRole,
        project_id: &str,
        origin_persisted: PersistedManagerTarget,
        origin_draft: OriginDraftSnapshot,
        settings: Option<ManagerConversationSettingsDto>,
    ) -> Option<(u64, MaterializationHandle)> {
        self.tracker
            .try_update_value(|tracker| {
                tracker.begin(role, project_id, origin_persisted, origin_draft, settings)
            })
            .flatten()
    }

    pub(super) fn join_in_flight(
        self,
        role: ChatSurfaceRole,
        project_id: &str,
        current_persisted: PersistedManagerTarget,
    ) -> Option<JoinedMaterialization> {
        self.tracker
            .try_update_value(|tracker| tracker.join_in_flight(role, project_id, current_persisted))
            .flatten()
    }

    pub(super) fn claim_for_send(
        self,
        role: ChatSurfaceRole,
        project_id: &str,
    ) -> Option<MaterializationWaiter> {
        self.tracker
            .try_update_value(|tracker| tracker.claim_for_send(role, project_id))
            .flatten()
    }

    pub(super) fn detach_for_new_chat(
        self,
        role: ChatSurfaceRole,
        project_id: &str,
    ) -> Option<u64> {
        self.tracker
            .try_update_value(|tracker| tracker.detach_for_new_chat(role, project_id))
            .flatten()
    }

    pub(super) fn record_detached_attachments(
        self,
        attempt: u64,
        attachments: Vec<PersistedStagedAttachment>,
    ) {
        if self
            .tracker
            .try_update_value(|tracker| tracker.record_detached_attachments(attempt, attachments))
            .is_none()
        {
            web_sys::console::debug_1(&wasm_bindgen::JsValue::from_str(
                "manager materializer disposed",
            ));
        }
    }

    pub(super) fn take_detached_attachments(
        self,
        attempt: u64,
    ) -> Option<Vec<PersistedStagedAttachment>> {
        self.tracker
            .try_update_value(|tracker| tracker.take_detached_attachments(attempt))
            .flatten()
    }

    pub(super) fn finish(self, role: ChatSurfaceRole, project_id: &str, attempt: u64) {
        if self
            .tracker
            .try_update_value(|tracker| tracker.finish(role, project_id, attempt))
            .is_none()
        {
            web_sys::console::debug_1(&wasm_bindgen::JsValue::from_str(
                "manager materializer disposed",
            ));
        }
    }

    pub(super) fn mark_materialized_transition(self, role: ChatSurfaceRole, conversation_id: i64) {
        if self
            .tracker
            .try_update_value(|tracker| tracker.mark_materialized_transition(role, conversation_id))
            .is_none()
        {
            web_sys::console::debug_1(&wasm_bindgen::JsValue::from_str(
                "manager materializer disposed",
            ));
        }
    }

    pub(super) fn take_skip_dictation_cancel(
        self,
        role: ChatSurfaceRole,
        conversation_id: i64,
    ) -> bool {
        self.tracker
            .try_update_value(|tracker| tracker.take_skip_dictation_cancel(role, conversation_id))
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    use beamshift_contracts::{
        ManagerConversationDto, ManagerConversationResponse, SlashCommandDescriptor,
    };

    use super::{
        ComposerDraftContent, ComposerFocusTransition, MaterializationCompletion,
        MaterializationOutcome, MaterializationOwner, MaterializationTracker, NewChatActivityBlock,
        OriginDraftSnapshot, append_conversation_to_snapshot,
        apply_materialized_conversation_to_snapshot, merge_draft_quotes, merge_failed_send_draft,
        plan_draft_migration, plan_materialization_completion, plan_quotes_migration,
        plan_unmounted_send_persistence, should_materialize_on_blur,
    };
    use crate::chat_role::ChatSurfaceRole;
    use crate::client_state::PersistedManagerTarget;
    use crate::manager::{DraftKey, ThreadTarget};

    fn sample_conversation(id: i64) -> ManagerConversationDto {
        ManagerConversationDto {
            id,
            project_id: String::from("proj-1"),
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 100,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: Some(100),
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            imported_origin: None,
        }
    }

    #[test]
    fn blur_materialization_guard_requires_persisted_non_blank_draft_text() {
        let new_key = DraftKey {
            project_id: String::from("proj-1"),
            conversation_id: None,
        };
        let existing_key = DraftKey {
            project_id: String::from("proj-1"),
            conversation_id: Some(12),
        };
        let typed = ComposerDraftContent {
            draft_text: "draft prompt",
            has_quotes: false,
            has_attachments: false,
        };
        let blank = ComposerDraftContent {
            draft_text: "   \n\t ",
            has_quotes: false,
            has_attachments: false,
        };
        let empty = ComposerDraftContent {
            draft_text: "",
            has_quotes: false,
            has_attachments: false,
        };
        let with_quote_only = ComposerDraftContent {
            draft_text: "",
            has_quotes: true,
            has_attachments: false,
        };
        let with_attachment_only = ComposerDraftContent {
            draft_text: "",
            has_quotes: false,
            has_attachments: true,
        };

        assert!(should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            typed,
        ));
        assert!(should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            with_quote_only,
        ));
        assert!(should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            with_attachment_only,
        ));
        assert!(!should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            blank,
        ));
        assert!(!should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            empty,
        ));
        assert!(!should_materialize_on_blur(
            Some(&new_key),
            ComposerFocusTransition::StayedInside,
            NewChatActivityBlock::None,
            typed,
        ));
        assert!(!should_materialize_on_blur(
            Some(&existing_key),
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            typed,
        ));
        assert!(!should_materialize_on_blur(
            None,
            ComposerFocusTransition::LeftComposer,
            NewChatActivityBlock::None,
            typed,
        ));
        for block in [
            NewChatActivityBlock::Sending,
            NewChatActivityBlock::Deleting,
            NewChatActivityBlock::Dictating,
            NewChatActivityBlock::AlreadyMaterializing,
        ] {
            assert!(!should_materialize_on_blur(
                Some(&new_key),
                ComposerFocusTransition::LeftComposer,
                block,
                typed,
            ));
        }
    }

    #[test]
    fn plan_draft_migration_prefers_live_draft_and_preserves_non_empty_target() {
        assert_eq!(
            plan_draft_migration(Some("updated live"), "older stored", ""),
            Some(String::from("updated live"))
        );
        assert_eq!(
            plan_draft_migration(None, "stored before board switch", ""),
            Some(String::from("stored before board switch"))
        );
        assert_eq!(plan_draft_migration(Some(""), "older stored", ""), None);
        assert_eq!(
            plan_draft_migration(None, "stored", "existing target draft"),
            None
        );
    }

    #[test]
    fn plan_materialization_completion_covers_mounted_epoch_project_and_unmounted_cases() {
        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                Some("proj-1"),
                Some(ThreadTarget::NewChat),
                Some(3),
                PersistedManagerTarget::NewChat,
            ),
            MaterializationCompletion::ActivateInView
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                Some("proj-1"),
                Some(ThreadTarget::NewChat),
                Some(4),
                PersistedManagerTarget::NewChat,
            ),
            MaterializationCompletion::KeepCurrentView {
                clear_new_chat_slot: false,
            }
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                Some("proj-1"),
                Some(ThreadTarget::Selected(9)),
                Some(4),
                PersistedManagerTarget::Selected(9),
            ),
            MaterializationCompletion::KeepCurrentView {
                clear_new_chat_slot: true,
            }
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                Some("proj-2"),
                Some(ThreadTarget::Latest),
                Some(4),
                PersistedManagerTarget::NewChat,
            ),
            MaterializationCompletion::PersistDetached {
                update_persisted_target: true,
            }
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                Some("proj-2"),
                Some(ThreadTarget::Latest),
                Some(4),
                PersistedManagerTarget::Selected(9),
            ),
            MaterializationCompletion::PersistDetached {
                update_persisted_target: false,
            }
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::NewChat,
                None,
                None,
                None,
                PersistedManagerTarget::NewChat,
            ),
            MaterializationCompletion::PersistDetached {
                update_persisted_target: true,
            }
        );

        assert_eq!(
            plan_materialization_completion(
                "proj-1",
                3,
                PersistedManagerTarget::Latest,
                None,
                None,
                None,
                PersistedManagerTarget::Selected(5),
            ),
            MaterializationCompletion::PersistDetached {
                update_persisted_target: false,
            }
        );
    }

    #[test]
    fn plan_unmounted_send_persistence_updates_only_matching_detached_origin() {
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::NewChat,
                Some("proj-1"),
                PersistedManagerTarget::NewChat,
                42,
            ),
            None
        );
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::NewChat,
                None,
                PersistedManagerTarget::NewChat,
                42,
            ),
            Some(42)
        );
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::Latest,
                None,
                PersistedManagerTarget::Latest,
                42,
            ),
            Some(42)
        );
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::NewChat,
                Some("proj-2"),
                PersistedManagerTarget::NewChat,
                42,
            ),
            Some(42)
        );
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::NewChat,
                None,
                PersistedManagerTarget::Selected(10),
                42,
            ),
            None
        );
        assert_eq!(
            plan_unmounted_send_persistence(
                "proj-1",
                PersistedManagerTarget::Selected(42),
                None,
                PersistedManagerTarget::Selected(42),
                42,
            ),
            None
        );
    }

    #[test]
    fn merge_failed_send_draft_preserves_saved_and_newly_typed_text() {
        assert_eq!(merge_failed_send_draft("", ""), "");
        assert_eq!(merge_failed_send_draft("   ", "\n\t"), "");
        assert_eq!(merge_failed_send_draft("original", ""), "original");
        assert_eq!(merge_failed_send_draft("original", "   "), "original");
        assert_eq!(
            merge_failed_send_draft("", "typed during send"),
            "typed during send"
        );
        assert_eq!(
            merge_failed_send_draft("   ", "typed during send"),
            "typed during send"
        );
        assert_eq!(
            merge_failed_send_draft("original", "typed during send"),
            "original\n\ntyped during send"
        );
        assert_eq!(
            merge_failed_send_draft("identical", "identical"),
            "identical"
        );
    }

    #[test]
    fn plan_quotes_migration_and_merge_deduplicate_without_clobbering_target() {
        let live = vec![String::from("q1"), String::from("q2")];
        let stored = vec![String::from("stored")];
        let existing = vec![String::from("already")];
        assert_eq!(
            plan_quotes_migration(Some(&live), &stored, &[]),
            Some(live.clone())
        );
        assert_eq!(plan_quotes_migration(None, &stored, &[]), Some(stored));
        assert_eq!(plan_quotes_migration(None, &live, &existing), None);
        assert_eq!(
            merge_draft_quotes(
                &live,
                &[String::from("q2"), String::from("q3"), String::new()]
            ),
            vec!["q1", "q2", "q3"]
        );
    }

    #[test]
    fn materialization_tracker_deduplicates_blurs_and_coordinates_join_detach_and_send() {
        let mut tracker = MaterializationTracker::default();
        let role = ChatSurfaceRole::Manager;
        let started = tracker.begin(
            role,
            "proj-1",
            PersistedManagerTarget::NewChat,
            OriginDraftSnapshot {
                text: String::from("first draft"),
                quotes: vec![String::from("quoted line")],
            },
            None,
        );
        assert!(started.is_some());
        assert!(tracker.is_in_flight(role, "proj-1"));
        assert!(!tracker.is_in_flight(ChatSurfaceRole::CodingSession, "proj-1"));
        assert!(
            tracker
                .begin(
                    role,
                    "proj-1",
                    PersistedManagerTarget::NewChat,
                    OriginDraftSnapshot {
                        text: String::from("dup"),
                        ..OriginDraftSnapshot::default()
                    },
                    None,
                )
                .is_none()
        );

        let Some((attempt, handle)) = started else {
            return;
        };
        assert!(
            tracker
                .join_in_flight(role, "proj-1", PersistedManagerTarget::Selected(9))
                .is_none()
        );
        let joined = tracker.join_in_flight(role, "proj-1", PersistedManagerTarget::NewChat);
        assert!(joined.is_some());
        let Some(mut joined) = joined else {
            return;
        };
        assert_eq!(joined.origin_draft.text, "first draft");
        assert_eq!(joined.origin_draft.quotes, vec!["quoted line"]);

        let waiter = tracker.claim_for_send(role, "proj-1");
        assert!(waiter.is_some());
        assert!(
            tracker
                .join_in_flight(role, "proj-1", PersistedManagerTarget::NewChat)
                .is_none()
        );
        let Some(mut send_waiter) = waiter else {
            return;
        };

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert_eq!(Pin::new(&mut joined.waiter).poll(&mut cx), Poll::Pending);
        assert_eq!(Pin::new(&mut send_waiter).poll(&mut cx), Poll::Pending);

        let created = sample_conversation(42);
        tracker.finish(role, "proj-1", attempt);
        assert!(!tracker.is_in_flight(role, "proj-1"));
        let owner = handle.resolve(created.clone());
        assert_eq!(owner, MaterializationOwner::Send);
        let expected = MaterializationOutcome::Created {
            conversation: created,
            owner: MaterializationOwner::Send,
        };
        assert_eq!(
            Pin::new(&mut send_waiter).poll(&mut cx),
            Poll::Ready(expected.clone())
        );
        assert_eq!(
            Pin::new(&mut joined.waiter).poll(&mut cx),
            Poll::Ready(expected)
        );
    }

    #[test]
    fn materialization_tracker_transfers_ownership_to_remounted_view_and_supports_detach() {
        let mut tracker = MaterializationTracker::default();
        let role = ChatSurfaceRole::Manager;
        let Some((attempt_one, handle_one)) = tracker.begin(
            role,
            "proj-1",
            PersistedManagerTarget::NewChat,
            OriginDraftSnapshot {
                text: String::from("draft one"),
                ..OriginDraftSnapshot::default()
            },
            None,
        ) else {
            return;
        };
        let Some(mut first_join) =
            tracker.join_in_flight(role, "proj-1", PersistedManagerTarget::NewChat)
        else {
            return;
        };
        let Some(mut second_join) =
            tracker.join_in_flight(role, "proj-1", PersistedManagerTarget::NewChat)
        else {
            return;
        };
        assert_ne!(first_join.join_id, second_join.join_id);

        assert_eq!(
            tracker.detach_for_new_chat(role, "proj-1"),
            Some(attempt_one)
        );
        assert!(!tracker.is_in_flight(role, "proj-1"));
        assert_eq!(tracker.detach_for_new_chat(role, "proj-1"), None);

        let second_attempt = tracker.begin(
            role,
            "proj-1",
            PersistedManagerTarget::NewChat,
            OriginDraftSnapshot {
                text: String::from("draft two"),
                ..OriginDraftSnapshot::default()
            },
            None,
        );
        assert!(second_attempt.is_some());
        tracker.finish(role, "proj-1", attempt_one);
        assert!(tracker.is_in_flight(role, "proj-1"));

        let created = sample_conversation(77);
        let owner = handle_one.resolve(created.clone());
        assert_eq!(owner, MaterializationOwner::JoinedView(second_join.join_id));

        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let expected = MaterializationOutcome::Created {
            conversation: created,
            owner: MaterializationOwner::JoinedView(second_join.join_id),
        };
        assert_eq!(
            Pin::new(&mut first_join.waiter).poll(&mut cx),
            Poll::Ready(expected.clone())
        );
        assert_eq!(
            Pin::new(&mut second_join.waiter).poll(&mut cx),
            Poll::Ready(expected)
        );

        let mut snapshot = Some(ManagerConversationResponse {
            conversations: vec![sample_conversation(10)],
            active_conversation: Some(sample_conversation(10)),
            blocks: Vec::new(),
            has_more_before: false,
            oldest_loaded_block_id: None,
            newest_loaded_block_id: None,
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            available_commands: vec![SlashCommandDescriptor {
                name: String::from("compact"),
                description: String::from("Compact context"),
                argument_hint: Some(String::from("[instructions]")),
            }],
            is_running: true,
            has_background_work: true,
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
        });
        append_conversation_to_snapshot(&mut snapshot, sample_conversation(77));
        assert!(snapshot.as_ref().is_some_and(|resp| {
            resp.active_conversation.as_ref().map(|c| c.id) == Some(10)
                && resp.conversations.iter().any(|c| c.id == 77)
                && resp.is_running
                && resp.has_background_work
        }));
        apply_materialized_conversation_to_snapshot(&mut snapshot, sample_conversation(77), None);
        assert!(snapshot.as_ref().is_some_and(|resp| {
            resp.active_conversation.as_ref().map(|c| c.id) == Some(77)
                && resp.conversations.iter().filter(|c| c.id == 77).count() == 1
                && !resp.is_running
                && !resp.has_background_work
                && resp.available_commands.is_empty()
        }));
    }
}
