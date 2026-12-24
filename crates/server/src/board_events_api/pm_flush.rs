// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};

use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_draft::{PendingDraftRejection, PendingDraftRejectionRef};
use beamshift_core::board_event::{
    BoardChangesPage, BoardChangesStatus, BoardEvent, BoardEventActor, BoardEventKind,
    format_board_notification_items_markdown,
};
use beamshift_core::ledger::{
    BlockId, BlockPayload, BoardNotificationAppendOutcome, BoardNotificationCursorUpdate,
    Conversation, ConversationId, LedgerStore, NewBlock,
};
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_store::{SqliteStore, StoreError};

use super::{ChangesQuery, DEFAULT_CHANGES_LIMIT, query_board_changes_page};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlushOutcome {
    None,
    AdvancedOnly,
    Appended(BlockId),
    SkippedStopped,
}

#[must_use]
pub(crate) fn build_pm_principal(conv: &Conversation) -> Option<McpPrincipal> {
    let project_id = conv.project_id.as_ref()?;
    Some(McpPrincipal::for_role(
        format!("pm-notify-{}", conv.id.as_i64()),
        McpSubject::ManagerConversation(conv.id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    ))
}

#[must_use]
fn format_pending_draft_rejection_markdown(rejection: &PendingDraftRejection) -> String {
    let draft = &rejection.draft;
    let actor = BoardEventActor::user();
    let mut out = format!(
        "- [#{}] Draft #{} \"{}\" on {} ([`{}`](/api/drafts/{}/content)) was rejected (by {}):",
        rejection.event_seq,
        draft.id,
        draft.title,
        draft.target.display_key(),
        draft.file_path,
        draft.id,
        actor.label,
    );
    for line in draft.feedback.lines() {
        out.push('\n');
        if line.is_empty() {
            out.push_str("  >");
        } else {
            out.push_str("  > ");
            out.push_str(line);
        }
    }
    out
}

#[must_use]
fn coalesce_task_updates(events: &[BoardEvent]) -> Vec<&BoardEvent> {
    let mut latest_update_seq: HashMap<TaskId, i64> = HashMap::new();
    for event in events {
        if event.kind == BoardEventKind::TaskUpdated
            && let Some(task_id) = event.task_id
        {
            let entry = latest_update_seq.entry(task_id).or_insert(event.seq);
            *entry = (*entry).max(event.seq);
        }
    }
    events
        .iter()
        .filter(|event| {
            if event.kind == BoardEventKind::TaskUpdated
                && let Some(task_id) = event.task_id
            {
                latest_update_seq.get(&task_id).copied() == Some(event.seq)
            } else {
                true
            }
        })
        .collect()
}

#[must_use]
fn format_pm_notification_markdown(
    page: Option<&BoardChangesPage>,
    pending_rejections: &[PendingDraftRejection],
) -> String {
    let rejection_seqs: BTreeSet<i64> = pending_rejections
        .iter()
        .map(|rejection| rejection.event_seq)
        .collect();
    let mut entries: Vec<(i64, usize, String)> = Vec::new();
    if let Some(page) = page {
        for (idx, event) in coalesce_task_updates(&page.events).into_iter().enumerate() {
            if !rejection_seqs.contains(&event.seq) {
                entries.push((
                    event.seq,
                    idx,
                    format_board_notification_items_markdown(std::slice::from_ref(event)),
                ));
            }
        }
    }
    for (idx, rejection) in pending_rejections.iter().enumerate() {
        entries.push((
            rejection.event_seq,
            idx,
            format_pending_draft_rejection_markdown(rejection),
        ));
    }
    entries.sort_by_key(|(seq, idx, _)| (*seq, *idx));
    let mut out = entries
        .into_iter()
        .map(|(_, _, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(page) = page
        && page.has_more
        && page.remaining_count > 0
    {
        let footer = format!(
            "_{} more board change(s) up to cursor #{}; call board_get_changes(after_cursor: {}) for the rest._",
            page.remaining_count, page.latest_cursor, page.next_cursor
        );
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&footer);
    }
    out
}

fn rejection_refs(rejections: &[PendingDraftRejection]) -> Vec<PendingDraftRejectionRef> {
    rejections
        .iter()
        .map(|rejection| PendingDraftRejectionRef {
            draft_id: rejection.draft.id,
            event_seq: rejection.event_seq,
        })
        .collect()
}

fn rejection_cursor_bounds(rejections: &[PendingDraftRejection]) -> Option<(i64, i64)> {
    let min_seq = rejections
        .iter()
        .map(|rejection| rejection.event_seq)
        .min()?;
    let max_seq = rejections
        .iter()
        .map(|rejection| rejection.event_seq)
        .max()?;
    Some((min_seq.saturating_sub(1), max_seq))
}

const fn map_append_outcome(outcome: BoardNotificationAppendOutcome) -> FlushOutcome {
    match outcome {
        BoardNotificationAppendOutcome::Appended(block_id) => FlushOutcome::Appended(block_id),
        BoardNotificationAppendOutcome::SkippedStopped => FlushOutcome::SkippedStopped,
        BoardNotificationAppendOutcome::Disabled
        | BoardNotificationAppendOutcome::AlreadyAdvanced
        | BoardNotificationAppendOutcome::Missing => FlushOutcome::None,
    }
}

fn append_pending_rejections_only(
    store: &SqliteStore,
    conv_id: ConversationId,
    pending_rejections: &[PendingDraftRejection],
    skip_if_stopped: bool,
    now_ms: i64,
) -> Result<FlushOutcome, StoreError> {
    let Some((from_cursor, to_cursor)) = rejection_cursor_bounds(pending_rejections) else {
        return Ok(FlushOutcome::None);
    };
    let refs = rejection_refs(pending_rejections);
    let event_count = u32::try_from(pending_rejections.len()).unwrap_or(u32::MAX);
    let block = NewBlock::visible(BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown: format_pm_notification_markdown(None, pending_rejections),
        delivered_at: now_ms,
    });
    Ok(map_append_outcome(store.try_append_board_notification(
        conv_id,
        BoardNotificationCursorUpdate::Unchanged,
        &refs,
        &block,
        skip_if_stopped,
    )?))
}

fn append_board_update_with_rejections(
    store: &SqliteStore,
    conv: &Conversation,
    page: Option<&BoardChangesPage>,
    new_cursor: i64,
    pending_rejections: &[PendingDraftRejection],
    skip_if_stopped: bool,
    now_ms: i64,
) -> Result<FlushOutcome, StoreError> {
    let total_events = match page {
        Some(page) => {
            let pre_cursor_rejections = pending_rejections
                .iter()
                .filter(|rejection| rejection.event_seq <= conv.board_notifications_cursor)
                .count();
            coalesce_task_updates(&page.events)
                .len()
                .saturating_add(page.remaining_count)
                .saturating_add(pre_cursor_rejections)
        }
        None => pending_rejections.len(),
    };
    let (from_cursor, to_cursor) = match rejection_cursor_bounds(pending_rejections) {
        Some((rej_from, rej_to)) => (
            conv.board_notifications_cursor.min(rej_from),
            new_cursor.max(rej_to),
        ),
        None => (conv.board_notifications_cursor, new_cursor),
    };
    let event_count = u32::try_from(total_events).unwrap_or(u32::MAX);
    let refs = rejection_refs(pending_rejections);
    let block = NewBlock::visible(BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown: format_pm_notification_markdown(page, pending_rejections),
        delivered_at: now_ms,
    });
    Ok(map_append_outcome(store.try_append_board_notification(
        conv.id,
        BoardNotificationCursorUpdate::Advance {
            expected_cursor: conv.board_notifications_cursor,
            new_cursor,
        },
        &refs,
        &block,
        skip_if_stopped,
    )?))
}

