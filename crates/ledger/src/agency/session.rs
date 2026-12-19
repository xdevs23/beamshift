// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;
use beamshift_core::ledger::{
    Block, BlockId, CasOutcome, Conversation, ConversationId, CursorAdvance, LedgerStore,
    ObservedState,
};
use tokio::sync::Mutex as TickLock;
use tokio::task::{self, JoinError};

use crate::agency::queue::queued_state;
use crate::agency::ratchet::{self, CursorPosition, RatchetPlan};
use crate::agency::{Agency, WorkRequest};
use crate::reactivity::{ReadSignal, WriteSignal, create_signal};

pub struct SessionActor<S> {
    store: Arc<S>,
    latched: ReadSignal<bool>,
    set_latched: WriteSignal<bool>,
    dispatch_records: Mutex<HashMap<ConversationId, Arc<TickLock<DispatchRecord>>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TickReason {
    Wake,
    AfterTurn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickOutcome {
    pub plan: RatchetPlan,
    pub cursor_advance: Option<CursorAdvance>,
    pub materialized: Vec<BlockId>,
    pub dispatch: Vec<WorkRequest>,
}

#[derive(Debug)]
pub enum SessionError<E> {
    ConversationNotFound {
        conversation_id: ConversationId,
    },
    LoadConversation {
        conversation_id: ConversationId,
        source: E,
    },
    ListBlocks {
        conversation_id: ConversationId,
        source: E,
    },
    AdvanceCursor {
        conversation_id: ConversationId,
        source: E,
    },
    DeliverQueued {
        conversation_id: ConversationId,
        source: E,
    },
    StoreTask {
        conversation_id: ConversationId,
        source: JoinError,
    },
}

impl<E> fmt::Display for SessionError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConversationNotFound { conversation_id } => {
                write!(formatter, "conversation {conversation_id} not found")
            }
            Self::LoadConversation {
                conversation_id, ..
            } => write!(formatter, "failed to load conversation {conversation_id}"),
            Self::ListBlocks {
                conversation_id, ..
            } => write!(
                formatter,
                "failed to list the blocks of conversation {conversation_id}"
            ),
            Self::AdvanceCursor {
                conversation_id, ..
            } => write!(
                formatter,
                "failed to advance the cursor of conversation {conversation_id}"
            ),
            Self::DeliverQueued {
                conversation_id, ..
            } => write!(
                formatter,
                "failed to deliver queued messages of conversation {conversation_id}"
            ),
            Self::StoreTask {
                conversation_id, ..
            } => write!(
                formatter,
                "store task for conversation {conversation_id} did not complete"
            ),
        }
    }
}

impl<E: Error + 'static> Error for SessionError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConversationNotFound { .. } => None,
            Self::LoadConversation { source, .. }
            | Self::ListBlocks { source, .. }
            | Self::AdvanceCursor { source, .. }
            | Self::DeliverQueued { source, .. } => Some(source),
            Self::StoreTask { source, .. } => Some(source),
        }
    }
}

#[derive(Default)]
struct DispatchRecord {
    snapshot: Option<ObservedState>,
    dispatched: Vec<WorkRequest>,
    in_flight_turn: bool,
    turn_started_on: Option<i64>,
}

impl DispatchRecord {
    fn admit(&mut self, snapshot: ObservedState, work: Vec<WorkRequest>) -> Vec<WorkRequest> {
        if self.snapshot != Some(snapshot) {
            self.snapshot = Some(snapshot);
            self.dispatched.clear();
        }
        let fresh: Vec<WorkRequest> = work
            .into_iter()
            .filter(|request| !self.dispatched.contains(request))
            .collect();
        self.dispatched.extend(fresh.iter().copied());
        fresh
    }
}

