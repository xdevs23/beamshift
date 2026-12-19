// SPDX-License-Identifier: AGPL-3.0-only

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use beamshift_contracts::{
    CursorShapeWire, MODE_ALT_SCREEN, MODE_ALT_SCROLL, MODE_APP_CURSOR, MODE_BRACKETED_PASTE,
    MODE_MOUSE_DRAG, MODE_MOUSE_MOTION, MODE_MOUSE_REPORTING, MODE_SGR_MOUSE, SPAN_BOLD, SPAN_DIM,
    SPAN_INVERSE, SPAN_ITALIC, SPAN_STRIKE, SPAN_UNDERLINE, SPAN_WIDE, TermColor, TermCursor,
    TermHistoryRow, TermModes, TermRow, TermServerMessage, TermSpan,
};
use beamshift_core::terminal::TerminalSize;

#[derive(Debug, Clone, Copy)]
pub struct GridDimensions {
    cols: usize,
    rows: usize,
}

impl GridDimensions {
    #[must_use]
    pub fn from_terminal_size(size: TerminalSize) -> Self {
        Self {
            cols: usize::from(size.cols()),
            rows: usize::from(size.rows()),
        }
    }
}

impl Dimensions for GridDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

const HISTORY_ENVELOPE_OVERHEAD_BYTES: usize = 256;
const HISTORY_ROW_OVERHEAD_BYTES: usize = 32;
const HISTORY_SPAN_OVERHEAD_BYTES: usize = 160;
const MAX_JSON_CHAR_EXPANSION: usize = 6;

pub struct GridFrame {
    pub cols: u16,
    pub rows: u16,
    pub display_offset: usize,
    pub history_size: usize,
    pub history_base: u64,
    pub cursor: TermCursor,
    pub modes: TermModes,
    pub lines: Vec<TermRow>,
}

impl GridFrame {
    pub fn into_snapshot(self, title: Option<String>) -> TermServerMessage {
        TermServerMessage::Snapshot {
            cols: self.cols,
            rows: self.rows,
            display_offset: self.display_offset,
            history_size: self.history_size,
            history_base: self.history_base,
            cursor: self.cursor,
            modes: self.modes,
            title,
            lines: self.lines,
        }
    }

    pub fn diff_update(&self, previous: &[TermRow], title: Option<String>) -> TermServerMessage {
        let mut rows_changed = Vec::new();
        for (index, row) in self.lines.iter().enumerate() {
            if previous.get(index) != Some(row) {
                rows_changed.push(row.clone());
            }
        }
        TermServerMessage::Update {
            cols: self.cols,
            rows: self.rows,
            display_offset: self.display_offset,
            history_size: self.history_size,
            history_base: self.history_base,
            cursor: self.cursor,
            modes: self.modes,
            title,
            rows_changed,
        }
    }
}

pub struct HistorySlice {
    pub start_line: u64,
    pub history_base: u64,
    pub history_size: usize,
    pub lines: Vec<TermHistoryRow>,
    pub has_more: bool,
}

pub fn capture_history_slice<T: EventListener>(
    term: &Term<T>,
    history_base: u64,
    start_line: u64,
    end_line: u64,
    max_payload_bytes: usize,
) -> Option<HistorySlice> {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return None;
    }
    let grid = term.grid();
    let history_size = grid.history_size();
    let history_size_u64 = u64::try_from(history_size).ok()?;
    let screen_lines_u64 = u64::try_from(term.screen_lines()).ok()?;
    let signed_history_len = i64::try_from(history_size).ok()?;
    let cols = u16::try_from(term.columns()).ok()?;

    let total_lines = history_size_u64.checked_add(screen_lines_u64)?;
    let buffer_end = history_base.saturating_add(total_lines);
    let effective_start = start_line.max(history_base);
    if total_lines == 0 || effective_start >= buffer_end || effective_start > end_line {
        return Some(HistorySlice {
            start_line: effective_start,
            history_base,
            history_size,
            lines: Vec::new(),
            has_more: false,
        });
    }

    let clamped_end = end_line.min(buffer_end - 1);
    let mut lines = Vec::new();
    let mut used_bytes = HISTORY_ENVELOPE_OVERHEAD_BYTES;
    let mut has_more = false;

    for abs_row in effective_start..=clamped_end {
        let offset_from_base = abs_row - history_base;
        let Ok(offset_i64) = i64::try_from(offset_from_base) else {
            break;
        };
        let Ok(line_i32) = i32::try_from(offset_i64 - signed_history_len) else {
            break;
        };
        let row = &grid[Line(line_i32)];
        let mut target_row = TermHistoryRow {
            wrapped: false,
            spans: Vec::new(),
        };
        for col in 0..cols {
            let cell = &row[Column(usize::from(col))];
            if cell.flags.contains(CellFlags::WRAPLINE) {
                target_row.wrapped = true;
            }
            push_cell_to_spans(&mut target_row.spans, col, cell);
        }
        let row_bytes = estimate_history_row_bytes(&target_row);
        if !lines.is_empty() && used_bytes.saturating_add(row_bytes) > max_payload_bytes {
            has_more = true;
            break;
        }
        used_bytes = used_bytes.saturating_add(row_bytes);
        lines.push(target_row);
    }

    Some(HistorySlice {
        start_line: effective_start,
        history_base,
        history_size,
        lines,
        has_more,
    })
}

