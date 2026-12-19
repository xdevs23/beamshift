// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{SPAN_WIDE, TermRow, TermSpan};

use super::cache::SelectionCache;
use super::{BufferPos, SelectionCoords, SelectionState};
use crate::terminal::CellPos;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::terminal) struct ExtractedSelection {
    pub(in crate::terminal) text: String,
    pub(in crate::terminal) missing_lines: usize,
}

pub(in crate::terminal) fn missing_lines_toast(has_text: bool, missing_lines: usize) -> String {
    if !has_text {
        return String::from("Selected off-screen lines are unavailable");
    }
    let noun = if missing_lines == 1 { "line" } else { "lines" };
    format!("Copied available text ({missing_lines} off-screen {noun} unavailable)")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowCell {
    Glyph(char),
    WideGlyphTail(char),
}

impl RowCell {
    const fn glyph(self) -> char {
        match self {
            Self::Glyph(glyph) | Self::WideGlyphTail(glyph) => glyph,
        }
    }

    const fn is_wide_glyph_tail(self) -> bool {
        matches!(self, Self::WideGlyphTail(_))
    }

    fn is_word(self) -> bool {
        !self.glyph().is_whitespace()
    }
}

fn row_cells_from_spans(spans: Option<&[TermSpan]>, cols: u16) -> Vec<RowCell> {
    let mut cells = vec![RowCell::Glyph(' '); usize::from(cols)];
    let Some(spans) = spans else {
        return cells;
    };
    for span in spans {
        let col = usize::from(span.col);
        if (span.flags & SPAN_WIDE) != 0 {
            if let Some(glyph) = span.text.chars().next() {
                let placed = [RowCell::Glyph(glyph), RowCell::WideGlyphTail(glyph)];
                for (cell, value) in cells.iter_mut().skip(col).zip(placed) {
                    *cell = value;
                }
            }
        } else {
            for (cell, glyph) in cells.iter_mut().skip(col).zip(span.text.chars()) {
                *cell = RowCell::Glyph(glyph);
            }
        }
    }
    cells
}

pub(in crate::terminal) fn word_cells_at(
    lines: &[TermRow],
    cols: u16,
    pos: CellPos,
) -> Option<(CellPos, CellPos)> {
    let spans = lines
        .get(usize::from(pos.row))
        .map(|row| row.spans.as_slice());
    let cells = row_cells_from_spans(spans, cols);
    let (start, end) = word_bounds_at(&cells, usize::from(pos.col))?;
    let cell_at = |col: usize| {
        u16::try_from(col)
            .ok()
            .map(|col| CellPos { row: pos.row, col })
    };
    Some((cell_at(start)?, cell_at(end)?))
}

fn word_bounds_at(cells: &[RowCell], idx: usize) -> Option<(usize, usize)> {
    if !cells.get(idx)?.is_word() {
        return None;
    }
    let start = cells[..idx]
        .iter()
        .rposition(|cell| !cell.is_word())
        .map_or(0, |gap| gap + 1);
    let end = cells[idx..]
        .iter()
        .position(|cell| !cell.is_word())
        .map_or(cells.len() - 1, |gap| idx + gap - 1);
    Some((start, end))
}

fn widen_col_bounds(
    start_spans: Option<&[TermSpan]>,
    end_spans: Option<&[TermSpan]>,
    cols: u16,
    start_col: u16,
    end_col: u16,
) -> (u16, u16) {
    let widened_start = if row_cells_from_spans(start_spans, cols)
        .get(usize::from(start_col))
        .is_some_and(|cell| cell.is_wide_glyph_tail())
    {
        start_col.saturating_sub(1)
    } else {
        start_col
    };
    let widened_end = match end_col.checked_add(1) {
        Some(next)
            if row_cells_from_spans(end_spans, cols)
                .get(usize::from(next))
                .is_some_and(|cell| cell.is_wide_glyph_tail()) =>
        {
            next
        }
        _ => end_col,
    };
    (widened_start, widened_end)
}

pub(in crate::terminal) fn widen_viewport_to_whole_glyphs(
    lines: &[TermRow],
    cols: u16,
    start: CellPos,
    end: CellPos,
) -> (CellPos, CellPos) {
    let (start_col, end_col) = widen_col_bounds(
        lines
            .get(usize::from(start.row))
            .map(|row| row.spans.as_slice()),
        lines
            .get(usize::from(end.row))
            .map(|row| row.spans.as_slice()),
        cols,
        start.col,
        end.col,
    );
    (
        CellPos {
            row: start.row,
            col: start_col,
        },
        CellPos {
            row: end.row,
            col: end_col,
        },
    )
}

pub(in crate::terminal) fn widen_scrollback_to_whole_glyphs(
    lines: &[TermRow],
    cache: &SelectionCache,
    viewport_top: u64,
    rows: u16,
    cols: u16,
    start: BufferPos,
    end: BufferPos,
) -> (BufferPos, BufferPos) {
    let start_spans = lookup_scrollback_spans(lines, cache, viewport_top, rows, start.row);
    let end_spans = lookup_scrollback_spans(lines, cache, viewport_top, rows, end.row);
    let (start_col, end_col) = widen_col_bounds(start_spans, end_spans, cols, start.col, end.col);
    (
        BufferPos {
            row: start.row,
            col: start_col,
        },
        BufferPos {
            row: end.row,
            col: end_col,
        },
    )
}

fn lookup_scrollback_spans<'a>(
    lines: &'a [TermRow],
    cache: &'a SelectionCache,
    viewport_top: u64,
    rows: u16,
    abs_row: u64,
) -> Option<&'a [TermSpan]> {
    let viewport_bottom = viewport_top.saturating_add(u64::from(rows));
    if abs_row >= viewport_top
        && abs_row < viewport_bottom
        && let Ok(rel_idx) = usize::try_from(abs_row - viewport_top)
        && let Some(row) = lines.get(rel_idx)
    {
        return Some(row.spans.as_slice());
    }
    cache.get(abs_row).map(|row| row.spans.as_slice())
}