pub(crate) fn flush_board_notifications_for_conversation(
    store: &SqliteStore,
    conv: &Conversation,
    skip_if_stopped: bool,
    now_ms: i64,
) -> Result<FlushOutcome, StoreError> {
    if !conv.board_notifications_enabled {
        let pending_rejections = store.list_pending_draft_rejections_for_conversation(conv.id)?;
        return append_pending_rejections_only(
            store,
            conv.id,
            &pending_rejections,
            skip_if_stopped,
            now_ms,
        );
    }

    let Some(principal) = build_pm_principal(conv) else {
        return Ok(FlushOutcome::None);
    };
    let page = query_board_changes_page(
        store,
        &ChangesQuery {
            principal: &principal,
            after_cursor: Some(conv.board_notifications_cursor),
            limit: DEFAULT_CHANGES_LIMIT,
            filter_task_id: None,
            exclude_self: true,
        },
    )?;
    let pending_rejections: Vec<PendingDraftRejection> = store
        .list_pending_draft_rejections_for_conversation(conv.id)?
        .into_iter()
        .filter(|rejection| rejection.event_seq <= page.latest_cursor)
        .collect();

    match page.status {
        BoardChangesStatus::Bootstrap | BoardChangesStatus::UpToDate => {
            append_pending_rejections_only(
                store,
                conv.id,
                &pending_rejections,
                skip_if_stopped,
                now_ms,
            )
        }
        BoardChangesStatus::FilteredEmpty if pending_rejections.is_empty() => {
            let advanced = store.advance_board_notifications_cursor(
                conv.id,
                conv.board_notifications_cursor,
                page.next_cursor,
            )?;
            Ok(if advanced {
                FlushOutcome::AdvancedOnly
            } else {
                FlushOutcome::None
            })
        }
        BoardChangesStatus::FilteredEmpty => append_board_update_with_rejections(
            store,
            conv,
            None,
            page.next_cursor,
            &pending_rejections,
            skip_if_stopped,
            now_ms,
        ),
        BoardChangesStatus::ChangesAvailable => {
            let new_cursor = if page.has_more {
                page.latest_cursor.max(page.next_cursor)
            } else {
                page.next_cursor
            };
            append_board_update_with_rejections(
                store,
                conv,
                Some(&page),
                new_cursor,
                &pending_rejections,
                skip_if_stopped,
                now_ms,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_core::board::{AuthorKind, TaskId};
    use beamshift_core::board_event::{
        BoardChangesPage, BoardChangesStatus, BoardEvent, BoardEventKind,
    };
    use beamshift_core::project::ProjectId;

    use super::{coalesce_task_updates, format_pm_notification_markdown};

    fn make_event(
        seq: i64,
        task_id: Option<i64>,
        kind: BoardEventKind,
        summary: &str,
    ) -> BoardEvent {
        BoardEvent {
            seq,
            project_id: ProjectId::new("proj-1"),
            task_id: task_id.map(TaskId::new),
            secondary_task_id: None,
            parent_task_id: None,
            previous_parent_task_id: None,
            milestone_id: None,
            track: None,
            previous_track: None,
            kind,
            actor_kind: AuthorKind::User,
            actor_label: String::from("User"),
            actor_subject: None,
            actor_link_id: None,
            summary: summary.to_owned(),
            created_at: seq * 1_000,
        }
    }

    #[test]
    fn coalesce_task_updates_keeps_only_latest_update_per_task_and_preserves_other_kinds() {
        let events = vec![
            make_event(
                1,
                Some(10),
                BoardEventKind::TaskCreated,
                "Created #10 (untitled) (recorded)",
            ),
            make_event(
                2,
                Some(10),
                BoardEventKind::TaskUpdated,
                "Updated #10 \"Draft\"",
            ),
            make_event(
                3,
                Some(20),
                BoardEventKind::TaskUpdated,
                "Updated #20 \"Other v1\"",
            ),
            make_event(
                4,
                Some(10),
                BoardEventKind::TaskUpdated,
                "Updated #10 \"Draft title\"",
            ),
            make_event(
                5,
                Some(10),
                BoardEventKind::TaskStatusMoved,
                "Moved #10 \"Draft title\" from recorded to ready",
            ),
            make_event(
                6,
                Some(20),
                BoardEventKind::TaskUpdated,
                "Updated #20 \"Other v2\"",
            ),
            make_event(
                7,
                Some(10),
                BoardEventKind::TaskUpdated,
                "Updated #10 \"Final title\"",
            ),
        ];

        let coalesced = coalesce_task_updates(&events);
        let seqs: Vec<i64> = coalesced.iter().map(|event| event.seq).collect();
        assert_eq!(seqs, vec![1, 5, 6, 7]);

        let page = BoardChangesPage {
            status: BoardChangesStatus::ChangesAvailable,
            from_cursor: Some(0),
            events,
            returned_count: 7,
            next_cursor: 7,
            latest_cursor: 7,
            has_more: false,
            remaining_count: 0,
            filtered_out_count: 0,
            summary: String::new(),
        };
        let markdown = format_pm_notification_markdown(Some(&page), &[]);
        assert!(markdown.contains("[#1] Created #10 (untitled) (recorded)"));
        assert!(!markdown.contains("[#2]"));
        assert!(!markdown.contains("[#3]"));
        assert!(!markdown.contains("[#4]"));
        assert!(markdown.contains("[#5] Moved #10"));
        assert!(markdown.contains("[#6] Updated #20 \"Other v2\""));
        assert!(markdown.contains("[#7] Updated #10 \"Final title\""));
    }
}
