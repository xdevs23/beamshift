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
pub use turn_error::{
    RecoverableTail, interrupted_recovery_batch, recoverable_tail, turn_error_batch,
    turn_retry_block, unresolved_tool_error_batch,
};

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

pub trait Agency {
    fn awaiting(&self, ledger: &[Block]) -> Option<Awaiting>;

    fn frontier_transparent(&self) -> bool;

    fn fulfilled_block_id(&self) -> Option<BlockId>;

    fn resolves_queued_record(&self) -> Option<BlockId>;

    fn redispatch_target(&self, ledger: &[Block]) -> Option<BlockId>;

    fn step(&self, ledger: &[Block]) -> CursorStep;

    fn admits_user_message(&self, _ledger: &[Block]) -> bool {
        true
    }
}