impl<S: LedgerStore + 'static> SessionActor<S> {
    #[must_use]
    pub fn new(store: Arc<S>) -> Self {
        let (latched, set_latched) = create_signal(true);
        Self {
            store,
            latched,
            set_latched,
            dispatch_records: Mutex::new(HashMap::new()),
        }
    }

    pub fn unlatch(&self) {
        self.set_latched.set(false);
    }

    pub fn latch(&self) {
        self.set_latched.set(true);
    }

    #[must_use]
    pub fn is_latched(&self) -> bool {
        self.latched.get()
    }

    pub async fn mark_turn_finished(&self, conversation_id: ConversationId) {
        let record = self.conversation_record(conversation_id);
        let mut record = record.lock().await;
        record.in_flight_turn = false;
    }

    pub fn forget_conversation(&self, conversation_id: ConversationId) {
        with_locked(&self.dispatch_records, |records| {
            if records.remove(&conversation_id).is_none() {
                tracing::debug!(
                    conversation_id = conversation_id.as_i64(),
                    "dispatch record already absent during conversation cleanup"
                );
            }
        });
    }

    pub async fn tick(
        &self,
        conversation_id: ConversationId,
    ) -> Result<TickOutcome, SessionError<S::Error>> {
        self.tick_with_reason(conversation_id, TickReason::Wake)
            .await
    }

    pub async fn tick_after_turn(
        &self,
        conversation_id: ConversationId,
    ) -> Result<TickOutcome, SessionError<S::Error>> {
        self.tick_with_reason(conversation_id, TickReason::AfterTurn)
            .await
    }

    async fn tick_with_reason(
        &self,
        conversation_id: ConversationId,
        reason: TickReason,
    ) -> Result<TickOutcome, SessionError<S::Error>> {
        let record_lock = self.conversation_record(conversation_id);
        let mut record = record_lock.lock().await;
        let mut cursor_advance = None;
        let mut materialized = Vec::new();
        let (plan, stood_down, progress_tail_id) = loop {
            let (conversation, blocks) = match self.load(conversation_id).await {
                Ok(loaded) => loaded,
                Err(err @ SessionError::ConversationNotFound { .. }) => {
                    drop(record);
                    drop(record_lock);
                    self.prune_conversation_record(conversation_id);
                    return Err(err);
                }
                Err(err) => return Err(err),
            };
            let plan = ratchet::evaluate(&conversation, &blocks);
            if let Some(to) = plan.cursor_advanced_to {
                let advance = self
                    .on_store(conversation_id, move |store| {
                        store.advance_cursor(conversation_id, to)
                    })
                    .await?
                    .map_err(|source| SessionError::AdvanceCursor {
                        conversation_id,
                        source,
                    })?;
                cursor_advance = Some(advance);
            }
            let progress_tail = substantive_tail_block_id(&blocks);
            if record.in_flight_turn || self.is_latched() {
                break (plan, false, progress_tail);
            }
            let observed = plan.observed_after_advance();
            let settled_conversation = Conversation {
                last_processed_block_id: observed.cursor_block_id,
                ..conversation
            };
            let batch = if ratchet::drain_admissible(&settled_conversation, &blocks) {
                queued_state(&settled_conversation, &blocks).materialization_batch()
            } else {
                Vec::new()
            };
            if batch.is_empty() {
                break (plan, false, progress_tail);
            }
            let appended = self
                .on_store(conversation_id, move |store| {
                    store.append_blocks_if_unchanged(conversation_id, observed, &batch)
                })
                .await?
                .map_err(|source| SessionError::DeliverQueued {
                    conversation_id,
                    source,
                })?;
            match appended {
                CasOutcome::Appended(ids) => materialized.extend(ids),
                CasOutcome::Stale { .. } => break (plan, true, progress_tail),
            }
        };
        let observed = plan.observed_after_advance();
        let empty_turn_stalled =
            is_empty_turn_stalled(reason, record.turn_started_on, progress_tail_id);
        let allow_model_turn = !self.is_latched() && !record.in_flight_turn && !empty_turn_stalled;
        let dispatch = if stood_down {
            Vec::new()
        } else {
            let admitted = record.admit(observed, work_for(&plan, allow_model_turn));
            if admitted.contains(&WorkRequest::ModelTurn) {
                record.in_flight_turn = true;
                record.turn_started_on = Some(progress_tail_id);
            }
            admitted
        };
        Ok(TickOutcome {
            plan,
            cursor_advance,
            materialized,
            dispatch,
        })
    }

    fn conversation_record(
        &self,
        conversation_id: ConversationId,
    ) -> Arc<TickLock<DispatchRecord>> {
        with_locked(&self.dispatch_records, |records| {
            Arc::clone(records.entry(conversation_id).or_default())
        })
    }

    fn prune_conversation_record(&self, conversation_id: ConversationId) {
        with_locked(&self.dispatch_records, |records| {
            if records
                .get(&conversation_id)
                .is_some_and(|lock| Arc::strong_count(lock) == 1)
                && records.remove(&conversation_id).is_none()
            {
                tracing::debug!(
                    conversation_id = conversation_id.as_i64(),
                    "dispatch record already pruned"
                );
            }
        });
    }

    async fn load(
        &self,
        conversation_id: ConversationId,
    ) -> Result<(Conversation, Vec<Block>), SessionError<S::Error>> {
        self.on_store(conversation_id, move |store| {
            let conversation = store
                .get_conversation(conversation_id)
                .map_err(|source| SessionError::LoadConversation {
                    conversation_id,
                    source,
                })?
                .ok_or(SessionError::ConversationNotFound { conversation_id })?;
            let blocks =
                store
                    .list_blocks(conversation_id)
                    .map_err(|source| SessionError::ListBlocks {
                        conversation_id,
                        source,
                    })?;
            Ok((conversation, blocks))
        })
        .await?
    }

    async fn on_store<T: Send + 'static>(
        &self,
        conversation_id: ConversationId,
        work: impl FnOnce(&S) -> T + Send + 'static,
    ) -> Result<T, SessionError<S::Error>> {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || work(&store))
            .await
            .map_err(|source| SessionError::StoreTask {
                conversation_id,
                source,
            })
    }
}

