// SPDX-License-Identifier: AGPL-3.0-only

mod approval;
mod block;
mod ledger_facts;
mod queue;
pub mod ratchet;
mod session;
mod turn_error;

use beamshift_core::ledger::{Awaiting, Block, BlockId};

pub use approval::{
    ApprovalAsk, ApprovalTargetState, BatchRefusal, DenialReasons, approval_deny_batch,
    approval_target_state, gate_auto_approve_batch, gate_defer_batch, gate_outcome_for_call,
    gate_refuse_batch,
};
pub use queue::{QueuedRecord, QueuedState, queued_state};
pub use session::{SessionActor, SessionError, TickOutcome};
pub use turn_error::turn_error_batch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkRequest {
    GateToolCall { call_block_id: BlockId },
    RunTool { call_block_id: BlockId },
    ModelTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorStep {
    Done,
    NeedsWork(WorkRequest),
    Parked,
}

/// How a block takes part in turn-taking, read from the ledger it belongs to.
pub trait Agency {
    /// Who acts next when this block is the effective frontier of the ledger.
    fn awaiting(&self, ledger: &[Block]) -> Option<Awaiting>;

    /// Whether the frontier walk steps over this block.
    fn frontier_transparent(&self) -> bool;

    /// Block whose turn this block concludes, stepped over by the frontier walk.
    fn fulfilled_block_id(&self) -> Option<BlockId>;

    /// Queued user message this block delivers or withdraws.
    fn resolves_queued_record(&self) -> Option<BlockId>;

    /// Tool call that has to run again because this block approved it.
    fn redispatch_target(&self, ledger: &[Block]) -> Option<BlockId>;

    /// What the cursor does on reaching this block.
    fn step(&self, ledger: &[Block]) -> CursorStep;

    /// Whether a user message sent while this block is the frontier goes straight into the
    /// ledger instead of into the steering queue.
    fn admits_user_message(&self, ledger: &[Block]) -> bool {
        self.awaiting(ledger) == Some(Awaiting::User)
    }
}
