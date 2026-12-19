// SPDX-License-Identifier: AGPL-3.0-only

mod autoscroll;
mod cache;
mod extract;
#[cfg(test)]
mod tests;

use beamshift_contracts::TermRow;
use web_sys::CanvasRenderingContext2d;

use super::{CELL_HEIGHT_PX, CellPos};

pub(super) use autoscroll::{SelectionAutoScroller, edge_autoscroll_delta};
pub(super) use cache::{
    HistoryLinesReply, SelectionCache, apply_history_lines, request_missing_history_lines,
};
pub(super) use extract::{
    ExtractedSelection, extract_selection_text, missing_lines_toast,
    widen_scrollback_to_whole_glyphs, widen_viewport_to_whole_glyphs, word_cells_at,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct BufferPos {
    pub(super) row: u64,
    pub(super) col: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionCoords {
    Viewport {
        anchor: CellPos,
        active: CellPos,
    },
    Scrollback {
        anchor: BufferPos,
        active: BufferPos,
    },
}

impl SelectionCoords {
    pub(super) fn set_active(&mut self, pos: CellPos, viewport_top: u64) -> bool {
        match self {
            Self::Viewport { active, .. } => {
                let changed = *active != pos;
                *active = pos;
                changed
            }
            Self::Scrollback { active, .. } => {
                let next = viewport_cell_to_buffer(pos, viewport_top);
                let changed = *active != next;
                *active = next;
                changed
            }
        }
    }

    pub(super) fn has_non_empty_span(self) -> bool {
        match self {
            Self::Viewport { anchor, active } => anchor != active,
            Self::Scrollback { anchor, active } => anchor != active,
        }
    }

    pub(super) const fn is_scrollback(self) -> bool {
        matches!(self, Self::Scrollback { .. })
    }

    pub(super) fn ordered_viewport(self) -> Option<(CellPos, CellPos)> {
        match self {
            Self::Viewport { anchor, active } => Some(order_pair(anchor, active)),
            Self::Scrollback { .. } => None,
        }
    }

    pub(super) fn ordered_scrollback(self) -> Option<(BufferPos, BufferPos)> {
        match self {
            Self::Scrollback { anchor, active } => Some(order_pair(anchor, active)),
            Self::Viewport { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SelectionOrigin {
    Pointer,
    Touch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SelectionState {
    pub(super) coords: SelectionCoords,
    pub(super) dragging: bool,
    pub(super) origin: SelectionOrigin,
}

impl SelectionState {
    pub(super) fn start_pointer(pos: CellPos, alt_screen: bool, viewport_top: u64) -> Self {
        let coords = if alt_screen {
            SelectionCoords::Viewport {
                anchor: pos,
                active: pos,
            }
        } else {
            let buffer_pos = viewport_cell_to_buffer(pos, viewport_top);
            SelectionCoords::Scrollback {
                anchor: buffer_pos,
                active: buffer_pos,
            }
        };
        Self {
            coords,
            dragging: true,
            origin: SelectionOrigin::Pointer,
        }
    }

    pub(super) fn from_viewport_range(
        start: CellPos,
        end: CellPos,
        origin: SelectionOrigin,
        alt_screen: bool,
        viewport_top: u64,
    ) -> Self {
        let coords = if alt_screen {
            SelectionCoords::Viewport {
                anchor: start,
                active: end,
            }
        } else {
            SelectionCoords::Scrollback {
                anchor: viewport_cell_to_buffer(start, viewport_top),
                active: viewport_cell_to_buffer(end, viewport_top),
            }
        };
        Self {
            coords,
            dragging: false,
            origin,
        }
    }

    pub(super) const fn from_scrollback_range(
        start: BufferPos,
        end: BufferPos,
        origin: SelectionOrigin,
    ) -> Self {
        Self {
            coords: SelectionCoords::Scrollback {
                anchor: start,
                active: end,
            },
            dragging: false,
            origin,
        }
    }

    pub(super) fn has_range(self) -> bool {
        !self.dragging || self.coords.has_non_empty_span()
    }
}

pub(super) const fn viewport_top_row(
    history_base: u64,
    history_size: u64,
    display_offset: u64,
) -> u64 {
    history_base.saturating_add(history_size.saturating_sub(display_offset))
}

fn viewport_cell_to_buffer(pos: CellPos, viewport_top: u64) -> BufferPos {
    BufferPos {
        row: viewport_top.saturating_add(u64::from(pos.row)),
        col: pos.col,
    }
}

fn order_pair<T: Ord>(a: T, b: T) -> (T, T) {
    if a <= b { (a, b) } else { (b, a) }
}

pub(super) struct FrameSelectionTransition<'a> {
    pub(super) old_cols: u16,
    pub(super) old_rows: u16,
    pub(super) old_alt: bool,
    pub(super) old_history_base: u64,
    pub(super) old_history_size: u64,
    pub(super) old_viewport_top: u64,
    pub(super) new_cols: u16,
    pub(super) new_rows: u16,
    pub(super) new_alt: bool,
    pub(super) new_history_base: u64,
    pub(super) new_display_offset: u64,
    pub(super) new_viewport_top: u64,
    pub(super) pointer_cell: Option<CellPos>,
    pub(super) is_snapshot: bool,
    pub(super) lines: &'a [TermRow],
    pub(super) changed_rows: &'a [u16],
}

pub(super) fn reconcile_selection_after_frame(
    selection: &mut Option<SelectionState>,
    cache: &mut SelectionCache,
    transition: &FrameSelectionTransition<'_>,
) {
    let alt_changed = transition.old_alt != transition.new_alt;
    if alt_changed {
        *selection = None;
        cache.clear();
        return;
    }

    let size_changed =
        transition.old_cols != transition.new_cols || transition.old_rows != transition.new_rows;
    if size_changed {
        cache.clear();
        if selection.is_some_and(|sel| sel.coords.is_scrollback()) {
            *selection = None;
        }
        return;
    }

    if transition.is_snapshot {
        cache.clear();
    }

    let history_trimmed =
        !transition.new_alt && transition.new_history_base > transition.old_history_base;
    if !transition.new_alt && !reconcile_history_base(selection, cache, transition.new_history_base)
    {
        return;
    }

    let Some(mut sel) = *selection else {
        return;
    };
    if !sel.coords.is_scrollback() {
        return;
    }

    let mut bounds_changed = false;
    if sel.dragging
        && let Some(pointer) = transition.pointer_cell
    {
        let clamped_pointer = CellPos {
            row: pointer.row.min(transition.new_rows.saturating_sub(1)),
            col: pointer.col.min(transition.new_cols.saturating_sub(1)),
        };
        if sel
            .coords
            .set_active(clamped_pointer, transition.new_viewport_top)
        {
            *selection = Some(sel);
            bounds_changed = true;
        }
    }

    let Some((start, end)) = sel.coords.ordered_scrollback() else {
        return;
    };

    cache.prune_to_range(start.row, end.row);

    let old_live_top = transition
        .old_history_base
        .saturating_add(transition.old_history_size);
    let evicted_live = !transition.is_snapshot
        && transition.new_display_offset > 0
        && end.row >= old_live_top
        && cache.evict_offscreen_from(
            old_live_top,
            transition.new_viewport_top,
            transition.new_rows,
        );

    let viewport_moved = transition.new_viewport_top != transition.old_viewport_top;
    if transition.is_snapshot || viewport_moved || bounds_changed {
        cache.merge_viewport_in_range(
            transition.new_viewport_top,
            transition.lines,
            start.row,
            end.row,
        );
    } else if !transition.changed_rows.is_empty() {
        cache.merge_changed_rows_in_range(
            transition.new_viewport_top,
            transition.lines,
            transition.changed_rows,
            start.row,
            end.row,
        );
    }

    if transition.is_snapshot || viewport_moved || bounds_changed || evicted_live || history_trimmed
    {
        cache.mark_needs_gap_scan();
    }
}

fn reconcile_history_base(
    selection: &mut Option<SelectionState>,
    cache: &mut SelectionCache,
    new_history_base: u64,
) -> bool {
    cache.evict_before(new_history_base);
    let Some(sel) = *selection else {
        return true;
    };
    let SelectionCoords::Scrollback { anchor, active } = sel.coords else {
        return true;
    };
    if anchor.row < new_history_base && active.row < new_history_base {
        *selection = None;
        cache.clear();
        return false;
    }
    let clamped_anchor = clamp_to_history_base(anchor, new_history_base);
    let clamped_active = clamp_to_history_base(active, new_history_base);
    if clamped_anchor != anchor || clamped_active != active {
        *selection = Some(SelectionState {
            coords: SelectionCoords::Scrollback {
                anchor: clamped_anchor,
                active: clamped_active,
            },
            dragging: sel.dragging,
            origin: sel.origin,
        });
    }
    true
}

const fn clamp_to_history_base(pos: BufferPos, history_base: u64) -> BufferPos {
    if pos.row < history_base {
        BufferPos {
            row: history_base,
            col: 0,
        }
    } else {
        pos
    }
}

pub(super) fn visible_selection_range(
    sel: SelectionState,
    viewport_top: u64,
    rows: u16,
    cols: u16,
) -> Option<(CellPos, CellPos)> {
    if rows == 0 || cols == 0 {
        return None;
    }
    let max_row = rows - 1;
    let max_col = cols - 1;
    match sel.coords {
        SelectionCoords::Viewport { .. } => {
            let (start, end) = sel.coords.ordered_viewport()?;
            Some((
                CellPos {
                    row: start.row.min(max_row),
                    col: start.col.min(max_col),
                },
                CellPos {
                    row: end.row.min(max_row),
                    col: end.col.min(max_col),
                },
            ))
        }
        SelectionCoords::Scrollback { .. } => {
            let (start, end) = sel.coords.ordered_scrollback()?;
            let viewport_bottom = viewport_top.saturating_add(u64::from(rows));
            if end.row < viewport_top || start.row >= viewport_bottom {
                return None;
            }
            let vis_start = if start.row < viewport_top {
                CellPos { row: 0, col: 0 }
            } else {
                let row = u16::try_from(start.row - viewport_top).ok()?;
                CellPos {
                    row,
                    col: start.col.min(max_col),
                }
            };
            let vis_end = if end.row >= viewport_bottom {
                CellPos {
                    row: max_row,
                    col: max_col,
                }
            } else {
                let row = u16::try_from(end.row - viewport_top).ok()?;
                CellPos {
                    row,
                    col: end.col.min(max_col),
                }
            };
            Some((vis_start, vis_end))
        }
    }
}

pub(super) fn paint_selection(
    ctx: &CanvasRenderingContext2d,
    sel: SelectionState,
    viewport_top: u64,
    rows: u16,
    cols: u16,
    cell_w: f64,
    dark: bool,
) {
    let Some((start, end)) = visible_selection_range(sel, viewport_top, rows, cols) else {
        return;
    };
    let max_col = cols.saturating_sub(1);
    let fill = if dark {
        "rgba(68, 138, 255, 0.34)"
    } else {
        "rgba(21, 101, 192, 0.22)"
    };
    ctx.set_fill_style_str(fill);
    for row_num in start.row..=end.row {
        let c0 = if row_num == start.row { start.col } else { 0 };
        let c1 = if row_num == end.row {
            end.col.min(max_col)
        } else {
            max_col
        };
        if c0 <= c1 {
            let x = f64::from(c0) * cell_w;
            let y = f64::from(row_num) * CELL_HEIGHT_PX;
            let w = f64::from(c1 - c0 + 1) * cell_w;
            ctx.fill_rect(x, y, w, CELL_HEIGHT_PX);
        }
    }
}
