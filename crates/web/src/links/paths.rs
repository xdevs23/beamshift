// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{MAX_CHECK_PATH_BYTES, TermRow};

use super::{
    GridCell, LinkHit, LinkSegment, LinkStyle, LinkTarget, build_row_cells, build_segments,
    collect_explicit_url_ranges, find_explicit_url_hit_in_cells, is_url_body_char,
    logical_line_bounds, mask_explicit_url_cells,
};

const MIN_ALT_WRAP_SPAN: usize = 20;
const MAX_STITCHED_PATH_CELLS: usize = MAX_CHECK_PATH_BYTES + 64;

#[derive(Debug, Default)]
pub struct PathCellInspection {
    pub hit: Option<LinkHit>,
    pub uncached_candidates: Vec<String>,
}

struct PathSpanCandidate {
    check_path: String,
    fragment: Option<String>,
    segments: Vec<LinkSegment>,
    cell_count: usize,
}

struct LazyGrid<'a> {
    lines: &'a [TermRow],
    width: usize,
    rows: Vec<Option<Vec<GridCell>>>,
}

impl<'a> LazyGrid<'a> {
    fn new(lines: &'a [TermRow], cols: u16) -> Self {
        Self {
            lines,
            width: usize::from(cols),
            rows: vec![None; lines.len()],
        }
    }

    fn row(&mut self, row_idx: usize) -> Option<&[GridCell]> {
        let line = self.lines.get(row_idx)?;
        let width = self.width;
        let slot = self.rows.get_mut(row_idx)?;
        Some(slot.get_or_insert_with(|| build_row_cells(line, width)))
    }

    fn block_bounds_for_row(&mut self, row_idx: usize, alt_screen: bool) -> (usize, usize) {
        let (mut start, mut end) = logical_line_bounds(self.lines, row_idx);
        while start > 0 && self.rows_softwrap_connected(start - 1, alt_screen) {
            let (prev_start, _) = logical_line_bounds(self.lines, start - 1);
            start = prev_start;
        }
        while end + 1 < self.lines.len() && self.rows_softwrap_connected(end, alt_screen) {
            let (_, next_end) = logical_line_bounds(self.lines, end + 1);
            end = next_end;
        }
        (start, end)
    }

    fn rows_softwrap_connected(&mut self, r: usize, alt_screen: bool) -> bool {
        if self.lines.get(r).is_some_and(|line| line.wrapped) {
            return true;
        }
        if r + 1 >= self.lines.len() {
            return false;
        }
        let Some(panes) = self.row(r).map(row_panes) else {
            return false;
        };
        for (p_start, p_end) in panes {
            let Some(content_end) = self
                .row(r)
                .and_then(|row| pane_content_end(row, p_start, p_end))
            else {
                continue;
            };
            let Some(last_cell) = self
                .row(r)
                .and_then(|row| row.get(content_end - 1))
                .copied()
            else {
                continue;
            };
            if last_cell.has_osc8 || !is_softwrap_char(last_cell.ch) {
                continue;
            }
            if !self.is_at_right_wrap_boundary(r, p_start, p_end, content_end, alt_screen) {
                continue;
            }
            let width = self.width;
            let has_continuation = self
                .row(r + 1)
                .and_then(|next_row| continuation_start(next_row, p_start, p_end, width))
                .is_some();
            if has_continuation {
                return true;
            }
        }
        false
    }

    fn is_at_right_wrap_boundary(
        &mut self,
        row_idx: usize,
        p_start: usize,
        p_end: usize,
        content_end: usize,
        alt_screen: bool,
    ) -> bool {
        if p_end.saturating_sub(content_end) <= 2 {
            return true;
        }
        if !alt_screen || content_end.saturating_sub(p_start) < MIN_ALT_WRAP_SPAN {
            return false;
        }
        let width = self.width;
        let lo = row_idx.saturating_sub(4);
        let hi = (row_idx + 4).min(self.lines.len().saturating_sub(1));
        let mut local_max_end = content_end;
        for idx in lo..=hi {
            let Some(row) = self.row(idx) else {
                continue;
            };
            if !row_matches_pane_borders(row, p_start, p_end, width) {
                continue;
            }
            if let Some(end) = pane_content_end(row, p_start, p_end)
                && end > local_max_end
            {
                local_max_end = end;
            }
        }
        content_end + 4 >= local_max_end
    }
}

