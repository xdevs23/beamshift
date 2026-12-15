// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    ApprovalDecisionKind, Awaiting, Block, BlockId, BlockPayload, GateOutcome, Role, StatusKind,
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
            | BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            }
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
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            }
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
                | BlockPayload::Status {
                    kind: StatusKind::Compacted { .. },
                }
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

#[cfg(test)]
mod tests {
    use beamshift_core::ledger::{
        Awaiting, Block, BlockId, BlockPayload, CompactionCause, Conversation, ConversationId,
        Role, StatusKind,
    };
    use beamshift_core::project::ProjectId;

    use crate::agency::queue::{QueuedState, queued_state, unresumed_interrupt};
    use crate::agency::ratchet::{self, CursorPosition};
    use crate::agency::{Agency, send_admissible};

    fn make_block(id: i64, payload: BlockPayload) -> Block {
        Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        }
    }

    fn make_conversation(last_processed_block_id: i64) -> Conversation {
        Conversation {
            id: ConversationId::new(1),
            project_id: ProjectId::new("proj-test"),
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id,
            created_at: 1,
        }
    }

    #[test]
    fn compacted_status_is_frontier_transparent_and_does_not_interrupt_or_park_queue() {
        let user = make_block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("continue work"),
                queued_from: None,
            },
        );
        let compacted = make_block(
            2,
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Automatic,
                },
            },
        );
        let queued = make_block(
            3,
            BlockPayload::QueuedUserMessage {
                content: String::from("follow up"),
            },
        );
        let blocks = vec![user, compacted.clone(), queued];
        let conversation = make_conversation(3);

        assert!(compacted.frontier_transparent());
        assert_eq!(compacted.awaiting(&blocks), None);
        assert_eq!(unresumed_interrupt(&conversation, &blocks), None);
        assert!(matches!(
            queued_state(&conversation, &blocks),
            QueuedState::Deliverable(records) if records.len() == 1
        ));

        let plan = ratchet::evaluate(&conversation, &blocks);
        assert_eq!(
            plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );
        assert!(plan.fires_model_turn());
        assert!(!send_admissible(&conversation, &blocks));

        let after_reply = vec![
            blocks[0].clone(),
            blocks[1].clone(),
            make_block(
                3,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("done"),
                    queued_from: None,
                },
            ),
            make_block(
                4,
                BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Unknown,
                    },
                },
            ),
        ];
        let settled = make_conversation(4);
        assert!(send_admissible(&settled, &after_reply));
        assert_eq!(unresumed_interrupt(&settled, &after_reply), None);
    }

    #[test]
    fn interrupted_status_remains_opaque_and_parks_queue() {
        let interrupted = make_block(
            2,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            },
        );
        let blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("run"),
                    queued_from: None,
                },
            ),
            interrupted.clone(),
        ];
        let conversation = make_conversation(2);

        assert!(!interrupted.frontier_transparent());
        assert_eq!(interrupted.awaiting(&blocks), Some(Awaiting::User));
        assert_eq!(
            unresumed_interrupt(&conversation, &blocks),
            Some(BlockId::new(2))
        );
        assert!(queued_state(&conversation, &blocks).is_parked_by_stop());
    }
}