fn estimate_history_row_bytes(row: &TermHistoryRow) -> usize {
    row.spans
        .iter()
        .fold(HISTORY_ROW_OVERHEAD_BYTES, |acc, span| {
            let text_bytes = span.text.len().saturating_mul(MAX_JSON_CHAR_EXPANSION);
            let link_bytes = span
                .link
                .as_deref()
                .map_or(0, |uri| uri.len().saturating_mul(MAX_JSON_CHAR_EXPANSION));
            acc.saturating_add(HISTORY_SPAN_OVERHEAD_BYTES)
                .saturating_add(text_bytes)
                .saturating_add(link_bytes)
        })
}

pub fn capture_frame<T: EventListener>(term: &Term<T>, history_base: u64) -> GridFrame {
    let cols = u16::try_from(term.columns()).unwrap_or(u16::MAX);
    let rows = u16::try_from(term.screen_lines()).unwrap_or(u16::MAX);
    let history_size = term.grid().history_size();

    let content = term.renderable_content();
    let display_offset = content.display_offset;
    let mode = content.mode;
    let modes = capture_modes(mode);
    let effective_history_base = if mode.contains(TermMode::ALT_SCREEN) {
        0
    } else {
        history_base
    };

    let raw_cursor = content.cursor;
    let offset_i32 = i32::try_from(display_offset).ok();
    let cursor_row = offset_i32
        .and_then(|offset| raw_cursor.point.line.0.checked_add(offset))
        .and_then(|row| u16::try_from(row).ok())
        .filter(|&row| row < rows);
    let cursor_col = u16::try_from(raw_cursor.point.column.0).ok();
    let cursor_shape = map_cursor_shape(raw_cursor.shape);
    let cursor = match (cursor_col, cursor_row) {
        (Some(col), Some(row)) => TermCursor {
            col,
            row,
            shape: cursor_shape,
            visible: mode.contains(TermMode::SHOW_CURSOR)
                && cursor_shape != CursorShapeWire::Hidden,
        },
        _ => TermCursor {
            col: 0,
            row: 0,
            shape: cursor_shape,
            visible: false,
        },
    };

    let mut lines: Vec<TermRow> = (0..rows)
        .map(|row| TermRow {
            row,
            wrapped: false,
            spans: Vec::new(),
        })
        .collect();

    if let Some(offset_i32) = offset_i32 {
        for indexed in content.display_iter {
            let Some(viewport_row) = indexed.point.line.0.checked_add(offset_i32) else {
                continue;
            };
            let Ok(row_idx) = usize::try_from(viewport_row) else {
                continue;
            };
            let Some(target_row) = lines.get_mut(row_idx) else {
                continue;
            };
            let Ok(col) = u16::try_from(indexed.point.column.0) else {
                continue;
            };
            if indexed.cell.flags.contains(CellFlags::WRAPLINE) {
                target_row.wrapped = true;
            }
            push_cell_to_spans(&mut target_row.spans, col, indexed.cell);
        }
    }

    GridFrame {
        cols,
        rows,
        display_offset,
        history_size,
        history_base: effective_history_base,
        cursor,
        modes,
        lines,
    }
}

fn push_cell_to_spans(
    spans: &mut Vec<TermSpan>,
    col: u16,
    cell: &alacritty_terminal::term::cell::Cell,
) {
    if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
        || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
    {
        return;
    }

    let fg = map_color(cell.fg);
    let bg = map_color(cell.bg);
    let flags = map_flags(cell.flags);
    let ch = if cell.c == '\0' { ' ' } else { cell.c };
    let is_wide = cell.flags.contains(CellFlags::WIDE_CHAR);
    let link = cell.hyperlink().map(|item| item.uri().to_owned());

    let is_plain_space = ch == ' '
        && fg == TermColor::DefaultFg
        && bg == TermColor::DefaultBg
        && flags == 0
        && !is_wide
        && link.is_none();

    if is_plain_space {
        return;
    }

    let can_extend = !is_wide
        && spans.last().is_some_and(|last| {
            u16::try_from(last.text.chars().count())
                .ok()
                .and_then(|last_len| last.col.checked_add(last_len))
                == Some(col)
                && last.fg == fg
                && last.bg == bg
                && last.flags == flags
                && last.link == link
        });

    if can_extend {
        if let Some(last) = spans.last_mut() {
            last.text.push(ch);
        }
    } else {
        let mut text = String::with_capacity(if is_wide { 4 } else { 16 });
        text.push(ch);
        if let Some(zerowidth) = cell.zerowidth() {
            for extra in zerowidth {
                text.push(*extra);
            }
        }
        spans.push(TermSpan {
            col,
            text,
            fg,
            bg,
            flags,
            link,
        });
    }
}