#[must_use]
pub fn extract_path_candidates(lines: &[TermRow], cols: u16, alt_screen: bool) -> Vec<String> {
    if cols == 0 || lines.is_empty() {
        return Vec::new();
    }
    let mut grid = LazyGrid::new(lines, cols);
    let mut candidates = Vec::new();
    collect_candidates_in_range(&mut grid, 0, lines.len() - 1, alt_screen, &mut candidates);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for candidate in candidates {
        if seen.insert(candidate.check_path.clone()) {
            out.push(candidate.check_path);
        }
    }
    out
}

#[must_use]
pub fn inspect_path_at(
    lines: &[TermRow],
    cols: u16,
    alt_screen: bool,
    row: u16,
    col: u16,
    resolved: &HashMap<String, String>,
) -> PathCellInspection {
    let row_idx = usize::from(row);
    if cols == 0 || row_idx >= lines.len() {
        return PathCellInspection::default();
    }
    let mut grid = LazyGrid::new(lines, cols);
    let (start_row, end_row) = grid.block_bounds_for_row(row_idx, alt_screen);
    let mut candidates = Vec::new();
    collect_candidates_in_range(&mut grid, start_row, end_row, alt_screen, &mut candidates);

    let mut best: Option<(usize, LinkHit)> = None;
    let mut seen_uncached = HashSet::new();
    let mut uncached_candidates = Vec::new();
    for candidate in candidates {
        if !segments_contain(&candidate.segments, row, col) {
            continue;
        }
        if let Some(abs_path) = resolved.get(&candidate.check_path) {
            let replace = best
                .as_ref()
                .is_none_or(|(best_cells, _)| candidate.cell_count > *best_cells);
            if replace {
                best = Some((
                    candidate.cell_count,
                    LinkHit {
                        target: LinkTarget::LocalFile {
                            path: abs_path.clone(),
                            fragment: candidate.fragment,
                        },
                        segments: candidate.segments,
                        style: LinkStyle::PlainPath,
                    },
                ));
            }
        } else if seen_uncached.insert(candidate.check_path.clone()) {
            uncached_candidates.push(candidate.check_path);
        }
    }

    PathCellInspection {
        hit: best.map(|(_, hit)| hit),
        uncached_candidates,
    }
}

pub(super) fn find_softwrap_url_at(
    lines: &[TermRow],
    cols: u16,
    alt_screen: bool,
    row: u16,
    col: u16,
) -> Option<LinkHit> {
    let row_idx = usize::from(row);
    if cols == 0 || row_idx >= lines.len() {
        return None;
    }
    let mut grid = LazyGrid::new(lines, cols);
    let (start_row, end_row) = grid.block_bounds_for_row(row_idx, alt_screen);
    let mut best: Option<(usize, LinkHit)> = None;

    for r in start_row..end_row {
        if grid.lines.get(r).is_some_and(|line| line.wrapped) {
            continue;
        }
        let Ok(row_u16) = u16::try_from(r) else {
            break;
        };
        let Some(panes) = grid.row(r).map(row_panes) else {
            continue;
        };
        for (p_start, p_end) in panes {
            let Some(stitched) =
                stitch_softwrap_chain(&mut grid, r, row_u16, end_row, p_start, p_end, alt_screen)
            else {
                continue;
            };
            let Some(target_idx) = stitched
                .iter()
                .position(|&(_, cell_r, cell_c)| cell_r == row && cell_c == col)
            else {
                continue;
            };
            if let Some(hit) = find_explicit_url_hit_in_cells(&stitched, target_idx) {
                let len = hit.segments.len();
                let replace = best.as_ref().is_none_or(|(best_segs, _)| len > *best_segs);
                if replace {
                    best = Some((len, hit));
                }
            }
        }
    }

    best.map(|(_, hit)| hit)
}

