// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::rc::Rc;
use std::task::{Poll, Waker};

use beamshift_contracts::{
    ChatSubscriptionScope, ClientMessage, DraftScopeKindWire, GetServerDraftResponse,
    ManagerBlocksTailResponse, PutServerDraftRequest, WsSaveDraftOutcome,
};

use crate::api::{ClientApiError, PutServerDraftOutcome};

pub type ConversationTailFn = Rc<dyn Fn(ManagerBlocksTailResponse)>;
pub type DraftSnapshotFn = Rc<dyn Fn(GetServerDraftResponse)>;

const MAX_PENDING_DRAFT_REQUESTS: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum RealtimeLink {
    #[default]
    Unsupported,
    Ready,
    Interrupted,
}

struct ReplySlot<T> {
    result: Option<Result<T, ClientApiError>>,
    waker: Option<Waker>,
}

struct ReplySender<T> {
    slot: Rc<RefCell<ReplySlot<T>>>,
}

impl<T> ReplySender<T> {
    fn resolve(&self, result: Result<T, ClientApiError>) {
        let waker = {
            let mut slot = self.slot.borrow_mut();
            if slot.result.is_none() {
                slot.result = Some(result);
            }
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl<T> Drop for ReplySender<T> {
    fn drop(&mut self) {
        self.resolve(Err(ClientApiError::Network));
    }
}

fn reply_channel<T>() -> (
    ReplySender<T>,
    impl Future<Output = Result<T, ClientApiError>>,
) {
    let slot = Rc::new(RefCell::new(ReplySlot {
        result: None,
        waker: None,
    }));
    let sender = ReplySender {
        slot: Rc::clone(&slot),
    };
    let reply = poll_fn(move |cx| {
        let mut slot = slot.borrow_mut();
        if let Some(result) = slot.result.take() {
            return Poll::Ready(result);
        }
        slot.waker = Some(cx.waker().clone());
        Poll::Pending
    });
    (sender, reply)
}

struct ConversationSub {
    scope: ChatSubscriptionScope,
    conversation_id: i64,
    after_block_id: i64,
    live: bool,
    on_tail: ConversationTailFn,
}

impl ConversationSub {
    fn subscribe_message(&self, sub_id: u64) -> ClientMessage {
        ClientMessage::SubscribeConversation {
            sub_id,
            scope: self.scope.clone(),
            conversation_id: self.conversation_id,
            after_block_id: self.after_block_id,
        }
    }
}

struct DraftSub {
    project_id: Option<String>,
    scope_kind: DraftScopeKindWire,
    target_id: String,
    live: bool,
    on_snapshot: DraftSnapshotFn,
}

impl DraftSub {
    fn subscribe_message(&self, sub_id: u64) -> ClientMessage {
        ClientMessage::SubscribeDraft {
            sub_id,
            project_id: self.project_id.clone(),
            scope_kind: self.scope_kind,
            target_id: self.target_id.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct RealtimeRegistry {
    link: RealtimeLink,
    last_id: u64,
    conversations: BTreeMap<u64, ConversationSub>,
    drafts: BTreeMap<u64, DraftSub>,
    saves: BTreeMap<u64, ReplySender<PutServerDraftOutcome>>,
    deletes: BTreeMap<u64, ReplySender<()>>,
}

impl RealtimeRegistry {
    pub(super) const fn link(&self) -> RealtimeLink {
        self.link
    }

    pub(super) fn accept_hello(&mut self, realtime_sync: bool) -> Vec<ClientMessage> {
        self.fail_pending_requests();
        self.link = if realtime_sync {
            RealtimeLink::Ready
        } else {
            RealtimeLink::Unsupported
        };
        self.resubscribe_all()
    }

    pub(super) fn interrupt(&mut self) {
        if self.link == RealtimeLink::Ready {
            self.link = RealtimeLink::Interrupted;
        }
        self.mark_none_live();
        self.fail_pending_requests();
    }

    pub(super) fn fail_pending_requests(&mut self) {
        self.saves.clear();
        self.deletes.clear();
    }

    pub(super) fn resubscribe_all(&mut self) -> Vec<ClientMessage> {
        self.mark_none_live();
        if self.link != RealtimeLink::Ready {
            return Vec::new();
        }
        let conversations = self
            .conversations
            .iter()
            .map(|(sub_id, sub)| sub.subscribe_message(*sub_id));
        let drafts = self
            .drafts
            .iter()
            .map(|(sub_id, sub)| sub.subscribe_message(*sub_id));
        conversations.chain(drafts).collect()
    }

    fn mark_none_live(&mut self) {
        for sub in self.conversations.values_mut() {
            sub.live = false;
        }
        for sub in self.drafts.values_mut() {
            sub.live = false;
        }
    }

    const fn allocate_id(&mut self) -> u64 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    fn when_ready(&self, message: ClientMessage) -> Option<ClientMessage> {
        (self.link == RealtimeLink::Ready).then_some(message)
    }

    pub(super) fn add_conversation(
        &mut self,
        scope: ChatSubscriptionScope,
        conversation_id: i64,
        after_block_id: i64,
        on_tail: ConversationTailFn,
    ) -> (u64, Option<ClientMessage>) {
        let sub_id = self.allocate_id();
        let sub = ConversationSub {
            scope,
            conversation_id,
            after_block_id,
            live: false,
            on_tail,
        };
        let message = self.when_ready(sub.subscribe_message(sub_id));
        drop(self.conversations.insert(sub_id, sub));
        (sub_id, message)
    }

    pub(super) fn restart_conversation(
        &mut self,
        sub_id: u64,
        after_block_id: i64,
    ) -> Option<(u64, Vec<ClientMessage>)> {
        let sub = self.conversations.remove(&sub_id)?;
        let unsubscribe = self.when_ready(ClientMessage::UnsubscribeConversation { sub_id });
        let (next_id, subscribe) =
            self.add_conversation(sub.scope, sub.conversation_id, after_block_id, sub.on_tail);
        Some((next_id, unsubscribe.into_iter().chain(subscribe).collect()))
    }

    pub(super) fn remove_conversation(&mut self, sub_id: u64) -> Option<ClientMessage> {
        let removed = self.conversations.remove(&sub_id);
        removed.and_then(|_| self.when_ready(ClientMessage::UnsubscribeConversation { sub_id }))
    }

    pub(super) fn is_conversation_live(&self, sub_id: u64) -> bool {
        self.conversations.get(&sub_id).is_some_and(|sub| sub.live)
    }

    pub(super) fn accept_tail(
        &mut self,
        sub_id: u64,
        tail: &ManagerBlocksTailResponse,
    ) -> Option<ConversationTailFn> {
        let sub = self.conversations.get_mut(&sub_id)?;
        sub.live = !tail.delta.reset_required;
        if sub.live
            && let Some(newest) = tail.delta.newest_loaded_block_id
        {
            sub.after_block_id = newest;
        }
        Some(Rc::clone(&sub.on_tail))
    }

    pub(super) fn add_draft(
        &mut self,
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
        on_snapshot: DraftSnapshotFn,
    ) -> (u64, Option<ClientMessage>) {
        let sub_id = self.allocate_id();
        let sub = DraftSub {
            project_id,
            scope_kind,
            target_id,
            live: false,
            on_snapshot,
        };
        let message = self.when_ready(sub.subscribe_message(sub_id));
        drop(self.drafts.insert(sub_id, sub));
        (sub_id, message)
    }

    pub(super) fn remove_draft(&mut self, sub_id: u64) -> Option<ClientMessage> {
        let removed = self.drafts.remove(&sub_id);
        removed.and_then(|_| self.when_ready(ClientMessage::UnsubscribeDraft { sub_id }))
    }

    pub(super) fn is_draft_live(&self, sub_id: u64) -> bool {
        self.drafts.get(&sub_id).is_some_and(|sub| sub.live)
    }

    pub(super) fn accept_draft_snapshot(&mut self, sub_id: u64) -> Option<DraftSnapshotFn> {
        let sub = self.drafts.get_mut(&sub_id)?;
        sub.live = true;
        Some(Rc::clone(&sub.on_snapshot))
    }

    fn can_begin_request(&self) -> bool {
        self.link == RealtimeLink::Ready
            && self.saves.len().saturating_add(self.deletes.len()) < MAX_PENDING_DRAFT_REQUESTS
    }

    pub(super) fn begin_save(
        &mut self,
        project_id: Option<String>,
        request: PutServerDraftRequest,
    ) -> Option<(
        ClientMessage,
        impl Future<Output = Result<PutServerDraftOutcome, ClientApiError>> + use<>,
    )> {
        if !self.can_begin_request() {
            return None;
        }
        let req_id = self.allocate_id();
        let (sender, reply) = reply_channel();
        drop(self.saves.insert(req_id, sender));
        let message = ClientMessage::SaveDraft {
            req_id,
            project_id,
            request,
        };
        Some((message, reply))
    }

    pub(super) fn begin_delete(
        &mut self,
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
        expected_revision: Option<i64>,
    ) -> Option<(
        ClientMessage,
        impl Future<Output = Result<(), ClientApiError>> + use<>,
    )> {
        if !self.can_begin_request() {
            return None;
        }
        let req_id = self.allocate_id();
        let (sender, reply) = reply_channel();
        drop(self.deletes.insert(req_id, sender));
        let message = ClientMessage::DeleteDraft {
            req_id,
            project_id,
            scope_kind,
            target_id,
            expected_revision,
        };
        Some((message, reply))
    }

    pub(super) fn finish_save(&mut self, req_id: u64, outcome: WsSaveDraftOutcome) {
        if let Some(sender) = self.saves.remove(&req_id) {
            sender.resolve(match outcome {
                WsSaveDraftOutcome::Saved(saved) => Ok(PutServerDraftOutcome::Saved(saved)),
                WsSaveDraftOutcome::Conflict(conflict) => {
                    Ok(PutServerDraftOutcome::Conflict(conflict))
                }
                WsSaveDraftOutcome::Error {
                    status,
                    code,
                    message,
                } => Err(ClientApiError::Server {
                    status,
                    code,
                    message,
                    details: None,
                }),
            });
        }
    }

    pub(super) fn finish_delete(&mut self, req_id: u64, result: Result<(), ClientApiError>) {
        if let Some(sender) = self.deletes.remove(&req_id) {
            sender.resolve(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::Future;
    use std::pin::pin;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    use beamshift_contracts::{
        ChatSubscriptionScope, ClientMessage, DraftScopeKindWire, GetServerDraftResponse,
        ManagerBlocksTailResponse, ManagerTailDeltaDto, PutServerDraftRequest,
        PutServerDraftResponse, ServerDraftConflictResponse, WsSaveDraftOutcome,
    };

    use super::{MAX_PENDING_DRAFT_REQUESTS, RealtimeLink, RealtimeRegistry};
    use crate::api::{ClientApiError, PutServerDraftOutcome};

    fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        pin!(future).as_mut().poll(&mut cx)
    }

    fn manager_scope() -> ChatSubscriptionScope {
        ChatSubscriptionScope::Manager {
            project_id: String::from("proj-1"),
        }
    }

    fn tail(newest: Option<i64>, reset_required: bool) -> ManagerBlocksTailResponse {
        ManagerBlocksTailResponse {
            conversation_id: 7,
            delta: ManagerTailDeltaDto {
                reset_required,
                newest_loaded_block_id: newest,
                ..ManagerTailDeltaDto::default()
            },
            conversations: Vec::new(),
            active_conversation: None,
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            is_running: false,
            has_background_work: false,
            background_tasks: Vec::new(),
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
            available_commands: Vec::new(),
        }
    }

    fn subscribe_message(sub_id: u64, after_block_id: i64) -> ClientMessage {
        ClientMessage::SubscribeConversation {
            sub_id,
            scope: manager_scope(),
            conversation_id: 7,
            after_block_id,
        }
    }

    fn save_request(body: &str) -> PutServerDraftRequest {
        PutServerDraftRequest {
            scope_kind: DraftScopeKindWire::ManagerChat,
            target_id: String::from("7"),
            body: body.to_owned(),
            title: None,
            attachment_ids: Vec::new(),
            quotes: Vec::new(),
            expected_revision: Some(1),
        }
    }

    #[test]
    fn reconnect_resubscribes_conversation_from_latest_watermark() {
        let mut registry = RealtimeRegistry::default();
        let (sub_id, before_hello) =
            registry.add_conversation(manager_scope(), 7, 10, Rc::new(|_| {}));
        assert_eq!(before_hello, None);
        assert_eq!(
            registry.accept_hello(true),
            vec![subscribe_message(sub_id, 10)]
        );
        assert!(!registry.is_conversation_live(sub_id));

        assert!(
            registry
                .accept_tail(sub_id, &tail(Some(14), false))
                .is_some()
        );
        assert!(registry.is_conversation_live(sub_id));
        assert!(registry.accept_tail(sub_id, &tail(None, false)).is_some());

        registry.interrupt();
        assert!(!registry.is_conversation_live(sub_id));
        assert_eq!(registry.link(), RealtimeLink::Interrupted);
        assert_eq!(
            registry.accept_hello(true),
            vec![subscribe_message(sub_id, 14)]
        );
    }

    #[test]
    fn reset_tail_keeps_watermark_and_hands_updates_back_to_http() {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(true).is_empty());
        let (sub_id, subscribed) =
            registry.add_conversation(manager_scope(), 7, 10, Rc::new(|_| {}));
        assert_eq!(subscribed, Some(subscribe_message(sub_id, 10)));

        assert!(
            registry
                .accept_tail(sub_id, &tail(Some(900), true))
                .is_some()
        );
        assert!(!registry.is_conversation_live(sub_id));
        assert_eq!(
            registry.resubscribe_all(),
            vec![subscribe_message(sub_id, 10)]
        );
    }

    #[test]
    fn restarted_conversation_ignores_tails_of_the_replaced_subscription() {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(true).is_empty());
        let received = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&received);
        let (old_id, _) = registry.add_conversation(
            manager_scope(),
            7,
            10,
            Rc::new(move |tail| {
                sink.borrow_mut().push(tail.delta.newest_loaded_block_id);
            }),
        );

        let restarted = registry.restart_conversation(old_id, 20);
        let new_id = restarted.as_ref().map_or(0, |(id, _)| *id);
        assert_ne!(new_id, old_id);
        assert_eq!(
            restarted.map(|(_, messages)| messages),
            Some(vec![
                ClientMessage::UnsubscribeConversation { sub_id: old_id },
                subscribe_message(new_id, 20),
            ])
        );
        assert!(
            registry
                .accept_tail(old_id, &tail(Some(12), false))
                .is_none()
        );
        if let Some(on_tail) = registry.accept_tail(new_id, &tail(Some(21), false)) {
            on_tail(tail(Some(21), false));
        }
        assert_eq!(*received.borrow(), vec![Some(21)]);
        assert_eq!(
            registry.remove_conversation(new_id),
            Some(ClientMessage::UnsubscribeConversation { sub_id: new_id })
        );
        assert!(registry.resubscribe_all().is_empty());
    }

    #[test]
    fn draft_subscription_survives_reconnect_and_delivers_snapshots() {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(true).is_empty());
        let received = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&received);
        let (sub_id, subscribed) = registry.add_draft(
            Some(String::from("proj-1")),
            DraftScopeKindWire::BoardTask,
            String::from("task:3:title"),
            Rc::new(move |response: GetServerDraftResponse| {
                sink.borrow_mut().push(response.revision);
            }),
        );
        let expected = ClientMessage::SubscribeDraft {
            sub_id,
            project_id: Some(String::from("proj-1")),
            scope_kind: DraftScopeKindWire::BoardTask,
            target_id: String::from("task:3:title"),
        };
        assert_eq!(subscribed, Some(expected.clone()));

        if let Some(on_snapshot) = registry.accept_draft_snapshot(sub_id) {
            on_snapshot(GetServerDraftResponse {
                draft: None,
                revision: Some(4),
            });
        }
        assert_eq!(*received.borrow(), vec![Some(4)]);
        assert!(registry.is_draft_live(sub_id));

        registry.interrupt();
        assert!(!registry.is_draft_live(sub_id));
        assert_eq!(registry.accept_hello(true), vec![expected]);
        assert_eq!(
            registry.remove_draft(sub_id),
            Some(ClientMessage::UnsubscribeDraft { sub_id })
        );
        assert!(registry.accept_draft_snapshot(sub_id).is_none());
    }

    #[test]
    fn disconnect_fails_every_waiting_draft_request() -> Result<(), &'static str> {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(true).is_empty());
        let (_, save) = registry
            .begin_save(None, save_request("hello"))
            .ok_or("save should start while ready")?;
        let (_, delete) = registry
            .begin_delete(
                None,
                DraftScopeKindWire::ScratchChat,
                String::from("new"),
                None,
            )
            .ok_or("delete should start while ready")?;
        let mut save = pin!(save);
        assert!(poll_once(save.as_mut()).is_pending());

        registry.interrupt();
        assert_eq!(
            poll_once(save.as_mut()),
            Poll::Ready(Err(ClientApiError::Network))
        );
        assert_eq!(poll_once(delete), Poll::Ready(Err(ClientApiError::Network)));
        assert!(registry.begin_save(None, save_request("again")).is_none());
        Ok(())
    }

    #[test]
    fn draft_replies_resolve_their_own_request() -> Result<(), &'static str> {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(true).is_empty());
        let mut started = Vec::new();
        for body in ["saved", "conflicted", "refused"] {
            let (message, reply) = registry
                .begin_save(None, save_request(body))
                .ok_or("save should start while ready")?;
            let ClientMessage::SaveDraft { req_id, .. } = message else {
                return Err("expected a save message");
            };
            started.push((req_id, reply));
        }
        let saved = PutServerDraftResponse {
            draft: None,
            revision: Some(2),
        };
        let conflict = ServerDraftConflictResponse {
            code: String::from("draft_revision_conflict"),
            message: String::from("stale"),
            draft: None,
            revision: Some(5),
        };
        let refused = WsSaveDraftOutcome::Error {
            status: 404,
            code: Some(String::from("not_found")),
            message: String::from("Resource not found."),
        };
        let outcomes = [
            refused,
            WsSaveDraftOutcome::Conflict(conflict.clone()),
            WsSaveDraftOutcome::Saved(saved.clone()),
        ];
        for ((req_id, _), outcome) in started.iter().rev().zip(outcomes) {
            registry.finish_save(*req_id, outcome);
        }
        let results: Vec<_> = started
            .into_iter()
            .map(|(_, reply)| poll_once(reply))
            .collect();
        assert_eq!(
            results,
            vec![
                Poll::Ready(Ok(PutServerDraftOutcome::Saved(saved))),
                Poll::Ready(Ok(PutServerDraftOutcome::Conflict(conflict))),
                Poll::Ready(Err(ClientApiError::Server {
                    status: 404,
                    code: Some(String::from("not_found")),
                    message: String::from("Resource not found."),
                    details: None,
                })),
            ]
        );
        Ok(())
    }

    #[test]
    fn older_servers_and_full_request_queues_never_start_a_request() {
        let mut registry = RealtimeRegistry::default();
        assert!(registry.accept_hello(false).is_empty());
        assert_eq!(registry.link(), RealtimeLink::Unsupported);
        assert!(registry.begin_save(None, save_request("x")).is_none());
        registry.interrupt();
        assert_eq!(registry.link(), RealtimeLink::Unsupported);

        assert!(registry.accept_hello(true).is_empty());
        let mut waiting = Vec::new();
        for _ in 0..MAX_PENDING_DRAFT_REQUESTS {
            waiting.extend(registry.begin_save(None, save_request("x")));
        }
        assert_eq!(waiting.len(), MAX_PENDING_DRAFT_REQUESTS);
        assert!(registry.begin_save(None, save_request("x")).is_none());
    }
}
