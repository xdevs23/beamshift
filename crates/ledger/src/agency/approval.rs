// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockPayload, BlockRef, GateOutcome, NewBlock,
};

use crate::agency::ledger_facts::{
    ToolCallFacts, approval_decision, find_block, find_tool_call, gate_outcome,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalTargetState {
    Pending { call_block_id: BlockId },
    AlreadyDecided { decision: ApprovalDecisionKind },
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalAsk {
    pub target: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DenialReasons {
    pub user_reason: Option<String>,
    pub system_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BatchRefusal {
    CallNotFound {
        call_block_id: BlockId,
    },
    CallAlreadyGated {
        call_block_id: BlockId,
        outcome: GateOutcome,
    },
    ApprovalNotFound {
        for_block_id: BlockId,
    },
    ApprovalAlreadyDecided {
        for_block_id: BlockId,
        decision: ApprovalDecisionKind,
    },
}

impl fmt::Display for BatchRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CallNotFound { call_block_id } => {
                write!(
                    formatter,
                    "block {call_block_id} is not a tool call of this ledger"
                )
            }
            Self::CallAlreadyGated {
                call_block_id,
                outcome,
            } => write!(
                formatter,
                "tool call {call_block_id} is already gated with {outcome:?}"
            ),
            Self::ApprovalNotFound { for_block_id } => write!(
                formatter,
                "block {for_block_id} is not an approval request of this ledger"
            ),
            Self::ApprovalAlreadyDecided {
                for_block_id,
                decision,
            } => write!(
                formatter,
                "approval request {for_block_id} is already decided as {decision:?}"
            ),
        }
    }
}

impl Error for BatchRefusal {}

#[must_use]
pub fn approval_target_state(blocks: &[Block], for_block_id: BlockId) -> ApprovalTargetState {
    let Some(BlockPayload::ApprovalRequest { call_block_id, .. }) =
        find_block(blocks, for_block_id).map(|block| &block.payload)
    else {
        return ApprovalTargetState::NotFound;
    };
    approval_decision(blocks, for_block_id).map_or(
        ApprovalTargetState::Pending {
            call_block_id: *call_block_id,
        },
        |decision| ApprovalTargetState::AlreadyDecided { decision },
    )
}

#[must_use]
pub fn gate_outcome_for_call(blocks: &[Block], call_block_id: BlockId) -> Option<GateOutcome> {
    gate_outcome(blocks, call_block_id)
}

/// Gates a tool call for approval by the user.
///
/// # Errors
/// Returns [`BatchRefusal`] if `call_block_id` is not a tool call of `blocks` or is already gated.
pub fn gate_defer_batch(
    blocks: &[Block],
    call_block_id: BlockId,
    ask: ApprovalAsk,
) -> Result<Vec<NewBlock>, BatchRefusal> {
    let call = ungated_call(blocks, call_block_id)?;
    Ok(deferral(call.block_id, ask).into())
}

/// Gates a tool call for approval and approves it at once under a standing grant.
///
/// # Errors
/// Returns [`BatchRefusal`] if `call_block_id` is not a tool call of `blocks` or is already gated.
pub fn gate_auto_approve_batch(
    blocks: &[Block],
    call_block_id: BlockId,
    ask: ApprovalAsk,
    system_reason: String,
) -> Result<Vec<NewBlock>, BatchRefusal> {
    let call = ungated_call(blocks, call_block_id)?;
    let [gate, request] = deferral(call.block_id, ask);
    let decision = NewBlock::visible(BlockPayload::ApprovalDecision {
        for_block_id: BlockRef::InBatch(1),
        decision: ApprovalDecisionKind::Approved,
        user_reason: None,
        system_reason: Some(system_reason),
        auto: true,
    });
    Ok(vec![gate, request, decision])
}

/// Refuses a tool call and closes it with a tool error carrying `reason`.
///
/// # Errors
/// Returns [`BatchRefusal`] if `call_block_id` is not a tool call of `blocks` or is already gated.
pub fn gate_refuse_batch(
    blocks: &[Block],
    call_block_id: BlockId,
    reason: String,
) -> Result<Vec<NewBlock>, BatchRefusal> {
    let call = ungated_call(blocks, call_block_id)?;
    Ok(vec![
        NewBlock::hidden(BlockPayload::GateResponse {
            call_block_id: call.block_id.into(),
            outcome: GateOutcome::Refuse,
            reason: Some(reason.clone()),
        }),
        NewBlock::visible(BlockPayload::ToolError {
            call_id: call.call_id.to_owned(),
            source_block_id: call.block_id.into(),
            message: reason,
        }),
    ])
}

/// Denies a pending approval request and closes its tool call with a tool error.
///
/// # Errors
/// Returns [`BatchRefusal`] if `for_block_id` is not a pending approval request of `blocks`.
pub fn approval_deny_batch(
    blocks: &[Block],
    for_block_id: BlockId,
    reasons: DenialReasons,
) -> Result<Vec<NewBlock>, BatchRefusal> {
    let call_block_id = match approval_target_state(blocks, for_block_id) {
        ApprovalTargetState::Pending { call_block_id } => call_block_id,
        ApprovalTargetState::AlreadyDecided { decision } => {
            return Err(BatchRefusal::ApprovalAlreadyDecided {
                for_block_id,
                decision,
            });
        }
        ApprovalTargetState::NotFound => {
            return Err(BatchRefusal::ApprovalNotFound { for_block_id });
        }
    };
    let call = find_tool_call(blocks, call_block_id)
        .ok_or(BatchRefusal::CallNotFound { call_block_id })?;
    let message = denial_message(&reasons);
    Ok(vec![
        NewBlock::visible(BlockPayload::ApprovalDecision {
            for_block_id: for_block_id.into(),
            decision: ApprovalDecisionKind::Denied,
            user_reason: reasons.user_reason,
            system_reason: reasons.system_reason,
            auto: false,
        }),
        NewBlock::visible(BlockPayload::ToolError {
            call_id: call.call_id.to_owned(),
            source_block_id: call.block_id.into(),
            message,
        }),
    ])
}

fn ungated_call(
    blocks: &[Block],
    call_block_id: BlockId,
) -> Result<ToolCallFacts<'_>, BatchRefusal> {
    let call = find_tool_call(blocks, call_block_id)
        .ok_or(BatchRefusal::CallNotFound { call_block_id })?;
    match gate_outcome(blocks, call_block_id) {
        Some(outcome) => Err(BatchRefusal::CallAlreadyGated {
            call_block_id,
            outcome,
        }),
        None => Ok(call),
    }
}

fn deferral(call_block_id: BlockId, ask: ApprovalAsk) -> [NewBlock; 2] {
    [
        NewBlock::hidden(BlockPayload::GateResponse {
            call_block_id: call_block_id.into(),
            outcome: GateOutcome::Defer,
            reason: None,
        }),
        NewBlock::visible(BlockPayload::ApprovalRequest {
            call_block_id: call_block_id.into(),
            target: ask.target,
            reason: ask.reason,
        }),
    ]
}

fn denial_message(reasons: &DenialReasons) -> String {
    match (&reasons.user_reason, &reasons.system_reason) {
        (Some(user_reason), _) => format!("The user denied this tool call: {user_reason}"),
        (None, Some(system_reason)) => format!("This tool call was denied: {system_reason}"),
        (None, None) => "The user denied this tool call.".to_owned(),
    }
}
