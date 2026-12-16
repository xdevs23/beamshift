// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board_event::{
    BoardChangesPage, BoardChangesStatus, format_board_notification_items_markdown,
};
use beamshift_core::ledger::{
    BlockId, BlockPayload, BoardNotificationAppendOutcome, Conversation, LedgerStore, NewBlock,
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
pub(crate) fn build_pm_principal(conv: &Conversation) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("pm-notify-{}", conv.id.as_i64()),
        McpSubject::ManagerConversation(conv.id),
        conv.project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    )
}

#[must_use]
pub(crate) fn format_pm_board_notification(page: &BoardChangesPage) -> String {
    let items = format_board_notification_items_markdown(&page.events);
    if page.has_more {
        format!(
            "{items}\n\n_{} more board change(s) up to cursor #{}; call board_get_changes(after_cursor: {}) for the rest._",
            page.remaining_count, page.latest_cursor, page.next_cursor
        )
    } else {
        items
    }
}

pub(crate) fn flush_board_notifications_for_conversation(
    store: &SqliteStore,
    conv: &Conversation,
    skip_if_stopped: bool,
    now_ms: i64,
) -> Result<FlushOutcome, StoreError> {
    if !conv.board_notifications_enabled {
        return Ok(FlushOutcome::None);
    }
    let principal = build_pm_principal(conv);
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
    match page.status {
        BoardChangesStatus::Bootstrap | BoardChangesStatus::UpToDate => Ok(FlushOutcome::None),
        BoardChangesStatus::FilteredEmpty => {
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
        BoardChangesStatus::ChangesAvailable => {
            let new_cursor = if page.has_more {
                page.latest_cursor.max(page.next_cursor)
            } else {
                page.next_cursor
            };
            let total_events = page.returned_count.saturating_add(page.remaining_count);
            let event_count = u32::try_from(total_events).unwrap_or(u32::MAX);
            let block = NewBlock::visible(BlockPayload::BoardNotification {
                from_cursor: conv.board_notifications_cursor,
                to_cursor: new_cursor,
                event_count,
                markdown: format_pm_board_notification(&page),
                delivered_at: now_ms,
            });
            match store.try_append_board_notification(
                conv.id,
                conv.board_notifications_cursor,
                new_cursor,
                &block,
                skip_if_stopped,
            )? {
                BoardNotificationAppendOutcome::Appended(block_id) => {
                    Ok(FlushOutcome::Appended(block_id))
                }
                BoardNotificationAppendOutcome::SkippedStopped => Ok(FlushOutcome::SkippedStopped),
                BoardNotificationAppendOutcome::Disabled
                | BoardNotificationAppendOutcome::AlreadyAdvanced
                | BoardNotificationAppendOutcome::Missing => Ok(FlushOutcome::None),
            }
        }
    }
}
