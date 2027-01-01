// SPDX-License-Identifier: AGPL-3.0-only

mod paths;
mod scan;
#[cfg(test)]
mod tests;

use beamshift_contracts::{SPAN_WIDE, TermRow, TermSpan};

pub use paths::{extract_path_candidates, inspect_path_at};
use scan::next_explicit_url_span;
pub(crate) use scan::{
    DetectedLinkKind, detect_inline_code_link, scan_text_links, split_line_col_suffix,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSegment {
    pub row: u16,
    pub col_start: u16,
    pub col_end: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTarget {
    ExternalUrl(String),
    LocalFile {
        path: String,
        fragment: Option<String>,
    },
}

impl LinkTarget {
    #[must_use]
    pub fn parse_uri(raw: &str) -> Option<Self> {
        if raw.chars().any(char::is_control) {
            return None;
        }
        if is_safe_http_url(raw) {
            return Some(Self::ExternalUrl(raw.to_owned()));
        }
        parse_file_uri(raw)
    }

    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::ExternalUrl(url) => url.clone(),
            Self::LocalFile { path, fragment } => match fragment {
                Some(frag) => format!("{path}#{frag}"),
                None => path.clone(),
            },
        }
    }

    #[must_use]
    pub fn browser_open_url(&self, tab_id: Option<&str>) -> String {
        match self {
            Self::ExternalUrl(url) => url.clone(),
            Self::LocalFile { path, fragment } => {
                let encoded = js_sys::encode_uri_component(path)
                    .as_string()
                    .unwrap_or_else(|| path.clone());
                let tab_suffix = tab_id
                    .filter(|id| !id.is_empty())
                    .map(|id| {
                        let enc_tab = js_sys::encode_uri_component(id)
                            .as_string()
                            .unwrap_or_else(|| id.to_owned());
                        format!("&tab={enc_tab}")
                    })
                    .unwrap_or_default();
                match fragment {
                    Some(frag) => format!("/api/files/open?path={encoded}{tab_suffix}#{frag}"),
                    None => format!("/api/files/open?path={encoded}{tab_suffix}"),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStyle {
    Explicit,
    PlainPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkHit {
    pub target: LinkTarget,
    pub segments: Vec<LinkSegment>,
    pub style: LinkStyle,
}

#[must_use]
pub fn find_link_at(
    lines: &[TermRow],
    cols: u16,
    alt_screen: bool,
    row: u16,
    col: u16,
) -> Option<LinkHit> {
    if cols == 0 || usize::from(row) >= lines.len() {
        return None;
    }
    if let Some(hit) = find_osc8_link_at(lines, cols, row, col) {
        return Some(hit);
    }
    if let Some(hit) = find_plain_url_at(lines, cols, row, col) {
        return Some(hit);
    }
    paths::find_softwrap_url_at(lines, cols, alt_screen, row, col)
}

#[derive(Clone, Copy)]
pub(super) struct GridCell {
    pub(super) ch: char,
    pub(super) has_osc8: bool,
}

pub(super) fn build_row_cells(line: &TermRow, width: usize) -> Vec<GridCell> {
    let mut row = vec![
        GridCell {
            ch: ' ',
            has_osc8: false,
        };
        width
    ];
    for span in &line.spans {
        let mut cursor_col = usize::from(span.col);
        let is_wide = (span.flags & SPAN_WIDE) != 0;
        let has_osc8 = span.link.is_some();
        for ch in span.text.chars() {
            if cursor_col < width {
                row[cursor_col] = GridCell { ch, has_osc8 };
            }
            if is_wide {
                if cursor_col + 1 < width {
                    row[cursor_col + 1] = GridCell { ch: '\0', has_osc8 };
                }
                cursor_col += 2;
            } else {
                cursor_col += 1;
            }
        }
    }
    row
}

pub(crate) fn is_safe_http_url(raw: &str) -> bool {
    if raw.chars().any(char::is_control) {
        return false;
    }
    let rest = if let Some(after) = strip_prefix_ignore_ascii_case(raw, "https://") {
        after
    } else if let Some(after) = strip_prefix_ignore_ascii_case(raw, "http://") {
        after
    } else {
        return false;
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..host_end];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, right)| right);
    !host.is_empty() && !host.starts_with(':')
}

fn parse_file_uri(raw: &str) -> Option<LinkTarget> {
    let after_scheme = strip_prefix_ignore_ascii_case(raw, "file://")?;
    let (without_frag, fragment) = match after_scheme.split_once('#') {
        Some((left, frag)) if !frag.is_empty() => (left, Some(frag.to_owned())),
        Some((left, _)) => (left, None),
        None => (after_scheme, None),
    };
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(left, _)| left);

    let raw_path = if without_query.starts_with('/') {
        without_query
    } else if let Some(rest) = strip_prefix_ignore_ascii_case(without_query, "localhost")
        && rest.starts_with('/')
    {
        rest
    } else {
        return None;
    };

    let (encoded_path, fragment) = match fragment {
        Some(frag) => (raw_path, Some(frag)),
        None => match split_line_col_suffix(raw_path) {
            Some((base, frag)) => (base, Some(frag)),
            None => (raw_path, None),
        },
    };

    let decoded = percent_decode_utf8(encoded_path)?;
    if !decoded.starts_with('/') || decoded.len() < 2 || decoded.chars().any(char::is_control) {
        return None;
    }
    Some(LinkTarget::LocalFile {
        path: decoded,
        fragment,
    })
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_value(*bytes.get(idx + 1)?)?;
            let lo = hex_value(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn find_osc8_link_at(lines: &[TermRow], cols: u16, row: u16, col: u16) -> Option<LinkHit> {
    let target_row = lines.get(usize::from(row))?;
    let target_uri = target_row.spans.iter().find_map(|span| {
        let end = span_end_col(span);
        if col >= span.col && col < end {
            span.link.as_deref()
        } else {
            None
        }
    })?;
    let target = LinkTarget::parse_uri(target_uri)?;

    let (start_row, end_row) = logical_line_bounds(lines, usize::from(row));
    let mut active_segments: Vec<LinkSegment> = Vec::new();
    let mut active_contains_target = false;
    let mut prev_end: Option<(usize, u16)> = None;

    for (row_idx, line) in lines.iter().enumerate().take(end_row + 1).skip(start_row) {
        let row_u16 = u16::try_from(row_idx).ok()?;
        for span in &line.spans {
            if span.link.as_deref() != Some(target_uri) {
                continue;
            }
            let span_end = span_end_col(span);
            if span_end <= span.col {
                continue;
            }
            let contiguous = prev_end.is_some_and(|(pr, pc)| {
                (pr == row_idx && pc == span.col)
                    || (pr + 1 == row_idx && pc >= cols && span.col == 0)
            });
            if !contiguous {
                if active_contains_target {
                    return Some(LinkHit {
                        target,
                        segments: active_segments,
                        style: LinkStyle::Explicit,
                    });
                }
                active_segments.clear();
            }
            let col_end = span_end.saturating_sub(1);
            if let Some(last) = active_segments.last_mut()
                && last.row == row_u16
                && last.col_end.saturating_add(1) == span.col
            {
                last.col_end = col_end;
            } else {
                active_segments.push(LinkSegment {
                    row: row_u16,
                    col_start: span.col,
                    col_end,
                });
            }
            if row_u16 == row && col >= span.col && col <= col_end {
                active_contains_target = true;
            }
            prev_end = Some((row_idx, span_end));
        }
    }

    if active_contains_target && !active_segments.is_empty() {
        Some(LinkHit {
            target,
            segments: active_segments,
            style: LinkStyle::Explicit,
        })
    } else {
        None
    }
}

fn find_plain_url_at(lines: &[TermRow], cols: u16, row: u16, col: u16) -> Option<LinkHit> {
    let (start_row, end_row) = logical_line_bounds(lines, usize::from(row));
    let width = usize::from(cols);
    let mut cells: Vec<(char, u16, u16)> = Vec::with_capacity((end_row - start_row + 1) * width);

    for (row_idx, line) in lines.iter().enumerate().take(end_row + 1).skip(start_row) {
        let row_u16 = u16::try_from(row_idx).ok()?;
        let row_cells = build_row_cells(line, width);
        for (c, cell) in row_cells.iter().enumerate() {
            let col_u16 = u16::try_from(c).ok()?;
            cells.push((cell.ch, row_u16, col_u16));
        }
    }

    let target_idx = (usize::from(row) - start_row)
        .checked_mul(width)?
        .checked_add(usize::from(col))?;
    if target_idx >= cells.len() {
        return None;
    }

    find_explicit_url_hit_in_cells(&cells, target_idx)
}

pub(super) fn find_explicit_url_hit_in_cells(
    cells: &[(char, u16, u16)],
    target_idx: usize,
) -> Option<LinkHit> {
    let mut pos = 0;
    while let Some((start, end, target)) = next_explicit_url_span(cells, pos) {
        if target_idx >= start && target_idx < end {
            let segments = build_segments(&cells[start..end]);
            if !segments.is_empty() {
                return Some(LinkHit {
                    target,
                    segments,
                    style: LinkStyle::Explicit,
                });
            }
        }
        pos = end.max(start + 1);
    }
    None
}

pub(super) fn collect_explicit_url_ranges(cells: &[(char, u16, u16)]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut pos = 0;
    while let Some((start, end, _)) = next_explicit_url_span(cells, pos) {
        ranges.push((start, end));
        pos = end.max(start + 1);
    }
    ranges
}

pub(super) fn mask_explicit_url_cells(cells: &mut [(char, u16, u16)]) {
    let mut pos = 0;
    while let Some((start, end, _)) = next_explicit_url_span(cells, pos) {
        for cell in &mut cells[start..end] {
            cell.0 = ' ';
        }
        pos = end.max(start + 1);
    }
}

pub(super) fn logical_line_bounds(lines: &[TermRow], row_idx: usize) -> (usize, usize) {
    let mut start = row_idx;
    while start > 0 && lines.get(start - 1).is_some_and(|line| line.wrapped) {
        start -= 1;
    }
    let mut end = row_idx;
    while end + 1 < lines.len() && lines.get(end).is_some_and(|line| line.wrapped) {
        end += 1;
    }
    (start, end)
}

pub(crate) fn span_end_col(span: &TermSpan) -> u16 {
    let char_count = u16::try_from(span.text.chars().count()).unwrap_or(u16::MAX);
    let cells = if (span.flags & SPAN_WIDE) != 0 {
        char_count.saturating_mul(2)
    } else {
        char_count
    };
    span.col.saturating_add(cells)
}

pub(crate) fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn build_segments(slice: &[(char, u16, u16)]) -> Vec<LinkSegment> {
    let mut segments: Vec<LinkSegment> = Vec::new();
    for &(_, row, col) in slice {
        if let Some(last) = segments.last_mut()
            && last.row == row
            && last.col_end.saturating_add(1) == col
        {
            last.col_end = col;
        } else {
            segments.push(LinkSegment {
                row,
                col_start: col,
                col_end: col,
            });
        }
    }
    segments
}
