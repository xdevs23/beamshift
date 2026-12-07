// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex};

use beamshift_core::ledger::{
    Block, BlockId, CasOutcome, Conversation, ConversationId, LedgerStore, ObservedState,
};
use tokio::sync::Mutex as TickLock;
use tokio::task::{self, JoinError};

use crate::agency::WorkRequest;
use crate::agency::queue::queued_state;
use crate::agency::ratchet::{self, CursorPosition, RatchetPlan};
use crate::locked::with_locked;
use crate::reactivity::{ReadSignal, WriteSignal, create_signal};

/// Drives the ratchet of conversations; boots latched, so it fires no model turn until unlatched.
pub struct SessionActor<S> {
    store: Arc<S>,
    latched: ReadSignal<bool>,
    set_latched: WriteSignal<bool>,
    dispatch_records: Mutex<HashMap<ConversationId, Arc<TickLock<DispatchRecord>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TickOutcome {
    pub plan: RatchetPlan,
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

    /// Advances the cursor of a conversation, delivers its deliverable queued messages at a turn
    /// boundary, and returns the work to dispatch that no earlier tick on the same ledger state
    /// returned. Ticks of one conversation run one after another.
    ///
    /// # Errors
    /// Returns [`SessionError`] if the conversation does not exist or the store fails.
    pub async fn tick(
        &self,
        conversation_id: ConversationId,
    ) -> Result<TickOutcome, SessionError<S::Error>> {
        let record = with_locked(&self.dispatch_records, |records| {
            Arc::clone(records.entry(conversation_id).or_default())
        });
        let mut record = record.lock().await;
        let mut materialized = Vec::new();
        let plan = loop {
            let (conversation, blocks) = self.load(conversation_id).await?;
            let plan = ratchet::evaluate(&conversation, &blocks);
            if let Some(to) = plan.cursor_advanced_to {
                let _moved_or_overtaken = self
                    .on_store(conversation_id, move |store| {
                        store.advance_cursor(conversation_id, to)
                    })
                    .await?
                    .map_err(|source| SessionError::AdvanceCursor {
                        conversation_id,
                        source,
                    })?;
            }
            let batch = match plan.position {
                CursorPosition::AtTail { frontier: Some(_) } => {
                    queued_state(&conversation, &blocks).materialization_batch()
                }
                CursorPosition::AtTail { frontier: None }
                | CursorPosition::NeedsWork { .. }
                | CursorPosition::Parked { .. } => Vec::new(),
            };
            if batch.is_empty() {
                break plan;
            }
            let observed = plan.observed_after_advance();
            let appended = self
                .on_store(conversation_id, move |store| {
                    store.append_blocks_if_unchanged(conversation_id, observed, &batch)
                })
                .await?
                .map_err(|source| SessionError::DeliverQueued {
                    conversation_id,
                    source,
                })?;
            if let CasOutcome::Appended(ids) = appended {
                materialized.extend(ids);
            }
        };
        let dispatch = record.admit(plan.observed_after_advance(), self.work_for(&plan));
        Ok(TickOutcome {
            plan,
            materialized,
            dispatch,
        })
    }

    fn work_for(&self, plan: &RatchetPlan) -> Vec<WorkRequest> {
        let cursor_work = match plan.position {
            CursorPosition::NeedsWork { work, .. } => Some(work),
            CursorPosition::Parked { .. } | CursorPosition::AtTail { .. } => None,
        };
        let model_turn =
            (plan.fires_model_turn() && !self.is_latched()).then_some(WorkRequest::ModelTurn);
        let mut work: Vec<WorkRequest> = cursor_work.into_iter().chain(model_turn).collect();
        if let Some(redispatch) = plan.redispatch
            && !work.contains(&redispatch)
        {
            work.push(redispatch);
        }
        work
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
