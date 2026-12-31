// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    ManagerBlocksPageResponse, ManagerBlocksTailResponse, ManagerConversationResponse,
    oldest_cursor_block_id,
};

use super::ThreadTarget;
use super::loading_state::{
    ConversationLoadContext, ConversationLoadState, snapshot_for_active_target,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IncrementalTailTarget {
    pub(super) conversation_id: i64,
    pub(super) after_block_id: Option<i64>,
}

pub(super) fn resolve_incremental_tail_target(
    context: &ConversationLoadContext,
    foreground: bool,
    snapshot: Option<&ManagerConversationResponse>,
    load_state: &ConversationLoadState,
) -> Option<IncrementalTailTarget> {
    if foreground || context.target == ThreadTarget::NewChat {
        return None;
    }
    let resp = snapshot_for_active_target(
        Some(&context.scope),
        context.target,
        context.epoch,
        snapshot,
        load_state,
    )?;
    let active = resp.active_conversation.as_ref()?;
    Some(IncrementalTailTarget {
        conversation_id: active.id,
        after_block_id: resp.history.newest_loaded_block_id,
    })
}

pub(super) fn tail_requires_full_reload(
    context: &ConversationLoadContext,
    target_conv_id: i64,
    tail: &ManagerBlocksTailResponse,
) -> bool {
    if tail.delta.reset_required || tail.conversation_id != target_conv_id {
        return true;
    }
    if context.target == ThreadTarget::Latest
        && tail
            .conversations
            .last()
            .is_some_and(|latest| latest.id != target_conv_id)
    {
        return true;
    }
    false
}

pub(super) fn merge_incremental_tail_into_snapshot(
    existing: &mut ManagerConversationResponse,
    tail: ManagerBlocksTailResponse,
) -> bool {
    if tail.delta.reset_required
        || existing
            .active_conversation
            .as_ref()
            .is_none_or(|conv| conv.id != tail.conversation_id)
    {
        return false;
    }

    if !tail.delta.removed_block_ids.is_empty() {
        let removed: HashSet<i64> = tail.delta.removed_block_ids.into_iter().collect();
        existing.blocks.retain(|block| !removed.contains(&block.id));
    }

    if !tail.delta.updated_blocks.is_empty() || !tail.delta.blocks.is_empty() {
        let mut index_by_id: HashMap<i64, usize> = existing
            .blocks
            .iter()
            .enumerate()
            .map(|(idx, block)| (block.id, idx))
            .collect();
        for updated in tail.delta.updated_blocks {
            if let Some(&existing_idx) = index_by_id.get(&updated.id) {
                existing.blocks[existing_idx] = updated;
            }
        }
        for incoming in tail.delta.blocks {
            if let Some(&existing_idx) = index_by_id.get(&incoming.id) {
                existing.blocks[existing_idx] = incoming;
            } else {
                let next_idx = existing.blocks.len();
                let _: Option<usize> = index_by_id.insert(incoming.id, next_idx);
                existing.blocks.push(incoming);
            }
        }
    }

    if tail.delta.newest_loaded_block_id.is_some() {
        existing.history.newest_loaded_block_id = tail.delta.newest_loaded_block_id;
    }
    if existing.history.oldest_loaded_block_id.is_none() && !existing.blocks.is_empty() {
        existing.history.oldest_loaded_block_id = oldest_cursor_block_id(&existing.blocks);
    }

    existing.conversations = tail.conversations;
    existing.active_conversation = tail.active_conversation;
    existing.streaming_tails = tail.streaming_tails;
    existing.queued_messages = tail.queued_messages;
    existing.queued_parked_by_stop = tail.queued_parked_by_stop;
    existing.settings = tail.settings;
    existing.latest_project_settings = tail.latest_project_settings;
    existing.is_running = tail.is_running;
    existing.has_background_work = tail.has_background_work;
    existing.background_tasks = tail.background_tasks;
    existing.run_status = tail.run_status;
    existing.subagents = tail.subagents;
    existing.recovery = tail.recovery;
    existing.owning_vm = tail.owning_vm;
    existing.available_commands = tail.available_commands;
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PrependOlderOutcome {
    pub(super) added_blocks: usize,
    pub(super) has_more_before: bool,
    pub(super) oldest_loaded_block_id: Option<i64>,
}

pub(super) fn prepend_older_blocks_into_snapshot(
    existing: &mut ManagerConversationResponse,
    expected_before_block_id: i64,
    page: ManagerBlocksPageResponse,
) -> Option<PrependOlderOutcome> {
    if existing
        .active_conversation
        .as_ref()
        .is_none_or(|conv| conv.id != page.conversation_id)
        || existing.history.oldest_loaded_block_id != Some(expected_before_block_id)
    {
        return None;
    }

    let mut seen: HashSet<i64> = existing.blocks.iter().map(|block| block.id).collect();
    let mut prepended = Vec::with_capacity(page.blocks.len() + existing.blocks.len());
    for block in page.blocks {
        if seen.insert(block.id) {
            prepended.push(block);
        }
    }
    let added_blocks = prepended.len();
    prepended.append(&mut existing.blocks);
    existing.blocks = prepended;
    existing.history.has_more_before = page.has_more_before;
    if page.oldest_loaded_block_id.is_some() {
        existing.history.oldest_loaded_block_id = page.oldest_loaded_block_id;
    } else if existing.history.oldest_loaded_block_id.is_none() && !existing.blocks.is_empty() {
        existing.history.oldest_loaded_block_id = oldest_cursor_block_id(&existing.blocks);
    }
    Some(PrependOlderOutcome {
        added_blocks,
        has_more_before: existing.history.has_more_before,
        oldest_loaded_block_id: existing.history.oldest_loaded_block_id,
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        DraftKindWire, HarnessId, InvalidHarnessId, ManagerBlockDto, ManagerBlockPayloadDto,
        ManagerBlocksPageResponse, ManagerBlocksTailResponse, ManagerConversationDto,
        ManagerConversationResponse, ManagerHistoryWindowDto, ManagerRole, ManagerTailDeltaDto,
        ManagerToolKind, ManagerToolPresentationDto,
    };

    use super::{
        PrependOlderOutcome, merge_incremental_tail_into_snapshot,
        prepend_older_blocks_into_snapshot, tail_requires_full_reload,
    };
    use crate::manager::ThreadTarget;
    use crate::manager::loading_state::ConversationLoadContext;

    fn conv(id: i64) -> ManagerConversationDto {
        ManagerConversationDto {
            id,
            project_id: Some(String::from("proj-1")),
            scratch: None,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 100,
            board_notifications_enabled: false,
            title: Some(format!("Chat {id}")),
            preview: String::new(),
            last_activity_at: Some(100),
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
        }
    }

    fn text(id: i64, role: ManagerRole, content: &str) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Text {
                role,
                content: content.to_owned(),
                queued_from: None,
            },
        }
    }

    fn base_snapshot(conv_id: i64, blocks: Vec<ManagerBlockDto>) -> ManagerConversationResponse {
        let active = conv(conv_id);
        let oldest = blocks.first().map(|b| b.id);
        let newest = blocks.last().map(|b| b.id);
        ManagerConversationResponse {
            conversations: vec![active.clone()],
            active_conversation: Some(active),
            blocks,
            history: ManagerHistoryWindowDto {
                has_more_before: true,
                oldest_loaded_block_id: oldest,
                newest_loaded_block_id: newest,
            },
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

    fn empty_tail(conv_id: i64) -> ManagerBlocksTailResponse {
        let active = conv(conv_id);
        ManagerBlocksTailResponse {
            conversation_id: conv_id,
            delta: ManagerTailDeltaDto::default(),
            conversations: vec![active.clone()],
            active_conversation: Some(active),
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

    #[test]
    fn incremental_tail_merge_appends_updates_removes_and_preserves_older_pages()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let mut snapshot = base_snapshot(
            10,
            vec![
                text(10, ManagerRole::User, "loaded older"),
                ManagerBlockDto {
                    id: 11,
                    created_at: 11,
                    payload: ManagerBlockPayloadDto::ToolCall {
                        call_id: String::from("c1"),
                        name: String::from("board_create_task"),
                        input: String::from("{}"),
                        interactive: false,
                        presentation: ManagerToolPresentationDto {
                            kind: ManagerToolKind::BoardWrite,
                            label: String::from("Created task"),
                            summary: String::from("New task"),
                            task_id: None,
                            draft_id: None,
                            draft_kind: None,
                            draft_path: None,
                            status_label: None,
                            description: None,
                            quotes: Vec::new(),
                        },
                    },
                },
                ManagerBlockDto {
                    id: 12,
                    created_at: 12,
                    payload: ManagerBlockPayloadDto::ModelSwitch {
                        from_harness: Some(cc.clone()),
                        from_model: Some(String::from("Alpha")),
                        to_harness: agy.clone(),
                        to_model: String::from("Beta"),
                        compacted: false,
                    },
                },
            ],
        );
        snapshot.history.has_more_before = true;
        snapshot.history.oldest_loaded_block_id = Some(10);
        snapshot.history.newest_loaded_block_id = Some(12);

        let mut tail = empty_tail(10);
        tail.delta.removed_block_ids = vec![12];
        tail.delta.updated_blocks = vec![ManagerBlockDto {
            id: 11,
            created_at: 11,
            payload: ManagerBlockPayloadDto::ToolCall {
                call_id: String::from("c1"),
                name: String::from("board_create_task"),
                input: String::from("{}"),
                interactive: false,
                presentation: ManagerToolPresentationDto {
                    kind: ManagerToolKind::BoardWrite,
                    label: String::from("Created #125"),
                    summary: String::from("New task"),
                    task_id: Some(125),
                    draft_id: Some(7),
                    draft_kind: Some(DraftKindWire::Design),
                    draft_path: None,
                    status_label: Some(String::from("Recorded")),
                    description: None,
                    quotes: Vec::new(),
                },
            },
        }];
        tail.delta.blocks = vec![
            ManagerBlockDto {
                id: 13,
                created_at: 13,
                payload: ManagerBlockPayloadDto::ModelSwitch {
                    from_harness: Some(cc),
                    from_model: Some(String::from("Alpha")),
                    to_harness: agy,
                    to_model: String::from("Beta"),
                    compacted: true,
                },
            },
            text(14, ManagerRole::User, "next question"),
            text(15, ManagerRole::Assistant, "next answer"),
        ];
        tail.delta.newest_loaded_block_id = Some(15);
        tail.is_running = true;

        assert!(merge_incremental_tail_into_snapshot(&mut snapshot, tail));
        assert_eq!(
            snapshot.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![10, 11, 13, 14, 15]
        );
        assert!(matches!(
            &snapshot.blocks[1].payload,
            ManagerBlockPayloadDto::ToolCall { presentation, .. }
                if presentation.label == "Created #125"
                    && presentation.task_id == Some(125)
                    && presentation.draft_id == Some(7)
                    && presentation.draft_kind == Some(DraftKindWire::Design)
        ));
        assert!(matches!(
            snapshot.blocks[2].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                compacted: true,
                ..
            }
        ));
        assert!(snapshot.history.has_more_before);
        assert_eq!(snapshot.history.oldest_loaded_block_id, Some(10));
        assert_eq!(snapshot.history.newest_loaded_block_id, Some(15));
        assert!(snapshot.is_running);
        Ok(())
    }

    #[test]
    fn incremental_tail_merge_rejects_reset_required_and_conversation_mismatch() {
        let mut snapshot = base_snapshot(10, vec![text(10, ManagerRole::User, "hi")]);

        let mut reset_tail = empty_tail(10);
        reset_tail.delta.reset_required = true;
        assert!(!merge_incremental_tail_into_snapshot(
            &mut snapshot,
            reset_tail.clone()
        ));
        let ctx = ConversationLoadContext::new(
            crate::chat_role::ChatScope::Project(String::from("proj-1")),
            ThreadTarget::Selected(10),
            0,
        );
        assert!(tail_requires_full_reload(&ctx, 10, &reset_tail));

        let wrong_conv_tail = empty_tail(20);
        assert!(!merge_incremental_tail_into_snapshot(
            &mut snapshot,
            wrong_conv_tail
        ));

        let latest_ctx = ConversationLoadContext::new(
            crate::chat_role::ChatScope::Project(String::from("proj-1")),
            ThreadTarget::Latest,
            0,
        );
        let mut newer_conv_tail = empty_tail(10);
        newer_conv_tail.conversations = vec![conv(10), conv(11)];
        assert!(tail_requires_full_reload(&latest_ctx, 10, &newer_conv_tail));
    }

    #[test]
    fn older_page_prepend_dedups_updates_cursor_and_rejects_stale_cursor_after_reset() {
        let mut snapshot = base_snapshot(
            10,
            vec![
                text(20, ManagerRole::User, "turn 2"),
                text(21, ManagerRole::Assistant, "reply 2"),
            ],
        );
        snapshot.history.has_more_before = true;
        snapshot.history.oldest_loaded_block_id = Some(20);
        snapshot.history.newest_loaded_block_id = Some(21);

        let page_1 = ManagerBlocksPageResponse {
            conversation_id: 10,
            blocks: vec![
                text(10, ManagerRole::User, "turn 1"),
                text(11, ManagerRole::Assistant, "reply 1"),
                text(20, ManagerRole::User, "duplicate should be skipped"),
            ],
            has_more_before: true,
            oldest_loaded_block_id: Some(10),
        };
        assert_eq!(
            prepend_older_blocks_into_snapshot(&mut snapshot, 20, page_1),
            Some(PrependOlderOutcome {
                added_blocks: 2,
                has_more_before: true,
                oldest_loaded_block_id: Some(10),
            })
        );
        assert_eq!(
            snapshot.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![10, 11, 20, 21]
        );
        assert!(snapshot.history.has_more_before);
        assert_eq!(snapshot.history.oldest_loaded_block_id, Some(10));
        assert_eq!(snapshot.history.newest_loaded_block_id, Some(21));

        let page_0 = ManagerBlocksPageResponse {
            conversation_id: 10,
            blocks: vec![
                text(1, ManagerRole::User, "turn 0"),
                text(2, ManagerRole::Assistant, "reply 0"),
            ],
            has_more_before: false,
            oldest_loaded_block_id: Some(1),
        };
        assert_eq!(
            prepend_older_blocks_into_snapshot(&mut snapshot, 10, page_0),
            Some(PrependOlderOutcome {
                added_blocks: 2,
                has_more_before: false,
                oldest_loaded_block_id: Some(1),
            })
        );
        assert_eq!(
            snapshot.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![1, 2, 10, 11, 20, 21]
        );
        assert!(!snapshot.history.has_more_before);
        assert_eq!(snapshot.history.oldest_loaded_block_id, Some(1));

        let wrong_conv_page = ManagerBlocksPageResponse {
            conversation_id: 99,
            blocks: vec![text(0, ManagerRole::User, "wrong")],
            has_more_before: false,
            oldest_loaded_block_id: Some(0),
        };
        assert_eq!(
            prepend_older_blocks_into_snapshot(&mut snapshot, 1, wrong_conv_page),
            None
        );
        assert_eq!(snapshot.blocks.len(), 6);

        let mut reloaded = base_snapshot(
            10,
            vec![
                text(40, ManagerRole::User, "turn 4"),
                text(41, ManagerRole::Assistant, "reply 4"),
            ],
        );
        reloaded.history.has_more_before = true;
        reloaded.history.oldest_loaded_block_id = Some(40);
        let stale_older_page = ManagerBlocksPageResponse {
            conversation_id: 10,
            blocks: vec![
                text(10, ManagerRole::User, "stale turn 1"),
                text(11, ManagerRole::Assistant, "stale reply 1"),
            ],
            has_more_before: true,
            oldest_loaded_block_id: Some(10),
        };
        assert_eq!(
            prepend_older_blocks_into_snapshot(&mut reloaded, 20, stale_older_page),
            None
        );
        assert_eq!(
            reloaded.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![40, 41]
        );
        assert_eq!(reloaded.history.oldest_loaded_block_id, Some(40));
        assert!(reloaded.history.has_more_before);
    }
}
