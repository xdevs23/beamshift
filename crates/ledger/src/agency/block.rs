// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    ApprovalDecisionKind, Awaiting, Block, BlockId, BlockPayload, GateOutcome, Role,
};

use crate::agency::ledger_facts::{approval_decision, find_block, gate_outcome, is_call_resolved};
use crate::agency::{Agency, CursorStep, WorkRequest};

impl Agency for Block {
    fn awaiting(&self, ledger: &[Block]) -> Option<Awaiting> {
        match &self.payload {
            BlockPayload::Text {
                role: Role::User | Role::Tool,
                ..
            }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. } => Some(Awaiting::Model),
            BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Status { .. }
            | BlockPayload::TurnError { .. } => Some(Awaiting::User),
            BlockPayload::ApprovalRequest { .. } => approval_decision(ledger, self.id)
                .is_none()
                .then_some(Awaiting::User),
            BlockPayload::Text {
                role: Role::System, ..
            }
            | BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::QueuedUserMessage { .. }
            | BlockPayload::QueuedRemoved { .. }
            | BlockPayload::TurnRetry { .. }
            | BlockPayload::ConversationConfig { .. } => None,
        }
    }

    fn frontier_transparent(&self) -> bool {
        matches!(
            self.payload,
            BlockPayload::Text {
                role: Role::System,
                ..
            } | BlockPayload::Thinking { .. }
                | BlockPayload::GateResponse { .. }
                | BlockPayload::QueuedUserMessage { .. }
                | BlockPayload::QueuedRemoved { .. }
                | BlockPayload::TurnRetry { .. }
                | BlockPayload::ConversationConfig { .. }
        )
    }

    fn fulfilled_block_id(&self) -> Option<BlockId> {
        match &self.payload {
            BlockPayload::ToolResult {
                source_block_id, ..
            }
            | BlockPayload::ToolError {
                source_block_id, ..
            } => Some(*source_block_id),
            BlockPayload::ApprovalDecision { for_block_id, .. } => Some(*for_block_id),
            BlockPayload::QueuedRemoved { queued_block_id } => Some(*queued_block_id),
            BlockPayload::TurnRetry { for_error_block_id } => Some(*for_error_block_id),
            _ => None,
        }
    }

    fn resolves_queued_record(&self) -> Option<BlockId> {
        match &self.payload {
            BlockPayload::Text {
                queued_from: Some(queued_block_id),
                ..
            }
            | BlockPayload::QueuedRemoved { queued_block_id } => Some(*queued_block_id),
            _ => None,
        }
    }

    fn redispatch_target(&self, ledger: &[Block]) -> Option<BlockId> {
        let BlockPayload::ApprovalDecision {
            for_block_id,
            decision: ApprovalDecisionKind::Approved,
            ..
        } = &self.payload
        else {
            return None;
        };
        let request = find_block(ledger, *for_block_id)?;
        let BlockPayload::ApprovalRequest { call_block_id, .. } = &request.payload else {
            return None;
        };
        let call = find_block(ledger, *call_block_id)?;
        (matches!(call.payload, BlockPayload::ToolCall { .. })
            && !is_call_resolved(ledger, call.id))
        .then_some(call.id)
    }

    fn step(&self, ledger: &[Block]) -> CursorStep {
        match &self.payload {
            BlockPayload::ToolCall { .. } if !is_call_resolved(ledger, self.id) => {
                match gate_outcome(ledger, self.id) {
                    None => CursorStep::NeedsWork(WorkRequest::GateToolCall {
                        call_block_id: self.id,
                    }),
                    Some(GateOutcome::Proceed) => CursorStep::NeedsWork(WorkRequest::RunTool {
                        call_block_id: self.id,
                    }),
                    Some(GateOutcome::Defer | GateOutcome::Refuse) => CursorStep::Done,
                }
            }
            BlockPayload::ApprovalRequest { .. }
                if approval_decision(ledger, self.id).is_none() =>
            {
                CursorStep::Parked
            }
            _ => CursorStep::Done,
        }
    }
}
