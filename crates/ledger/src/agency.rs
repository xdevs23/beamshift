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
pub use queue::{
    QueuedRecord, QueuedState, active_queued_count, queued_state, unresumed_interrupt,
};
pub use ratchet::{drain_admissible, is_prefix_settled, send_admissible};
pub use session::{SessionActor, SessionError, TickOutcome, TickReason};
pub use turn_error::{interrupted_recovery_batch, turn_error_batch, unresolved_tool_error_batch};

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

    fn admits_user_message(&self, _ledger: &[Block]) -> bool {
        true
    }
}