fn extract_row_slice(
    spans: Option<&[TermSpan]>,
    cols: u16,
    col_start: usize,
    col_end: usize,
) -> String {
    let cells = row_cells_from_spans(spans, cols);
    let last_col = cells.len().saturating_sub(1);
    let clamped_end = col_end.min(last_col);
    if col_start <= clamped_end && clamped_end < cells.len() {
        let line: String = cells[col_start..=clamped_end]
            .iter()
            .filter_map(|cell| match cell {
                RowCell::Glyph(glyph) => Some(*glyph),
                RowCell::WideGlyphTail(_) => None,
            })
            .collect();
        line.trim_end().to_owned()
    } else {
        String::new()
    }
}

pub(in crate::terminal) fn extract_selection_text(
    selection: Option<SelectionState>,
    lines: &[TermRow],
    cache: &SelectionCache,
    viewport_top: u64,
    rows: u16,
    cols: u16,
) -> Option<ExtractedSelection> {
    let sel = selection.filter(|item| item.has_range())?;
    let mut out = Vec::new();
    let mut missing_lines = 0_usize;
    let max_col = usize::from(cols).saturating_sub(1);

    match sel.coords {
        SelectionCoords::Viewport { .. } => {
            let (start, end) = sel.coords.ordered_viewport()?;
            let (start, end) = widen_viewport_to_whole_glyphs(lines, cols, start, end);
            for row_num in start.row..=end.row {
                let col_start = if row_num == start.row {
                    usize::from(start.col)
                } else {
                    0
                };
                let col_end = if row_num == end.row {
                    usize::from(end.col)
                } else {
                    max_col
                };
                let spans = lines
                    .get(usize::from(row_num))
                    .map(|row| row.spans.as_slice());
                out.push(extract_row_slice(spans, cols, col_start, col_end));
            }
        }
        SelectionCoords::Scrollback { .. } => {
            let (start, end) = sel.coords.ordered_scrollback()?;
            let start_spans = lookup_scrollback_spans(lines, cache, viewport_top, rows, start.row);
            let end_spans = lookup_scrollback_spans(lines, cache, viewport_top, rows, end.row);
            let (start_col, end_col) =
                widen_col_bounds(start_spans, end_spans, cols, start.col, end.col);
            for abs_row in start.row..=end.row {
                let col_start = if abs_row == start.row {
                    usize::from(start_col)
                } else {
                    0
                };
                let col_end = if abs_row == end.row {
                    usize::from(end_col)
                } else {
                    max_col
                };
                if let Some(spans) =
                    lookup_scrollback_spans(lines, cache, viewport_top, rows, abs_row)
                {
                    out.push(extract_row_slice(Some(spans), cols, col_start, col_end));
                } else {
                    missing_lines = missing_lines.saturating_add(1);
                }
            }
        }
    }

    let text = out.join("\n");
    if text.is_empty() && missing_lines == 0 {
        None
    } else {
        Some(ExtractedSelection {
            text,
            missing_lines,
        })
    }
}