fn substantive_tail_block_id(blocks: &[Block]) -> i64 {
    blocks
        .iter()
        .rev()
        .find(|block| !block.frontier_transparent())
        .map_or(0, |block| block.id.as_i64())
}

fn is_empty_turn_stalled(
    reason: TickReason,
    turn_started_on: Option<i64>,
    progress_tail_id: i64,
) -> bool {
    reason == TickReason::AfterTurn
        && turn_started_on.is_some_and(|started| progress_tail_id <= started)
}

fn work_for(plan: &RatchetPlan, allow_model_turn: bool) -> Vec<WorkRequest> {
    let cursor_work = match plan.position {
        CursorPosition::NeedsWork { work, .. } => Some(work),
        CursorPosition::Parked { .. } | CursorPosition::AtTail { .. } => None,
    };
    let model_turn =
        (plan.fires_model_turn() && allow_model_turn).then_some(WorkRequest::ModelTurn);
    let mut work: Vec<WorkRequest> = cursor_work.into_iter().chain(model_turn).collect();
    if let Some(redispatch) = plan.redispatch
        && !work.contains(&redispatch)
    {
        work.push(redispatch);
    }
    work
}

#[cfg(test)]
mod tests {
    use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role, TitleSource};

    use super::{TickReason, is_empty_turn_stalled, substantive_tail_block_id};

    #[test]
    fn title_block_does_not_defeat_empty_turn_stall_guard() {
        let user_block = Block {
            id: BlockId::new(10),
            created_at: 10,
            frontend_visible: true,
            payload: BlockPayload::Text {
                role: Role::User,
                content: String::from("Explain query plans"),
                queued_from: None,
            },
        };
        let title_block = Block {
            id: BlockId::new(11),
            created_at: 11,
            frontend_visible: false,
            payload: BlockPayload::Title {
                title: String::from("Query plan walkthrough"),
                source: TitleSource::Manual,
                source_block_id: None,
            },
        };
        let started_tail = substantive_tail_block_id(std::slice::from_ref(&user_block));
        assert_eq!(started_tail, 10);

        let after_title_tail =
            substantive_tail_block_id(&[user_block.clone(), title_block.clone()]);
        assert_eq!(after_title_tail, 10);
        assert!(is_empty_turn_stalled(
            TickReason::AfterTurn,
            Some(started_tail),
            after_title_tail
        ));

        let assistant_block = Block {
            id: BlockId::new(12),
            created_at: 12,
            frontend_visible: true,
            payload: BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Here is how query plans work."),
                queued_from: None,
            },
        };
        let after_reply_tail =
            substantive_tail_block_id(&[user_block, title_block, assistant_block]);
        assert_eq!(after_reply_tail, 12);
        assert!(!is_empty_turn_stalled(
            TickReason::AfterTurn,
            Some(started_tail),
            after_reply_tail
        ));
    }
}