fn map_flags(flags: CellFlags) -> u8 {
    let mut bits = 0_u8;
    if flags.contains(CellFlags::BOLD) {
        bits |= SPAN_BOLD;
    }
    if flags.contains(CellFlags::ITALIC) {
        bits |= SPAN_ITALIC;
    }
    if flags.intersects(
        CellFlags::UNDERLINE
            | CellFlags::DOUBLE_UNDERLINE
            | CellFlags::UNDERCURL
            | CellFlags::DOTTED_UNDERLINE
            | CellFlags::DASHED_UNDERLINE,
    ) {
        bits |= SPAN_UNDERLINE;
    }
    if flags.contains(CellFlags::DIM) {
        bits |= SPAN_DIM;
    }
    if flags.contains(CellFlags::INVERSE) {
        bits |= SPAN_INVERSE;
    }
    if flags.contains(CellFlags::STRIKEOUT) {
        bits |= SPAN_STRIKE;
    }
    if flags.contains(CellFlags::WIDE_CHAR) {
        bits |= SPAN_WIDE;
    }
    bits
}

fn capture_modes(mode: TermMode) -> TermModes {
    let mut bits = 0_u8;
    if mode.contains(TermMode::APP_CURSOR) {
        bits |= MODE_APP_CURSOR;
    }
    if mode.contains(TermMode::BRACKETED_PASTE) {
        bits |= MODE_BRACKETED_PASTE;
    }
    if mode.intersects(TermMode::MOUSE_MODE) {
        bits |= MODE_MOUSE_REPORTING;
    }
    if mode.contains(TermMode::ALT_SCREEN) {
        bits |= MODE_ALT_SCREEN;
    }
    if mode.contains(TermMode::SGR_MOUSE) {
        bits |= MODE_SGR_MOUSE;
    }
    if mode.contains(TermMode::MOUSE_DRAG) {
        bits |= MODE_MOUSE_DRAG;
    }
    if mode.contains(TermMode::MOUSE_MOTION) {
        bits |= MODE_MOUSE_MOTION;
    }
    if mode.contains(TermMode::ALTERNATE_SCROLL) {
        bits |= MODE_ALT_SCROLL;
    }
    TermModes::from_bits(bits)
}

const fn map_cursor_shape(shape: CursorShape) -> CursorShapeWire {
    match shape {
        CursorShape::Block => CursorShapeWire::Block,
        CursorShape::Underline => CursorShapeWire::Underline,
        CursorShape::Beam => CursorShapeWire::Beam,
        CursorShape::HollowBlock => CursorShapeWire::Hollow,
        CursorShape::Hidden => CursorShapeWire::Hidden,
    }
}

const fn map_color(color: Color) -> TermColor {
    match color {
        Color::Spec(rgb) => TermColor::Rgb {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        },
        Color::Indexed(index) => TermColor::Indexed { i: index },
        Color::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => TermColor::Indexed { i: 0 },
            NamedColor::Red | NamedColor::DimRed => TermColor::Indexed { i: 1 },
            NamedColor::Green | NamedColor::DimGreen => TermColor::Indexed { i: 2 },
            NamedColor::Yellow | NamedColor::DimYellow => TermColor::Indexed { i: 3 },
            NamedColor::Blue | NamedColor::DimBlue => TermColor::Indexed { i: 4 },
            NamedColor::Magenta | NamedColor::DimMagenta => TermColor::Indexed { i: 5 },
            NamedColor::Cyan | NamedColor::DimCyan => TermColor::Indexed { i: 6 },
            NamedColor::White | NamedColor::DimWhite => TermColor::Indexed { i: 7 },
            NamedColor::BrightBlack => TermColor::Indexed { i: 8 },
            NamedColor::BrightRed => TermColor::Indexed { i: 9 },
            NamedColor::BrightGreen => TermColor::Indexed { i: 10 },
            NamedColor::BrightYellow => TermColor::Indexed { i: 11 },
            NamedColor::BrightBlue => TermColor::Indexed { i: 12 },
            NamedColor::BrightMagenta => TermColor::Indexed { i: 13 },
            NamedColor::BrightCyan => TermColor::Indexed { i: 14 },
            NamedColor::BrightWhite => TermColor::Indexed { i: 15 },
            NamedColor::Foreground
            | NamedColor::BrightForeground
            | NamedColor::DimForeground
            | NamedColor::Cursor => TermColor::DefaultFg,
            NamedColor::Background => TermColor::DefaultBg,
        },
    }
}
