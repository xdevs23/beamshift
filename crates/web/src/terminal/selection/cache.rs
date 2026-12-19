// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::BTreeMap;

use beamshift_contracts::{TermClientMessage, TermHistoryRow, TermRow};

use super::SelectionState;
use crate::terminal::TermGridState;

pub(in crate::terminal) struct HistoryLinesReply {
    pub(in crate::terminal) start_line: u64,
    pub(in crate::terminal) lines: Vec<TermHistoryRow>,
    pub(in crate::terminal) has_more: bool,
    pub(in crate::terminal) unavailable: bool,
}

#[derive(Debug, Default)]
pub(in crate::terminal) struct SelectionCache {
    lines: BTreeMap<u64, TermHistoryRow>,
    in_flight: Option<(u64, u64)>,
    unavailable: bool,
    needs_gap_scan: bool,
}

impl SelectionCache {
    pub(in crate::terminal) fn clear(&mut self) {
        self.lines.clear();
        self.in_flight = None;
        self.unavailable = false;
        self.needs_gap_scan = false;
    }

    pub(in crate::terminal) const fn clear_in_flight(&mut self) {
        self.in_flight = None;
        self.needs_gap_scan = true;
    }

    pub(super) const fn mark_needs_gap_scan(&mut self) {
        self.needs_gap_scan = true;
    }

    pub(in crate::terminal) fn reset_for_selection(
        &mut self,
        sel: SelectionState,
        viewport_top: u64,
        lines: &[TermRow],
    ) {
        self.clear();
        self.sync_with_selection(sel, viewport_top, lines);
    }

    pub(in crate::terminal) fn sync_with_selection(
        &mut self,
        sel: SelectionState,
        viewport_top: u64,
        lines: &[TermRow],
    ) {
        let Some((start, end)) = sel.coords.ordered_scrollback() else {
            self.clear();
            return;
        };
        self.prune_to_range(start.row, end.row);
        self.merge_viewport_in_range(viewport_top, lines, start.row, end.row);
        self.needs_gap_scan = true;
    }

    pub(super) fn prune_to_range(&mut self, start_row: u64, end_row: u64) {
        if self.lines.is_empty() {
            return;
        }
        let first_ok = self
            .lines
            .first_key_value()
            .is_some_and(|(&key, _)| key >= start_row);
        let last_ok = self
            .lines
            .last_key_value()
            .is_some_and(|(&key, _)| key <= end_row);
        if first_ok && last_ok {
            return;
        }
        if !first_ok {
            self.lines = self.lines.split_off(&start_row);
        }
        if !last_ok && let Some(after_end) = end_row.checked_add(1) {
            drop(self.lines.split_off(&after_end));
        }
    }

    pub(super) fn evict_before(&mut self, min_row: u64) {
        if self
            .lines
            .first_key_value()
            .is_some_and(|(&first, _)| first < min_row)
        {
            self.lines = self.lines.split_off(&min_row);
        }
    }

    pub(super) fn evict_offscreen_from(
        &mut self,
        min_live_row: u64,
        viewport_top: u64,
        rows: u16,
    ) -> bool {
        let viewport_bottom = viewport_top.saturating_add(u64::from(rows));
        let stale_keys: Vec<u64> = self
            .lines
            .range(min_live_row..)
            .map(|(&abs_row, _)| abs_row)
            .filter(|&abs_row| abs_row < viewport_top || abs_row >= viewport_bottom)
            .collect();
        let evicted = !stale_keys.is_empty();
        for key in stale_keys {
            drop(self.lines.remove(&key));
        }
        evicted
    }

    pub(super) fn merge_viewport_in_range(
        &mut self,
        viewport_top: u64,
        lines: &[TermRow],
        start_row: u64,
        end_row: u64,
    ) {
        let Ok(lines_len_u64) = u64::try_from(lines.len()) else {
            return;
        };
        if lines_len_u64 == 0 {
            return;
        }
        let viewport_last = viewport_top.saturating_add(lines_len_u64 - 1);
        let overlap_start = viewport_top.max(start_row);
        let overlap_end = viewport_last.min(end_row);
        if overlap_start > overlap_end {
            return;
        }
        for abs_row in overlap_start..=overlap_end {
            let Ok(rel_idx) = usize::try_from(abs_row - viewport_top) else {
                break;
            };
            if let Some(row) = lines.get(rel_idx) {
                self.replace_row(abs_row, history_row_from_term_row(row));
            }
        }
    }

    pub(super) fn merge_changed_rows_in_range(
        &mut self,
        viewport_top: u64,
        lines: &[TermRow],
        changed_rows: &[u16],
        start_row: u64,
        end_row: u64,
    ) {
        for &row_idx in changed_rows {
            let abs_row = viewport_top.saturating_add(u64::from(row_idx));
            if abs_row >= start_row
                && abs_row <= end_row
                && let Some(row) = lines.get(usize::from(row_idx))
            {
                self.replace_row(abs_row, history_row_from_term_row(row));
            }
        }
    }

