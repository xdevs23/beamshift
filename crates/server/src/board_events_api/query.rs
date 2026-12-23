// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_event::{BoardChangesPage, BoardChangesStatus, BoardEvent};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_store::{SqliteStore, StoreError};

use super::MAX_CHANGES_LIMIT;

pub(crate) struct ChangesQuery<'a> {
    pub principal: &'a McpPrincipal,
    pub after_cursor: Option<i64>,
    pub limit: usize,
    pub filter_task_id: Option<TaskId>,
    pub exclude_self: bool,
}

pub(crate) fn query_board_changes_page(
    store: &SqliteStore,
    query: &ChangesQuery<'_>,
) -> Result<BoardChangesPage, StoreError> {
    let latest_cursor = store.latest_board_event_cursor(&query.principal.project_id)?;
    let Some(after) = query.after_cursor else {
        return Ok(BoardChangesPage {
            status: BoardChangesStatus::Bootstrap,
            from_cursor: None,
            next_cursor: latest_cursor,
            latest_cursor,
            returned_count: 0,
            has_more: false,
            remaining_count: 0,
            filtered_out_count: 0,
            summary: format!(
                "Cursor initialized at #{latest_cursor}. No prior events were replayed. Pass after_cursor: {latest_cursor} on your next call to fetch new board changes."
            ),
            events: Vec::new(),
        });
    };

    let legacy_cursor_ceiling = store.board_legacy_cursor_ceiling()?;
    if after > 0 && after <= legacy_cursor_ceiling {
        return Ok(BoardChangesPage {
            status: BoardChangesStatus::Bootstrap,
            from_cursor: Some(after),
            next_cursor: latest_cursor,
            latest_cursor,
            returned_count: 0,
            has_more: false,
            remaining_count: 0,
            filtered_out_count: 0,
            summary: format!(
                "Cursor #{after} predates the board ledger migration and was reset to #{latest_cursor}. No baseline rows were replayed. Pass after_cursor: {latest_cursor} on your next call to fetch new board changes."
            ),
            events: Vec::new(),
        });
    }

    if after >= latest_cursor {
        return Ok(BoardChangesPage {
            status: BoardChangesStatus::UpToDate,
            from_cursor: Some(after),
            next_cursor: latest_cursor,
            latest_cursor,
            returned_count: 0,
            has_more: false,
            remaining_count: 0,
            filtered_out_count: 0,
            summary: format!(
                "Board is up to date at cursor #{latest_cursor}. No new events occurred after cursor #{after}."
            ),
            events: Vec::new(),
        });
    }

    scan_changes_after(store, query, after, latest_cursor)
}

fn scan_changes_after(
    store: &SqliteStore,
    query: &ChangesQuery<'_>,
    after: i64,
    latest_cursor: i64,
) -> Result<BoardChangesPage, StoreError> {
    let page_limit = query.limit.clamp(1, MAX_CHANGES_LIMIT);
    let chunk_size = page_limit.max(64);
    let mut matched: Vec<BoardEvent> = Vec::with_capacity(page_limit.min(64));
    let mut filtered_out_count: usize = 0;
    let mut scan_after = after;
    let mut last_scanned_seq = after;

    loop {
        let chunk =
            store.list_board_events_since(&query.principal.project_id, scan_after, chunk_size)?;
        if chunk.is_empty() {
            break;
        }
        let exhausted = chunk.len() < chunk_size;
        for event in chunk {
            if matched.len() == page_limit {
                break;
            }
            last_scanned_seq = event.seq;
            if event.is_relevant_to(query.principal, query.filter_task_id, query.exclude_self) {
                matched.push(event);
            } else {
                filtered_out_count = filtered_out_count.saturating_add(1);
            }
        }
        if matched.len() == page_limit || exhausted {
            break;
        }
        scan_after = last_scanned_seq;
    }

    let (next_cursor, latest_cursor, remaining_count, has_more) = if matched.len() == page_limit {
        let tail = count_remaining_relevant(store, query, last_scanned_seq, chunk_size)?;
        let max_cursor = latest_cursor.max(tail.last_seq);
        if tail.relevant == 0 {
            filtered_out_count = filtered_out_count.saturating_add(tail.filtered_out);
            (max_cursor, max_cursor, 0, false)
        } else {
            (last_scanned_seq, max_cursor, tail.relevant, true)
        }
    } else {
        let max_cursor = latest_cursor.max(last_scanned_seq);
        (max_cursor, max_cursor, 0, false)
    };

    let returned_count = matched.len();
    let (status, summary) = summarize_scan_outcome(
        after,
        next_cursor,
        returned_count,
        filtered_out_count,
        remaining_count,
        has_more,
    );

    Ok(BoardChangesPage {
        status,
        from_cursor: Some(after),
        next_cursor,
        latest_cursor,
        returned_count,
        has_more,
        remaining_count,
        filtered_out_count,
        summary,
        events: matched,
    })
}

struct RemainingTail {
    relevant: usize,
    filtered_out: usize,
    last_seq: i64,
}

fn count_remaining_relevant(
    store: &SqliteStore,
    query: &ChangesQuery<'_>,
    after_seq: i64,
    chunk_size: usize,
) -> Result<RemainingTail, StoreError> {
    let mut relevant: usize = 0;
    let mut filtered_out: usize = 0;
    let mut cursor = after_seq;

    loop {
        let chunk =
            store.list_board_events_since(&query.principal.project_id, cursor, chunk_size)?;
        if chunk.is_empty() {
            break;
        }
        let exhausted = chunk.len() < chunk_size;
        for event in chunk {
            cursor = event.seq;
            if event.is_relevant_to(query.principal, query.filter_task_id, query.exclude_self) {
                relevant = relevant.saturating_add(1);
            } else {
                filtered_out = filtered_out.saturating_add(1);
            }
        }
        if exhausted {
            break;
        }
    }

    Ok(RemainingTail {
        relevant,
        filtered_out,
        last_seq: cursor,
    })
}

fn summarize_scan_outcome(
    after: i64,
    next_cursor: i64,
    returned_count: usize,
    filtered_out_count: usize,
    remaining_count: usize,
    has_more: bool,
) -> (BoardChangesStatus, String) {
    if returned_count == 0 && filtered_out_count > 0 {
        let summary = format!(
            "No matching changes between cursors #{after} and #{next_cursor} ({filtered_out_count} project board event(s) occurred but were filtered out for your scope/filter). Cursor advanced to #{next_cursor}."
        );
        return (BoardChangesStatus::FilteredEmpty, summary);
    }
    if returned_count == 0 {
        let summary = format!(
            "Board is up to date at cursor #{next_cursor}. No new events occurred after cursor #{after}."
        );
        return (BoardChangesStatus::UpToDate, summary);
    }
    let mut parts = vec![format!(
        "Returned {returned_count} board change(s) from cursor #{after} through #{next_cursor}."
    )];
    if filtered_out_count > 0 {
        parts.push(format!(
            "Skipped {filtered_out_count} out-of-scope event(s)."
        ));
    }
    if has_more {
        parts.push(format!(
            "{remaining_count} newer event(s) remain past cursor #{next_cursor}; pass after_cursor: {next_cursor} to continue."
        ));
    }
    (BoardChangesStatus::ChangesAvailable, parts.join(" "))
}
