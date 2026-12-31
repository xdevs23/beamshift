// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    ApprovalDecisionKind, Awaiting, Block, BlockId, BlockPayload, GateOutcome, Role, StatusKind,
};
use beamshift_core::manager_catalog::COMPACT_COMMAND_NAME;

use crate::agency::ledger_facts::{approval_decision, find_block, gate_outcome, is_call_resolved};
use crate::agency::{Agency, CursorStep, WorkRequest};

impl Agency for Block {
    fn awaiting(&self, ledger: &[Block]) -> Option<Awaiting> {
        match &self.payload {
            BlockPayload::Text {
                role: Role::User | Role::Tool,
                ..
            }
            | BlockPayload::Attachment {
                role: Role::User | Role::Tool,
                ..
            }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::TurnRetry { .. } => Some(Awaiting::Model),
            BlockPayload::SlashCommand { name, .. } => {
                let compacted_after = name == COMPACT_COMMAND_NAME
                    && ledger.iter().any(|candidate| {
                        candidate.id > self.id
                            && matches!(
                                candidate.payload,
                                BlockPayload::Status {
                                    kind: StatusKind::Compacted { .. }
                                }
                            )
                    });
                if compacted_after {
                    Some(Awaiting::User)
                } else {
                    Some(Awaiting::Model)
                }
            }
            BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Attachment {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::CommandOutput { .. }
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
            | BlockPayload::Attachment {
                role: Role::System, ..
            }
            | BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::QueuedUserMessage { .. }
            | BlockPayload::QueuedRemoved { .. }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. } | StatusKind::ScratchFolderRecreated { .. },
            }
            | BlockPayload::ConversationConfig { .. }
            | BlockPayload::Title { .. }
            | BlockPayload::SystemPrompt { .. }
            | BlockPayload::SkillInjection { .. }
            | BlockPayload::SystemNotice { .. } => None,
        }
    }

    fn frontier_transparent(&self) -> bool {
        matches!(
            self.payload,
            BlockPayload::Text {
                role: Role::System,
                ..
            } | BlockPayload::Attachment {
                role: Role::System,
                ..
            } | BlockPayload::Thinking { .. }
                | BlockPayload::GateResponse { .. }
                | BlockPayload::QueuedUserMessage { .. }
                | BlockPayload::QueuedRemoved { .. }
                | BlockPayload::Status {
                    kind: StatusKind::Compacted { .. } | StatusKind::ScratchFolderRecreated { .. },
                }
                | BlockPayload::ConversationConfig { .. }
                | BlockPayload::Title { .. }
                | BlockPayload::SystemPrompt { .. }
                | BlockPayload::SkillInjection { .. }
                | BlockPayload::SystemNotice { .. }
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
            | BlockPayload::Attachment {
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
        ConversationKind, Role, StatusKind,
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
            project_id: Some(ProjectId::new("proj-test")),
            kind: ConversationKind::Manager,
            worktree_id: None,
            checkout_pruned: false,
            in_tree: false,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id,
            created_at: 1,
            board_notifications_enabled: false,
            board_notifications_cursor: 0,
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
                attachments: Vec::new(),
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

    #[test]
    fn user_attachment_block_triggers_model_turn_and_resumes_after_interrupt() {
        use beamshift_core::attachment::StoredAttachment;

        let attachment = StoredAttachment {
            storage_name: String::from("diagram.png"),
            display_name: String::from("diagram.png"),
            media_type: String::from("image/png"),
            size_bytes: 512,
        };
        let blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("first"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                3,
                BlockPayload::Attachment {
                    role: Role::User,
                    attachment: attachment.clone(),
                    queued_from: None,
                },
            ),
        ];
        let conversation = make_conversation(3);

        assert!(!blocks[2].frontier_transparent());
        assert_eq!(blocks[2].awaiting(&blocks), Some(Awaiting::Model));
        assert_eq!(unresumed_interrupt(&conversation, &blocks), None);
        assert!(!send_admissible(&conversation, &blocks));
        assert!(ratchet::evaluate(&conversation, &blocks).fires_model_turn());

        let queued_only_attachment = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("ready"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::QueuedUserMessage {
                    content: String::new(),
                    attachments: vec![attachment.clone()],
                },
            ),
        ];
        let conv = make_conversation(2);
        let state = queued_state(&conv, &queued_only_attachment);
        let batch = state.materialization_batch();
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            &batch[0].payload,
            BlockPayload::Attachment {
                role: Role::User,
                queued_from: Some(beamshift_core::ledger::BlockRef::Stored(id)),
                ..
            } if *id == BlockId::new(2)
        ));
        let (stop_blocks, demoted) = state.stop_batch();
        assert_eq!(stop_blocks.len(), 2);
        assert_eq!(
            demoted,
            vec![beamshift_core::ledger::DemotedQueuedMessage {
                content: String::new(),
                attachments: vec![attachment],
            }]
        );
    }

    #[test]
    fn scheduled_wake_triggers_model_turn_but_never_resumes_unresumed_interrupt() {
        use beamshift_core::schedule::ScheduleId;

        let wake = make_block(
            2,
            BlockPayload::ScheduledWake {
                schedule_id: Some(ScheduleId::new(9)),
                label: Some(String::from("Morning check")),
                prompt: String::from("Review overnight CI"),
                fired_at: 1_765_827_758_000,
            },
        );
        let active_blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("All clear."),
                    queued_from: None,
                },
            ),
            wake.clone(),
        ];
        let active_conv = make_conversation(2);

        assert!(!wake.frontier_transparent());
        assert_eq!(wake.awaiting(&active_blocks), Some(Awaiting::Model));
        assert_eq!(unresumed_interrupt(&active_conv, &active_blocks), None);
        assert!(!send_admissible(&active_conv, &active_blocks));
        let active_plan = ratchet::evaluate(&active_conv, &active_blocks);
        assert_eq!(
            active_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );
        assert!(active_plan.fires_model_turn());

        let stopped_with_wake = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("work"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                3,
                BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(9)),
                    label: None,
                    prompt: String::from("Check status"),
                    fired_at: 1_765_827_800_000,
                },
            ),
        ];
        let stopped_conv = make_conversation(3);

        assert_eq!(
            unresumed_interrupt(&stopped_conv, &stopped_with_wake),
            Some(BlockId::new(2))
        );
        assert!(queued_state(&stopped_conv, &stopped_with_wake).is_parked_by_stop());
        assert!(!send_admissible(&stopped_conv, &stopped_with_wake));
        let stopped_plan = ratchet::evaluate(&stopped_conv, &stopped_with_wake);
        assert_eq!(
            stopped_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!stopped_plan.fires_model_turn());

        let mut resumed_by_user = stopped_with_wake;
        resumed_by_user.push(make_block(
            4,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("resume now"),
                queued_from: None,
            },
        ));
        let resumed_conv = make_conversation(4);

        assert_eq!(unresumed_interrupt(&resumed_conv, &resumed_by_user), None);
        assert!(!queued_state(&resumed_conv, &resumed_by_user).is_parked_by_stop());
        assert!(!send_admissible(&resumed_conv, &resumed_by_user));
        let resumed_plan = ratchet::evaluate(&resumed_conv, &resumed_by_user);
        assert_eq!(
            resumed_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );
        assert!(resumed_plan.fires_model_turn());
    }

    #[test]
    fn post_stop_tool_result_still_fires_model_turn_while_scheduled_wake_holds_for_user() {
        use beamshift_core::ledger::{ApprovalDecisionKind, RenderVersion};
        use beamshift_core::schedule::ScheduleId;

        let post_stop_tool_blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("run command"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("call-1"),
                    name: String::from("shell"),
                    input: String::from("{}"),
                    interactive: true,
                },
            ),
            make_block(
                3,
                BlockPayload::ApprovalRequest {
                    call_block_id: BlockId::new(2),
                    target: String::from("shell"),
                    reason: String::from("confirm"),
                },
            ),
            make_block(
                4,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                5,
                BlockPayload::ApprovalDecision {
                    for_block_id: BlockId::new(3),
                    decision: ApprovalDecisionKind::Approved,
                    user_reason: None,
                    system_reason: None,
                    auto: false,
                },
            ),
            make_block(
                6,
                BlockPayload::ToolResult {
                    call_id: String::from("call-1"),
                    source_block_id: BlockId::new(2),
                    content: String::from("ok"),
                    render_version: RenderVersion::new(1),
                },
            ),
        ];
        let tool_conv = make_conversation(6);
        assert_eq!(
            unresumed_interrupt(&tool_conv, &post_stop_tool_blocks),
            Some(BlockId::new(4))
        );
        let tool_plan = ratchet::evaluate(&tool_conv, &post_stop_tool_blocks);
        assert_eq!(
            tool_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );
        assert!(tool_plan.fires_model_turn());

        let mut with_trailing_wake = post_stop_tool_blocks;
        with_trailing_wake.push(make_block(
            7,
            BlockPayload::ScheduledWake {
                schedule_id: Some(ScheduleId::new(3)),
                label: None,
                prompt: String::from("periodic check"),
                fired_at: 1_765_827_900_000,
            },
        ));
        let wake_conv = make_conversation(7);
        let wake_plan = ratchet::evaluate(&wake_conv, &with_trailing_wake);
        assert_eq!(
            wake_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!wake_plan.fires_model_turn());
    }

    #[test]
    fn board_notification_triggers_model_turn_but_never_resumes_unresumed_interrupt() {
        let notification = make_block(
            2,
            BlockPayload::BoardNotification {
                from_cursor: 3,
                to_cursor: 5,
                event_count: 2,
                markdown: String::from("### Board update (2 changes, cursor #5)"),
                delivered_at: 1_765_827_758_000,
            },
        );
        let active_blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("All clear."),
                    queued_from: None,
                },
            ),
            notification.clone(),
        ];
        let active_conv = make_conversation(2);

        assert!(!notification.frontier_transparent());
        assert_eq!(notification.awaiting(&active_blocks), Some(Awaiting::Model));
        assert_eq!(unresumed_interrupt(&active_conv, &active_blocks), None);
        assert!(!send_admissible(&active_conv, &active_blocks));
        assert!(ratchet::evaluate(&active_conv, &active_blocks).fires_model_turn());

        let stopped_with_notification = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("work"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                3,
                BlockPayload::BoardNotification {
                    from_cursor: 5,
                    to_cursor: 6,
                    event_count: 1,
                    markdown: String::from("### Board update (1 change, cursor #6)"),
                    delivered_at: 1_765_827_800_000,
                },
            ),
        ];
        let stopped_conv = make_conversation(3);
        let stopped_plan = ratchet::evaluate(&stopped_conv, &stopped_with_notification);
        assert_eq!(
            stopped_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!stopped_plan.fires_model_turn());
    }

    #[test]
    fn subagent_notification_triggers_model_turn_but_never_resumes_unresumed_interrupt() {
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        let notification = make_block(
            2,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(7)),
                role: String::from("researcher"),
                status: SubagentStatus::Completed,
                summary: String::from("Finished analysis"),
                notified_at: 1_765_829_000_000,
            },
        );
        let active_blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Spawned researcher."),
                    queued_from: None,
                },
            ),
            notification.clone(),
        ];
        let active_conv = make_conversation(2);

        assert!(!notification.frontier_transparent());
        assert_eq!(notification.awaiting(&active_blocks), Some(Awaiting::Model));
        assert_eq!(unresumed_interrupt(&active_conv, &active_blocks), None);
        assert!(!send_admissible(&active_conv, &active_blocks));
        assert!(ratchet::evaluate(&active_conv, &active_blocks).fires_model_turn());

        let stopped_with_notification = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("work"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(7)),
                    role: String::from("researcher"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Finished analysis"),
                    notified_at: 1_765_829_100_000,
                },
            ),
        ];
        let stopped_conv = make_conversation(3);
        assert_eq!(
            unresumed_interrupt(&stopped_conv, &stopped_with_notification),
            Some(BlockId::new(2))
        );
        assert!(queued_state(&stopped_conv, &stopped_with_notification).is_parked_by_stop());
        let stopped_plan = ratchet::evaluate(&stopped_conv, &stopped_with_notification);
        assert_eq!(
            stopped_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!stopped_plan.fires_model_turn());
    }

    #[test]
    fn turn_retry_triggers_model_turn_after_error_and_partial_reply() {
        use crate::agency::turn_error::{RecoverableTail, recoverable_tail};

        let after_error = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("fix bug"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("partial reply"),
                    queued_from: None,
                },
            ),
            make_block(
                3,
                BlockPayload::TurnError {
                    message: String::from("upstream timeout"),
                },
            ),
        ];
        let error_conv = make_conversation(3);
        assert_eq!(
            recoverable_tail(&error_conv, &after_error),
            Some(RecoverableTail::TurnError {
                block_id: BlockId::new(3),
            })
        );
        assert!(!ratchet::evaluate(&error_conv, &after_error).fires_model_turn());

        let mut retried = after_error;
        retried.push(make_block(
            4,
            BlockPayload::TurnRetry {
                for_error_block_id: BlockId::new(3),
            },
        ));
        let retry_conv = make_conversation(4);
        assert!(!retried[3].frontier_transparent());
        assert_eq!(retried[3].awaiting(&retried), Some(Awaiting::Model));
        assert!(ratchet::evaluate(&retry_conv, &retried).fires_model_turn());
        assert!(!send_admissible(&retry_conv, &retried));
        assert_eq!(
            recoverable_tail(&retry_conv, &retried),
            Some(RecoverableTail::UnansweredTrigger {
                block_id: BlockId::new(4),
            })
        );

        let mut completed = retried;
        completed.push(make_block(
            5,
            BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("fixed"),
                queued_from: None,
            },
        ));
        let done_conv = make_conversation(5);
        assert_eq!(recoverable_tail(&done_conv, &completed), None);
        assert!(!ratchet::evaluate(&done_conv, &completed).fires_model_turn());
        assert!(send_admissible(&done_conv, &completed));
    }

    #[test]
    fn turn_retry_resumes_interrupt_and_detects_unanswered_turn() {
        use crate::agency::turn_error::{RecoverableTail, recoverable_tail};

        let interrupted = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("run check"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
        ];
        let interrupted_conv = make_conversation(2);
        assert_eq!(
            recoverable_tail(&interrupted_conv, &interrupted),
            Some(RecoverableTail::Interrupted {
                block_id: BlockId::new(2),
            })
        );
        let mut resumed_interrupt = interrupted;
        resumed_interrupt.push(make_block(
            3,
            BlockPayload::TurnRetry {
                for_error_block_id: BlockId::new(2),
            },
        ));
        let resumed_conv = make_conversation(3);
        assert_eq!(unresumed_interrupt(&resumed_conv, &resumed_interrupt), None);
        assert!(!queued_state(&resumed_conv, &resumed_interrupt).is_parked_by_stop());
        assert!(ratchet::evaluate(&resumed_conv, &resumed_interrupt).fires_model_turn());
        assert_eq!(
            recoverable_tail(&resumed_conv, &resumed_interrupt),
            Some(RecoverableTail::UnansweredTrigger {
                block_id: BlockId::new(3),
            })
        );

        let unanswered = vec![make_block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("stranded branch"),
                queued_from: None,
            },
        )];
        let unanswered_conv = make_conversation(1);
        assert_eq!(
            recoverable_tail(&unanswered_conv, &unanswered),
            Some(RecoverableTail::UnansweredTrigger {
                block_id: BlockId::new(1),
            })
        );
    }

    #[test]
    fn title_block_is_frontier_transparent_inert_and_preserves_owed_model_turn() {
        use beamshift_core::ledger::TitleSource;

        use crate::agency::CursorStep;

        let user = make_block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("investigate latency"),
                queued_from: None,
            },
        );
        let title = Block {
            id: BlockId::new(2),
            created_at: 2,
            frontend_visible: false,
            payload: BlockPayload::Title {
                title: String::from("Latency investigation"),
                source: TitleSource::Manual,
                source_block_id: Some(BlockId::new(1)),
            },
        };
        let blocks = vec![user, title.clone()];
        let conversation = make_conversation(2);

        assert!(!title.frontend_visible);
        assert!(title.frontier_transparent());
        assert_eq!(title.awaiting(&blocks), None);
        assert_eq!(title.step(&blocks), CursorStep::Done);
        assert_eq!(title.redispatch_target(&blocks), None);
        assert_eq!(title.fulfilled_block_id(), None);
        assert_eq!(title.resolves_queued_record(), None);

        let plan = ratchet::evaluate(&conversation, &blocks);
        assert_eq!(
            plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );
        assert!(plan.fires_model_turn());
        assert!(!send_admissible(&conversation, &blocks));

        let idle_with_unprocessed_title = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("investigate latency"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Found the bottleneck."),
                    queued_from: None,
                },
            ),
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: false,
                payload: BlockPayload::Title {
                    title: String::from("Latency bottleneck"),
                    source: TitleSource::Auto,
                    source_block_id: Some(BlockId::new(1)),
                },
            },
        ];
        let lagging_cursor_conv = make_conversation(2);
        assert!(send_admissible(
            &lagging_cursor_conv,
            &idle_with_unprocessed_title
        ));
    }

    #[test]
    fn slash_command_fires_model_turn_and_settles_on_command_output_or_silent_output() {
        let cmd = make_block(
            1,
            BlockPayload::SlashCommand {
                name: String::from("review"),
                args: String::from("src/lib.rs"),
                harness: String::from("pi"),
            },
        );
        let pending_blocks = vec![cmd.clone()];
        let pending_conv = make_conversation(1);

        assert!(!cmd.frontier_transparent());
        assert_eq!(cmd.awaiting(&pending_blocks), Some(Awaiting::Model));
        assert!(ratchet::evaluate(&pending_conv, &pending_blocks).fires_model_turn());
        assert!(!send_admissible(&pending_conv, &pending_blocks));

        let with_output = vec![
            cmd.clone(),
            make_block(
                2,
                BlockPayload::CommandOutput {
                    content: String::from("No issues found."),
                    is_error: false,
                },
            ),
        ];
        let output_conv = make_conversation(2);
        assert!(!with_output[1].frontier_transparent());
        assert_eq!(with_output[1].awaiting(&with_output), Some(Awaiting::User));
        assert!(!ratchet::evaluate(&output_conv, &with_output).fires_model_turn());
        assert!(send_admissible(&output_conv, &with_output));

        let with_silent_output = vec![
            cmd,
            make_block(
                2,
                BlockPayload::CommandOutput {
                    content: String::new(),
                    is_error: false,
                },
            ),
        ];
        let silent_conv = make_conversation(2);
        assert_eq!(
            with_silent_output[1].awaiting(&with_silent_output),
            Some(Awaiting::User)
        );
        assert!(!ratchet::evaluate(&silent_conv, &with_silent_output).fires_model_turn());
        assert!(send_admissible(&silent_conv, &with_silent_output));
    }

    #[test]
    fn compact_slash_command_settles_on_compacted_status_but_other_commands_do_not() {
        let compact_cmd = make_block(
            1,
            BlockPayload::SlashCommand {
                name: String::from("compact"),
                args: String::new(),
                harness: String::from("pi"),
            },
        );
        let compacted = make_block(
            2,
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Manual,
                },
            },
        );
        let settled_blocks = vec![compact_cmd.clone(), compacted.clone()];
        let settled_conv = make_conversation(2);

        assert_eq!(compact_cmd.awaiting(&settled_blocks), Some(Awaiting::User));
        let settled_plan = ratchet::evaluate(&settled_conv, &settled_blocks);
        assert_eq!(
            settled_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!settled_plan.fires_model_turn());
        assert!(send_admissible(&settled_conv, &settled_blocks));

        let other_cmd = make_block(
            1,
            BlockPayload::SlashCommand {
                name: String::from("review"),
                args: String::new(),
                harness: String::from("pi"),
            },
        );
        let still_pending = vec![other_cmd.clone(), compacted];
        let pending_conv = make_conversation(2);
        assert_eq!(other_cmd.awaiting(&still_pending), Some(Awaiting::Model));
        assert!(ratchet::evaluate(&pending_conv, &still_pending).fires_model_turn());
        assert!(!send_admissible(&pending_conv, &still_pending));
    }

    #[test]
    fn slash_command_retry_and_queued_messages_follow_agency_rules() {
        use crate::agency::turn_error::{RecoverableTail, recoverable_tail};

        let failed = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("compact"),
                    args: String::new(),
                    harness: String::from("cc"),
                },
            ),
            make_block(
                2,
                BlockPayload::TurnError {
                    message: String::from("compaction failed"),
                },
            ),
        ];
        let failed_conv = make_conversation(2);
        assert!(!ratchet::evaluate(&failed_conv, &failed).fires_model_turn());
        assert!(send_admissible(&failed_conv, &failed));
        assert_eq!(
            recoverable_tail(&failed_conv, &failed),
            Some(RecoverableTail::TurnError {
                block_id: BlockId::new(2),
            })
        );

        let mut retried = failed;
        retried.push(make_block(
            3,
            BlockPayload::TurnRetry {
                for_error_block_id: BlockId::new(2),
            },
        ));
        let retry_conv = make_conversation(3);
        assert!(ratchet::evaluate(&retry_conv, &retried).fires_model_turn());
        assert!(!send_admissible(&retry_conv, &retried));

        let with_queued = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("review"),
                    args: String::new(),
                    harness: String::from("pi"),
                },
            ),
            make_block(
                2,
                BlockPayload::QueuedUserMessage {
                    content: String::from("after review"),
                    attachments: Vec::new(),
                },
            ),
        ];
        let queued_conv = make_conversation(2);
        assert!(matches!(
            queued_state(&queued_conv, &with_queued),
            QueuedState::Deliverable(records) if records.len() == 1
        ));
        assert!(ratchet::evaluate(&queued_conv, &with_queued).fires_model_turn());

        let mut after_output = with_queued;
        after_output.push(make_block(
            3,
            BlockPayload::CommandOutput {
                content: String::from("Looks good."),
                is_error: false,
            },
        ));
        let done_conv = make_conversation(3);
        assert!(matches!(
            queued_state(&done_conv, &after_output),
            QueuedState::Deliverable(records) if records.len() == 1
        ));
        assert!(!ratchet::evaluate(&done_conv, &after_output).fires_model_turn());
        assert!(send_admissible(&done_conv, &after_output));
    }

    #[test]
    fn mid_turn_steered_user_blocks_settle_after_reply_and_resolve_promoted_queued_records() {
        let mut blocks = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("initial prompt"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::QueuedUserMessage {
                    content: String::from("queued-first"),
                    attachments: Vec::new(),
                },
            ),
            make_block(
                3,
                BlockPayload::QueuedUserMessage {
                    content: String::from("queued-second"),
                    attachments: Vec::new(),
                },
            ),
            make_block(
                4,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("queued-first"),
                    queued_from: Some(BlockId::new(2)),
                },
            ),
        ];

        let mid_turn_conv = make_conversation(4);
        assert!(matches!(
            queued_state(&mid_turn_conv, &blocks),
            QueuedState::Deliverable(records)
                if records.len() == 1 && records[0].block_id == BlockId::new(3)
        ));
        assert!(ratchet::evaluate(&mid_turn_conv, &blocks).fires_model_turn());
        assert!(!send_admissible(&mid_turn_conv, &blocks));

        blocks.push(make_block(
            5,
            BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("incorporated steer"),
                queued_from: None,
            },
        ));
        let settled_conv = make_conversation(5);
        let plan = ratchet::evaluate(&settled_conv, &blocks);
        assert_eq!(
            plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User),
            }
        );
        assert!(!plan.fires_model_turn());
        assert!(send_admissible(&settled_conv, &blocks));
        assert!(matches!(
            queued_state(&settled_conv, &blocks),
            QueuedState::Deliverable(records)
                if records.len() == 1 && records[0].block_id == BlockId::new(3)
        ));
    }

    #[test]
    fn system_prompt_and_skill_injection_are_frontier_transparent_and_preserve_model_turns() {
        use beamshift_core::ledger::{InjectedContextItem, InjectedItemKind, SkillInjectionPhase};
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        use crate::agency::CursorStep;

        let system_prompt = Block {
            id: BlockId::new(1),
            created_at: 1,
            frontend_visible: false,
            payload: BlockPayload::SystemPrompt {
                content: String::from("You are the session manager."),
            },
        };
        let user = make_block(
            2,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("implement feature"),
                queued_from: None,
            },
        );
        let skill_injection = make_block(
            3,
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SessionStart,
                items: vec![InjectedContextItem {
                    id: String::from("writing-rust"),
                    title: String::from("Writing Rust"),
                    kind: InjectedItemKind::Skill,
                    content: String::from("Prefer iterators."),
                }],
            },
        );
        let user_blocks = vec![system_prompt.clone(), user, skill_injection.clone()];
        let user_conv = make_conversation(3);

        for block in [&system_prompt, &skill_injection] {
            assert!(block.frontier_transparent());
            assert_eq!(block.awaiting(&user_blocks), None);
            assert_eq!(block.step(&user_blocks), CursorStep::Done);
            assert_eq!(block.redispatch_target(&user_blocks), None);
            assert_eq!(block.fulfilled_block_id(), None);
            assert_eq!(block.resolves_queued_record(), None);
        }

        let user_plan = ratchet::evaluate(&user_conv, &user_blocks);
        assert_eq!(
            user_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model),
            }
        );
        assert!(user_plan.fires_model_turn());
        assert!(!send_admissible(&user_conv, &user_blocks));

        let subagent_blocks = vec![
            system_prompt,
            make_block(
                2,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(11)),
                    role: String::from("reviewer"),
                    status: SubagentStatus::Completed,
                    summary: String::from("No blockers."),
                    notified_at: 1_765_830_000_000,
                },
            ),
            make_block(
                3,
                BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::TurnAddendum,
                    items: vec![InjectedContextItem {
                        id: String::from("verifying-work"),
                        title: String::from("Verifying Work"),
                        kind: InjectedItemKind::Skill,
                        content: String::from("Run real checks."),
                    }],
                },
            ),
        ];
        let subagent_conv = make_conversation(3);
        let subagent_plan = ratchet::evaluate(&subagent_conv, &subagent_blocks);
        assert_eq!(
            subagent_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model),
            }
        );
        assert!(subagent_plan.fires_model_turn());
        assert!(!send_admissible(&subagent_conv, &subagent_blocks));
    }

    #[test]
    fn system_prompt_and_skill_injection_never_resume_unresumed_interrupt() {
        use beamshift_core::ledger::{
            InjectedContextItem, InjectedItemKind, SkillInjectionPhase, SystemNoticeCategory,
        };

        let stopped_blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::SystemPrompt {
                    content: String::from("You are the session manager."),
                },
            },
            make_block(
                2,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("start"),
                    queued_from: None,
                },
            ),
            make_block(
                3,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_block(
                4,
                BlockPayload::SystemPrompt {
                    content: String::from("late ignored system prompt"),
                },
            ),
            make_block(
                5,
                BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::ModelGuidance,
                    items: vec![InjectedContextItem {
                        id: String::from("gemini-neon"),
                        title: String::from("gemini-neon"),
                        kind: InjectedItemKind::ModelGuidance,
                        content: String::from("Be concise."),
                    }],
                },
            ),
            make_block(
                6,
                BlockPayload::SystemNotice {
                    category: SystemNoticeCategory::VmMemory,
                    source: String::from("PreInvocation hook"),
                    content: String::from("Host memory is 92% used."),
                },
            ),
        ];
        let stopped_conv = make_conversation(6);
        assert_eq!(
            unresumed_interrupt(&stopped_conv, &stopped_blocks),
            Some(BlockId::new(3))
        );
        assert!(queued_state(&stopped_conv, &stopped_blocks).is_parked_by_stop());
        let stopped_plan = ratchet::evaluate(&stopped_conv, &stopped_blocks);
        assert_eq!(
            stopped_plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User),
            }
        );
        assert!(!stopped_plan.fires_model_turn());
        assert!(!send_admissible(&stopped_conv, &stopped_blocks));
    }
}