    fn replace_row(&mut self, abs_row: u64, row: TermHistoryRow) {
        drop(self.lines.insert(abs_row, row));
    }

    fn upsert(&mut self, abs_row: u64, row: TermHistoryRow) -> bool {
        self.lines.insert(abs_row, row).is_none()
    }

    pub(super) fn get(&self, abs_row: u64) -> Option<&TermHistoryRow> {
        self.lines.get(&abs_row)
    }

    fn contains(&self, abs_row: u64) -> bool {
        self.lines.contains_key(&abs_row)
    }

    fn is_fully_covered(
        &self,
        start_row: u64,
        end_row: u64,
        viewport_top: u64,
        visible_count: u64,
    ) -> bool {
        let Some(selected_count) = end_row
            .checked_sub(start_row)
            .and_then(|diff| diff.checked_add(1))
        else {
            return true;
        };
        if u64::try_from(self.lines.len()).ok() == Some(selected_count) {
            return true;
        }
        visible_count > 0
            && start_row >= viewport_top
            && end_row < viewport_top.saturating_add(visible_count)
    }

    pub(in crate::terminal) fn take_next_request(
        &mut self,
        sel: Option<SelectionState>,
        viewport_top: u64,
        rows: u16,
        lines_len: usize,
    ) -> Option<(u64, u64)> {
        if !self.needs_gap_scan || self.in_flight.is_some() || self.unavailable {
            return None;
        }
        let sel = sel?;
        self.needs_gap_scan = false;
        let gap = missing_selection_line_range(sel, viewport_top, rows, lines_len, self)?;
        self.in_flight = Some(gap);
        Some(gap)
    }
}

fn history_row_from_term_row(row: &TermRow) -> TermHistoryRow {
    TermHistoryRow {
        wrapped: row.wrapped,
        spans: row.spans.clone(),
    }
}

pub(super) fn missing_selection_line_range(
    sel: SelectionState,
    viewport_top: u64,
    rows: u16,
    lines_len: usize,
    cache: &SelectionCache,
) -> Option<(u64, u64)> {
    let (start, end) = sel.coords.ordered_scrollback()?;
    let mut cursor = start.row;
    let end_row = end.row;
    if cursor > end_row {
        return None;
    }

    let lines_len_u64 = u64::try_from(lines_len).ok()?;
    let visible_count = u64::from(rows).min(lines_len_u64);
    if cache.is_fully_covered(start.row, end_row, viewport_top, visible_count) {
        return None;
    }

    let viewport_bottom = viewport_top.saturating_add(visible_count);

    while cursor <= end_row {
        if visible_count > 0 && cursor >= viewport_top && cursor < viewport_bottom {
            cursor = viewport_bottom;
        } else if cache.contains(cursor) {
            cursor = cursor.checked_add(1)?;
        } else {
            break;
        }
    }

    if cursor > end_row {
        return None;
    }

    let gap_start = cursor;
    let mut next_present = end_row.saturating_add(1);
    if visible_count > 0 && viewport_top > gap_start {
        next_present = next_present.min(viewport_top);
    }
    if let Some(after_start) = gap_start.checked_add(1)
        && after_start <= end_row
        && let Some((&cached_row, _)) = cache.lines.range(after_start..=end_row).next()
    {
        next_present = next_present.min(cached_row);
    }

    let gap_end = next_present.checked_sub(1)?.min(end_row);
    (gap_start <= gap_end).then_some((gap_start, gap_end))
}

pub(in crate::terminal) fn apply_history_lines(
    selection: Option<SelectionState>,
    alt_screen: bool,
    current_history_base: u64,
    cache: &mut SelectionCache,
    reply: HistoryLinesReply,
) -> bool {
    cache.in_flight = None;
    if reply.unavailable {
        cache.unavailable = true;
        cache.needs_gap_scan = false;
        return false;
    }
    if alt_screen {
        return false;
    }
    let Some((start, end)) = selection.and_then(|sel| sel.coords.ordered_scrollback()) else {
        return false;
    };
    let received_any = !reply.lines.is_empty();
    let mut added_new = false;
    for (offset, row) in reply.lines.into_iter().enumerate() {
        let Ok(offset_u64) = u64::try_from(offset) else {
            break;
        };
        let Some(abs_row) = reply.start_line.checked_add(offset_u64) else {
            break;
        };
        if abs_row >= current_history_base
            && abs_row >= start.row
            && abs_row <= end.row
            && cache.upsert(abs_row, row)
        {
            added_new = true;
        }
    }
    let should_continue = added_new || (reply.has_more && received_any);
    if should_continue {
        cache.needs_gap_scan = true;
    }
    should_continue
}

pub(in crate::terminal) fn request_missing_history_lines(
    grid: &RefCell<TermGridState>,
    send: impl FnOnce(&TermClientMessage) -> bool,
) {
    let request = grid.borrow_mut().take_missing_history_request();
    if let Some((start_line, end_line)) = request
        && !send(&TermClientMessage::FetchHistoryLines {
            start_line,
            end_line,
        })
    {
        grid.borrow_mut().clear_history_request_in_flight();
    }
}