fn stitch_softwrap_chain(
    grid: &mut LazyGrid<'_>,
    r: usize,
    row_u16: u16,
    end_row: usize,
    p_start: usize,
    p_end: usize,
    alt_screen: bool,
) -> Option<Vec<(char, u16, u16)>> {
    let (tok_start, content_end) = {
        let row = grid.row(r)?;
        let content_end = pane_content_end(row, p_start, p_end)?;
        let last_cell = *row.get(content_end - 1)?;
        if last_cell.has_osc8 || !is_softwrap_char(last_cell.ch) {
            return None;
        }
        (
            trailing_softwrap_start(row, p_start, content_end),
            content_end,
        )
    };
    if tok_start >= content_end
        || !grid.is_at_right_wrap_boundary(r, p_start, p_end, content_end, alt_screen)
    {
        return None;
    }

    let mut stitched = Vec::with_capacity(content_end - tok_start + 64);
    append_row_slice(grid.row(r)?, row_u16, tok_start, content_end, &mut stitched);

    let width = grid.width;
    let mut next_r = r + 1;
    let mut extended = false;
    while next_r <= end_row {
        let Ok(next_row_u16) = u16::try_from(next_r) else {
            break;
        };
        let (cont_start, cont_end, next_content_end) = {
            let Some(next_row) = grid.row(next_r) else {
                break;
            };
            let Some(cont_start) = continuation_start(next_row, p_start, p_end, width) else {
                break;
            };
            let cont_end = leading_softwrap_end(next_row, cont_start, p_end);
            if cont_end <= cont_start {
                break;
            }
            (
                cont_start,
                cont_end,
                pane_content_end(next_row, p_start, p_end),
            )
        };
        if let Some(next_row) = grid.row(next_r) {
            append_row_slice(next_row, next_row_u16, cont_start, cont_end, &mut stitched);
            extended = true;
        }
        let reaches_right = next_content_end == Some(cont_end)
            && !grid.lines.get(next_r).is_some_and(|line| line.wrapped)
            && grid.is_at_right_wrap_boundary(next_r, p_start, p_end, cont_end, alt_screen);
        if !reaches_right || stitched.len() > MAX_STITCHED_PATH_CELLS {
            break;
        }
        next_r += 1;
    }

    extended.then_some(stitched)
}

fn segments_contain(segments: &[LinkSegment], row: u16, col: u16) -> bool {
    segments
        .iter()
        .any(|seg| seg.row == row && col >= seg.col_start && col <= seg.col_end)
}

fn collect_candidates_in_range(
    grid: &mut LazyGrid<'_>,
    start_row: usize,
    end_row: usize,
    alt_screen: bool,
    out: &mut Vec<PathSpanCandidate>,
) {
    let mut excluded_cells: HashSet<(u16, u16)> = HashSet::new();
    collect_softwrap_candidates(
        grid,
        start_row,
        end_row,
        alt_screen,
        &mut excluded_cells,
        out,
    );
    collect_logical_line_candidates(grid, start_row, end_row, &excluded_cells, out);
}

fn collect_logical_line_candidates(
    grid: &mut LazyGrid<'_>,
    start_row: usize,
    end_row: usize,
    excluded_cells: &HashSet<(u16, u16)>,
    out: &mut Vec<PathSpanCandidate>,
) {
    let mut row_idx = start_row;
    while row_idx <= end_row {
        let log_start = row_idx;
        let mut log_end = row_idx;
        while log_end < end_row && grid.lines.get(log_end).is_some_and(|line| line.wrapped) {
            log_end += 1;
        }
        let mut cells = Vec::with_capacity((log_end - log_start + 1) * grid.width);
        for r in log_start..=log_end {
            let Ok(row_u16) = u16::try_from(r) else {
                break;
            };
            let Some(row_cells) = grid.row(r) else {
                continue;
            };
            for (c, cell) in row_cells.iter().enumerate() {
                let Ok(col_u16) = u16::try_from(c) else {
                    break;
                };
                let ch = if cell.has_osc8 || excluded_cells.contains(&(row_u16, col_u16)) {
                    ' '
                } else {
                    cell.ch
                };
                cells.push((ch, row_u16, col_u16));
            }
        }
        mask_explicit_url_cells(&mut cells);
        collect_tokens_from_cells(&cells, false, out);
        row_idx = log_end + 1;
    }
}

fn collect_softwrap_candidates(
    grid: &mut LazyGrid<'_>,
    start_row: usize,
    end_row: usize,
    alt_screen: bool,
    excluded_cells: &mut HashSet<(u16, u16)>,
    out: &mut Vec<PathSpanCandidate>,
) {
    let width = grid.width;
    if width == 0 || start_row >= end_row {
        return;
    }

    for r in start_row..end_row {
        if grid.lines.get(r).is_some_and(|line| line.wrapped) {
            continue;
        }
        let Ok(row_u16) = u16::try_from(r) else {
            break;
        };
        let Some(panes) = grid.row(r).map(row_panes) else {
            continue;
        };
        for (p_start, p_end) in panes {
            let Some((tok_start, content_end)) = grid.row(r).and_then(|row| {
                let content_end = pane_content_end(row, p_start, p_end)?;
                let last_col_u16 = u16::try_from(content_end - 1).ok()?;
                if excluded_cells.contains(&(row_u16, last_col_u16)) {
                    return None;
                }
                let last_cell = *row.get(content_end - 1)?;
                if last_cell.has_osc8 || !is_softwrap_char(last_cell.ch) {
                    return None;
                }
                let tok_start = trailing_softwrap_start(row, p_start, content_end);
                (tok_start < content_end).then_some((tok_start, content_end))
            }) else {
                continue;
            };
            if !grid.is_at_right_wrap_boundary(r, p_start, p_end, content_end, alt_screen) {
                continue;
            }

            let mut stitched = Vec::with_capacity(content_end - tok_start + 64);
            if let Some(row) = grid.row(r) {
                append_row_slice(row, row_u16, tok_start, content_end, &mut stitched);
            }

            let mut next_r = r + 1;
            while next_r <= end_row {
                let Ok(next_row_u16) = u16::try_from(next_r) else {
                    break;
                };
                let (cont_start, cont_end, next_content_end) = {
                    let Some(next_row) = grid.row(next_r) else {
                        break;
                    };
                    let Some(cont_start) = continuation_start(next_row, p_start, p_end, width)
                    else {
                        break;
                    };
                    let cont_end = leading_softwrap_end(next_row, cont_start, p_end);
                    if cont_end <= cont_start {
                        break;
                    }
                    (
                        cont_start,
                        cont_end,
                        pane_content_end(next_row, p_start, p_end),
                    )
                };
                if let Some(next_row) = grid.row(next_r) {
                    append_row_slice(next_row, next_row_u16, cont_start, cont_end, &mut stitched);
                }
                process_softwrap_step(&stitched, excluded_cells, out);

                let reaches_right = next_content_end == Some(cont_end)
                    && !grid.lines.get(next_r).is_some_and(|line| line.wrapped)
                    && grid.is_at_right_wrap_boundary(next_r, p_start, p_end, cont_end, alt_screen);
                if !reaches_right || stitched.len() > MAX_STITCHED_PATH_CELLS {
                    break;
                }
                next_r += 1;
            }
        }
    }
}

fn process_softwrap_step(
    stitched: &[(char, u16, u16)],
    excluded_cells: &mut HashSet<(u16, u16)>,
    out: &mut Vec<PathSpanCandidate>,
) {
    let url_ranges = collect_explicit_url_ranges(stitched);
    if url_ranges.is_empty() {
        collect_softwrap_tokens(stitched, excluded_cells, out);
    } else {
        let mut masked = stitched.to_vec();
        for (start, end) in url_ranges {
            excluded_cells.extend(stitched[start..end].iter().map(|&(_, r, c)| (r, c)));
            for cell in &mut masked[start..end] {
                cell.0 = ' ';
            }
        }
        collect_softwrap_tokens(&masked, excluded_cells, out);
    }
}

fn collect_softwrap_tokens(
    cells: &[(char, u16, u16)],
    excluded_cells: &mut HashSet<(u16, u16)>,
    out: &mut Vec<PathSpanCandidate>,
) {
    let mut pos = 0;
    while pos < cells.len() {
        while pos < cells.len() && is_hard_delimiter(cells[pos].0) {
            pos += 1;
        }
        let start = pos;
        while pos < cells.len() && !is_hard_delimiter(cells[pos].0) {
            pos += 1;
        }
        if pos <= start {
            continue;
        }
        let token = &cells[start..pos];
        if contains_scheme_separator(token) {
            let spans_multiple_rows = token
                .first()
                .zip(token.last())
                .is_some_and(|(first, last)| first.1 != last.1);
            if spans_multiple_rows {
                excluded_cells.extend(token.iter().map(|&(_, r, c)| (r, c)));
            }
        } else {
            extract_candidates_from_token(token, true, out);
        }
    }
}

fn append_row_slice(
    row: &[GridCell],
    row_u16: u16,
    start: usize,
    end: usize,
    out: &mut Vec<(char, u16, u16)>,
) {
    for (c, cell) in row.iter().enumerate().take(end).skip(start) {
        let Ok(col_u16) = u16::try_from(c) else {
            break;
        };
        out.push((cell.ch, row_u16, col_u16));
    }
}

fn row_panes(row: &[GridCell]) -> Vec<(usize, usize)> {
    let mut panes = Vec::new();
    let mut start = 0;
    for (idx, cell) in row.iter().enumerate() {
        if is_box_border_char(cell.ch) {
            if idx > start {
                panes.push((start, idx));
            }
            start = idx + 1;
        }
    }
    if start < row.len() {
        panes.push((start, row.len()));
    }
    panes
}

fn pane_content_end(row: &[GridCell], p_start: usize, p_end: usize) -> Option<usize> {
    let mut end = p_end;
    while end > p_start && row[end - 1].ch.is_whitespace() {
        end -= 1;
    }
    (end > p_start).then_some(end)
}

fn row_matches_pane_borders(row: &[GridCell], p_start: usize, p_end: usize, width: usize) -> bool {
    let left_ok = p_start == 0
        || is_box_border_char(row[p_start - 1].ch)
        || row[..p_start]
            .iter()
            .all(|cell| cell.ch.is_whitespace() || is_box_border_char(cell.ch));
    let right_ok = p_end >= width || is_box_border_char(row[p_end].ch);
    left_ok && right_ok
}

fn continuation_start(
    row: &[GridCell],
    p_start: usize,
    p_end: usize,
    width: usize,
) -> Option<usize> {
    if !row_matches_pane_borders(row, p_start, p_end, width) {
        return None;
    }
    let scan_start = if p_start > 0 && is_box_border_char(row[p_start - 1].ch) {
        p_start
    } else {
        0
    };
    let mut col = scan_start;
    while col < p_end && (row[col].ch.is_whitespace() || is_box_border_char(row[col].ch)) {
        col += 1;
    }
    if col >= p_end {
        return None;
    }
    let cell = row[col];
    if cell.has_osc8 || !is_softwrap_char(cell.ch) {
        return None;
    }
    Some(col)
}

fn trailing_softwrap_start(row: &[GridCell], p_start: usize, content_end: usize) -> usize {
    let mut idx = content_end;
    while idx > p_start {
        let cell = row[idx - 1];
        if cell.has_osc8 || !is_softwrap_char(cell.ch) {
            break;
        }
        idx -= 1;
    }
    idx
}

fn leading_softwrap_end(row: &[GridCell], start: usize, p_end: usize) -> usize {
    let mut idx = start;
    while idx < p_end {
        let cell = row[idx];
        if cell.has_osc8 || !is_softwrap_char(cell.ch) {
            break;
        }
        idx += 1;
    }
    idx
}

fn collect_tokens_from_cells(
    cells: &[(char, u16, u16)],
    require_multi_row: bool,
    out: &mut Vec<PathSpanCandidate>,
) {
    let mut pos = 0;
    while pos < cells.len() {
        while pos < cells.len() && is_hard_delimiter(cells[pos].0) {
            pos += 1;
        }
        let start = pos;
        while pos < cells.len() && !is_hard_delimiter(cells[pos].0) {
            pos += 1;
        }
        if pos > start && !contains_scheme_separator(&cells[start..pos]) {
            extract_candidates_from_token(&cells[start..pos], require_multi_row, out);
        }
    }
}

fn extract_candidates_from_token(
    token: &[(char, u16, u16)],
    require_multi_row: bool,
    out: &mut Vec<PathSpanCandidate>,
) {
    let mut idx = 0;
    while idx < token.len() {
        while idx < token.len() && matches!(token[idx].0, ':' | '#') {
            idx += 1;
        }
        if idx >= token.len() {
            break;
        }
        let start = idx;
        while idx < token.len() && !matches!(token[idx].0, ':' | '#') {
            idx += 1;
        }
        let raw_path_end = idx;
        let (path_end, full_end, fragment, next_idx) = if idx < token.len() && token[idx].0 == '#' {
            if let Some((frag_end, frag)) = parse_line_fragment(token, idx) {
                (raw_path_end, frag_end, Some(frag), frag_end)
            } else {
                let trimmed = trim_trailing_punct(token, start, raw_path_end);
                (trimmed, trimmed, None, idx + 1)
            }
        } else if idx < token.len() && token[idx].0 == ':' {
            if let Some(suffix_end) = parse_line_col_suffix(token, idx) {
                (raw_path_end, suffix_end, None, suffix_end)
            } else {
                let trimmed = trim_trailing_punct(token, start, raw_path_end);
                (trimmed, trimmed, None, idx + 1)
            }
        } else {
            let trimmed = trim_trailing_punct(token, start, raw_path_end);
            (trimmed, trimmed, None, raw_path_end)
        };

        if path_end > start {
            let check_path = cells_to_string(&token[start..path_end]);
            if is_path_candidate(&check_path) {
                let segments = build_segments(&token[start..full_end]);
                let row_count_ok = !require_multi_row || segments.len() >= 2;
                if !segments.is_empty() && row_count_ok {
                    out.push(PathSpanCandidate {
                        check_path,
                        fragment,
                        segments,
                        cell_count: full_end - start,
                    });
                }
            }
        }

        idx = next_idx.max(idx + 1);
    }
}

fn parse_line_col_suffix(token: &[(char, u16, u16)], colon_idx: usize) -> Option<usize> {
    let first_end = scan_ascii_digits(token, colon_idx + 1)?;
    let end = if first_end < token.len() && token[first_end].0 == ':' {
        scan_ascii_digits(token, first_end + 1).unwrap_or(first_end)
    } else {
        first_end
    };
    if end < token.len() && !matches!(token[end].0, ':' | '.' | '!') {
        return None;
    }
    Some(end)
}

fn parse_line_fragment(token: &[(char, u16, u16)], hash_idx: usize) -> Option<(usize, String)> {
    let l_idx = hash_idx + 1;
    if l_idx >= token.len() || token[l_idx].0 != 'L' {
        return None;
    }
    let first_end = scan_ascii_digits(token, l_idx + 1)?;
    let mut end = first_end;
    if end + 1 < token.len()
        && token[end].0 == '-'
        && token[end + 1].0 == 'L'
        && let Some(second_end) = scan_ascii_digits(token, end + 2)
    {
        end = second_end;
    }
    if end < token.len() && !matches!(token[end].0, '.' | '!') {
        return None;
    }
    let fragment = cells_to_string(&token[l_idx..end]);
    Some((end, fragment))
}

fn scan_ascii_digits(token: &[(char, u16, u16)], start: usize) -> Option<usize> {
    let mut idx = start;
    while idx < token.len() && token[idx].0.is_ascii_digit() {
        idx += 1;
    }
    (idx > start).then_some(idx)
}

fn trim_trailing_punct(token: &[(char, u16, u16)], start: usize, mut end: usize) -> usize {
    while end > start && matches!(token[end - 1].0, '.' | '!') {
        end -= 1;
    }
    end
}

fn cells_to_string(slice: &[(char, u16, u16)]) -> String {
    slice
        .iter()
        .map(|(ch, _, _)| *ch)
        .filter(|ch| *ch != '\0')
        .collect()
}

fn contains_scheme_separator(slice: &[(char, u16, u16)]) -> bool {
    slice
        .windows(3)
        .any(|win| win[0].0 == ':' && win[1].0 == '/' && win[2].0 == '/')
}

fn is_path_candidate(path: &str) -> bool {
    if path.len() < 2
        || path.len() > MAX_CHECK_PATH_BYTES
        || path.ends_with('/')
        || path.contains("//")
        || path.chars().any(char::is_control)
    {
        return false;
    }
    if let Some(rest) = path.strip_prefix('/') {
        return !rest.is_empty() && !matches!(rest, "." | "..");
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return !rest.is_empty() && !matches!(rest, "." | "..");
    }
    if let Some(rest) = path.strip_prefix("./").or_else(|| path.strip_prefix("../")) {
        return !rest.is_empty() && !matches!(rest, "." | "..");
    }
    let Some((first, tail)) = path.split_once('/') else {
        return false;
    };
    if first.is_empty() || tail.is_empty() {
        return false;
    }
    let last = path.rsplit('/').next().unwrap_or("");
    if last.is_empty() || matches!(last, "." | "..") {
        return false;
    }
    let all_numeric_segments = path
        .split('/')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()));
    !all_numeric_segments
}

const fn is_box_border_char(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}')
}

fn is_softwrap_char(ch: char) -> bool {
    is_url_body_char(ch) && !is_box_border_char(ch)
}

fn is_hard_delimiter(ch: char) -> bool {
    if ch == '\0' {
        return false;
    }
    ch.is_whitespace()
        || ch.is_control()
        || is_box_border_char(ch)
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '|'
                | '*'
                | '?'
                | ';'
                | ','
                | '='
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
        )
}
