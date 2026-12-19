// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{SPAN_WIDE, TermColor, TermHistoryRow, TermRow, TermSpan};

use super::autoscroll::{AutoScrollGate, GateAction, edge_autoscroll_delta};
use super::cache::{
    HistoryLinesReply, SelectionCache, apply_history_lines, missing_selection_line_range,
};
use super::extract::{ExtractedSelection, extract_selection_text, missing_lines_toast};
use super::{
    BufferPos, FrameSelectionTransition, SelectionCoords, SelectionOrigin, SelectionState,
    reconcile_selection_after_frame, viewport_top_row, visible_selection_range,
};
use crate::terminal::CellPos;

fn text_row(row: u16, text: &str) -> TermRow {
    TermRow {
        row,
        wrapped: false,
        spans: vec![TermSpan {
            col: 0,
            text: text.to_owned(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            flags: 0,
            link: None,
        }],
    }
}

fn history_row(text: &str) -> TermHistoryRow {
    TermHistoryRow {
        wrapped: false,
        spans: vec![TermSpan {
            col: 0,
            text: text.to_owned(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            flags: 0,
            link: None,
        }],
    }
}

fn wide_row(row: u16, prefix: &str, wide_char: char, suffix: &str) -> TermRow {
    let prefix_len = u16::try_from(prefix.chars().count()).unwrap_or(0);
    let mut spans = Vec::new();
    if !prefix.is_empty() {
        spans.push(TermSpan {
            col: 0,
            text: prefix.to_owned(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            flags: 0,
            link: None,
        });
    }
    spans.push(TermSpan {
        col: prefix_len,
        text: wide_char.to_string(),
        fg: TermColor::DefaultFg,
        bg: TermColor::DefaultBg,
        flags: SPAN_WIDE,
        link: None,
    });
    if !suffix.is_empty() {
        spans.push(TermSpan {
            col: prefix_len + 2,
            text: suffix.to_owned(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            flags: 0,
            link: None,
        });
    }
    TermRow {
        row,
        wrapped: false,
        spans,
    }
}

#[test]
fn non_alt_selection_stays_anchored_when_display_offset_changes() {
    let initial_top = viewport_top_row(0, 100, 0);
    let initial_lines = vec![
        text_row(0, "line-100"),
        text_row(1, "line-101"),
        text_row(2, "line-102"),
        text_row(3, "line-103"),
    ];
    let sel = SelectionState::from_viewport_range(
        CellPos { row: 1, col: 0 },
        CellPos { row: 2, col: 7 },
        SelectionOrigin::Pointer,
        false,
        initial_top,
    );
    let mut cache = SelectionCache::default();
    cache.reset_for_selection(sel, initial_top, &initial_lines);
    let mut selection = Some(sel);

    let scrolled_up_top = viewport_top_row(0, 100, 2);
    let scrolled_up_lines = vec![
        text_row(0, "line-98"),
        text_row(1, "line-99"),
        text_row(2, "line-100"),
        text_row(3, "line-101"),
    ];
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 4,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 100,
            old_viewport_top: initial_top,
            new_cols: 40,
            new_rows: 4,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 2,
            new_viewport_top: scrolled_up_top,
            pointer_cell: None,
            is_snapshot: false,
            lines: &scrolled_up_lines,
            changed_rows: &[0, 1, 2, 3],
        },
    );

    assert_eq!(
        selection.map(|item| item.coords),
        Some(SelectionCoords::Scrollback {
            anchor: BufferPos { row: 101, col: 0 },
            active: BufferPos { row: 102, col: 7 },
        })
    );
    assert_eq!(
        selection.and_then(|item| visible_selection_range(item, scrolled_up_top, 4, 40)),
        Some((CellPos { row: 3, col: 0 }, CellPos { row: 3, col: 39 }))
    );

    assert!(apply_history_lines(
        selection,
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 102,
            lines: vec![history_row("line-102")],
            has_more: false,
            unavailable: false,
        },
    ));
    assert_eq!(
        extract_selection_text(
            selection,
            &scrolled_up_lines,
            &cache,
            scrolled_up_top,
            4,
            40
        ),
        Some(ExtractedSelection {
            text: String::from("line-101\nline-102"),
            missing_lines: 0,
        })
    );
}

#[test]
fn active_drag_extends_to_pointer_cell_on_scroll_while_anchor_stays_fixed() {
    let initial_top = viewport_top_row(0, 50, 0);
    let initial_lines = vec![
        text_row(0, "row-50"),
        text_row(1, "row-51"),
        text_row(2, "row-52"),
        text_row(3, "row-53"),
    ];
    let mut selection = Some(SelectionState::start_pointer(
        CellPos { row: 2, col: 4 },
        false,
        initial_top,
    ));
    let mut cache = SelectionCache::default();
    if let Some(sel) = selection {
        cache.reset_for_selection(sel, initial_top, &initial_lines);
    }

    let scrolled_top = viewport_top_row(0, 50, 3);
    let scrolled_lines = vec![
        text_row(0, "row-47"),
        text_row(1, "row-48"),
        text_row(2, "row-49"),
        text_row(3, "row-50"),
    ];
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 4,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 50,
            old_viewport_top: initial_top,
            new_cols: 40,
            new_rows: 4,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 3,
            new_viewport_top: scrolled_top,
            pointer_cell: Some(CellPos { row: 1, col: 2 }),
            is_snapshot: false,
            lines: &scrolled_lines,
            changed_rows: &[0, 1, 2, 3],
        },
    );

    assert_eq!(
        selection,
        Some(SelectionState {
            coords: SelectionCoords::Scrollback {
                anchor: BufferPos { row: 52, col: 4 },
                active: BufferPos { row: 48, col: 2 },
            },
            dragging: true,
            origin: SelectionOrigin::Pointer,
        })
    );
    assert!(selection.is_some_and(SelectionState::has_range));
    assert_eq!(
        cache.take_next_request(selection, scrolled_top, 4, scrolled_lines.len()),
        Some((51, 52))
    );
    assert!(apply_history_lines(
        selection,
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 51,
            lines: vec![history_row("row-51"), history_row("row-52")],
            has_more: false,
            unavailable: false,
        },
    ));
    assert_eq!(
        extract_selection_text(selection, &scrolled_lines, &cache, scrolled_top, 4, 40),
        Some(ExtractedSelection {
            text: String::from("w-48\nrow-49\nrow-50\nrow-51\nrow-5"),
            missing_lines: 0,
        })
    );
}

#[test]
fn history_reply_after_scrollback_growth_has_zero_row_shift() {
    let sel = SelectionState::from_scrollback_range(
        BufferPos { row: 10, col: 0 },
        BufferPos { row: 14, col: 5 },
        SelectionOrigin::Pointer,
    );
    let mut cache = SelectionCache::default();
    let initial_top = viewport_top_row(0, 20, 0);
    let visible = vec![text_row(0, "L20"), text_row(1, "L21")];
    cache.reset_for_selection(sel, initial_top, &visible);

    assert_eq!(
        cache.take_next_request(Some(sel), initial_top, 2, visible.len()),
        Some((10, 14))
    );

    let grown_top = viewport_top_row(0, 50, 0);
    let grown_visible = vec![text_row(0, "L50"), text_row(1, "L51")];
    let mut selection = Some(sel);
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 2,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 20,
            old_viewport_top: initial_top,
            new_cols: 40,
            new_rows: 2,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 0,
            new_viewport_top: grown_top,
            pointer_cell: None,
            is_snapshot: false,
            lines: &grown_visible,
            changed_rows: &[0, 1],
        },
    );

    assert!(apply_history_lines(
        selection,
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 10,
            lines: vec![
                history_row("L10"),
                history_row("L11"),
                history_row("L12"),
                history_row("L13"),
                history_row("L14"),
            ],
            has_more: false,
            unavailable: false,
        },
    ));
    assert_eq!(
        extract_selection_text(selection, &grown_visible, &cache, grown_top, 2, 40),
        Some(ExtractedSelection {
            text: String::from("L10\nL11\nL12\nL13\nL14"),
            missing_lines: 0,
        })
    );
}

#[test]
fn simultaneous_pressure_trim_and_new_output_keeps_surviving_rows_and_evicts_trimmed() {
    let mut selection = Some(SelectionState::from_scrollback_range(
        BufferPos { row: 8, col: 2 },
        BufferPos { row: 12, col: 6 },
        SelectionOrigin::Pointer,
    ));
    let mut cache = SelectionCache::default();
    let initial_top = viewport_top_row(0, 100, 90);
    let initial_lines = vec![
        text_row(0, "line-10"),
        text_row(1, "line-11"),
        text_row(2, "line-12"),
        text_row(3, "line-13"),
    ];
    if let Some(sel) = selection {
        cache.reset_for_selection(sel, initial_top, &initial_lines);
    }
    assert!(apply_history_lines(
        selection,
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 8,
            lines: vec![history_row("line-08"), history_row("line-09")],
            has_more: false,
            unavailable: false,
        },
    ));

    let next_top = viewport_top_row(10, 95, 95);
    let next_lines = vec![
        text_row(0, "line-10"),
        text_row(1, "line-11"),
        text_row(2, "line-12"),
        text_row(3, "line-13"),
    ];
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 4,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 100,
            old_viewport_top: initial_top,
            new_cols: 40,
            new_rows: 4,
            new_alt: false,
            new_history_base: 10,
            new_display_offset: 95,
            new_viewport_top: next_top,
            pointer_cell: None,
            is_snapshot: false,
            lines: &next_lines,
            changed_rows: &[0, 1, 2, 3],
        },
    );

    assert_eq!(
        selection.map(|item| item.coords),
        Some(SelectionCoords::Scrollback {
            anchor: BufferPos { row: 10, col: 0 },
            active: BufferPos { row: 12, col: 6 },
        })
    );
    assert_eq!(cache.get(8), None);
    assert_eq!(cache.get(9), None);
    assert_eq!(
        extract_selection_text(selection, &next_lines, &cache, next_top, 4, 40),
        Some(ExtractedSelection {
            text: String::from("line-10\nline-11\nline-12"),
            missing_lines: 0,
        })
    );

    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 4,
            old_alt: false,
            old_history_base: 10,
            old_history_size: 95,
            old_viewport_top: next_top,
            new_cols: 40,
            new_rows: 4,
            new_alt: false,
            new_history_base: 20,
            new_display_offset: 85,
            new_viewport_top: viewport_top_row(20, 85, 85),
            pointer_cell: None,
            is_snapshot: false,
            lines: &next_lines,
            changed_rows: &[0, 1, 2, 3],
        },
    );
    assert_eq!(selection, None);
    assert_eq!(cache.get(10), None);
}

#[test]
fn cache_stays_bounded_to_selection_during_streaming_logs_and_shrinking_drag() {
    let initial_top = viewport_top_row(0, 10, 0);
    let initial_lines = vec![
        text_row(0, "L10"),
        text_row(1, "L11"),
        text_row(2, "L12"),
        text_row(3, "L13"),
    ];
    let mut selection = Some(SelectionState::from_viewport_range(
        CellPos { row: 0, col: 0 },
        CellPos { row: 1, col: 2 },
        SelectionOrigin::Pointer,
        false,
        initial_top,
    ));
    let mut cache = SelectionCache::default();
    if let Some(sel) = selection {
        cache.reset_for_selection(sel, initial_top, &initial_lines);
    }

    assert!(cache.get(10).is_some());
    assert!(cache.get(11).is_some());
    assert_eq!(cache.get(12), None);
    assert_eq!(cache.get(13), None);

    for step in 1_u64..=20 {
        let prev_history = 10 + (step - 1) * 4;
        let next_history = 10 + step * 4;
        let prev_top = viewport_top_row(0, prev_history, 0);
        let next_top = viewport_top_row(0, next_history, 0);
        let stream_lines = vec![
            text_row(0, "stream-a"),
            text_row(1, "stream-b"),
            text_row(2, "stream-c"),
            text_row(3, "stream-d"),
        ];
        reconcile_selection_after_frame(
            &mut selection,
            &mut cache,
            &FrameSelectionTransition {
                old_cols: 40,
                old_rows: 4,
                old_alt: false,
                old_history_base: 0,
                old_history_size: prev_history,
                old_viewport_top: prev_top,
                new_cols: 40,
                new_rows: 4,
                new_alt: false,
                new_history_base: 0,
                new_display_offset: 0,
                new_viewport_top: next_top,
                pointer_cell: None,
                is_snapshot: false,
                lines: &stream_lines,
                changed_rows: &[0, 1, 2, 3],
            },
        );
        assert_eq!(cache.get(next_top), None);
        assert_eq!(
            cache.take_next_request(selection, next_top, 4, stream_lines.len()),
            None
        );
    }

    assert!(cache.get(10).is_some());
    assert!(cache.get(11).is_some());

    let mut drag = SelectionState::start_pointer(CellPos { row: 0, col: 0 }, false, 10);
    assert!(drag.coords.set_active(CellPos { row: 3, col: 2 }, 10));
    cache.reset_for_selection(drag, 10, &initial_lines);
    assert!(cache.get(13).is_some());

    assert!(drag.coords.set_active(CellPos { row: 1, col: 2 }, 10));
    cache.sync_with_selection(drag, 10, &initial_lines);
    assert!(cache.get(10).is_some());
    assert!(cache.get(11).is_some());
    assert_eq!(cache.get(12), None);
    assert_eq!(cache.get(13), None);
}

#[test]
fn offscreen_live_screen_rows_evict_on_update_while_scrolled_up() {
    let initial_top = viewport_top_row(0, 10, 0);
    let initial_lines = vec![text_row(0, "progress 10%"), text_row(1, "status ok")];
    let mut selection = Some(SelectionState::from_viewport_range(
        CellPos { row: 0, col: 0 },
        CellPos { row: 1, col: 8 },
        SelectionOrigin::Pointer,
        false,
        initial_top,
    ));
    let mut cache = SelectionCache::default();
    if let Some(sel) = selection {
        cache.reset_for_selection(sel, initial_top, &initial_lines);
    }
    assert!(cache.get(10).is_some());

    let scrolled_top = viewport_top_row(0, 10, 5);
    let scrolled_lines = vec![text_row(0, "old-5"), text_row(1, "old-6")];
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 2,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 10,
            old_viewport_top: initial_top,
            new_cols: 40,
            new_rows: 2,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 5,
            new_viewport_top: scrolled_top,
            pointer_cell: None,
            is_snapshot: false,
            lines: &scrolled_lines,
            changed_rows: &[0, 1],
        },
    );

    assert_eq!(cache.get(10), None);
    assert_eq!(cache.get(11), None);
    assert_eq!(
        cache.take_next_request(selection, scrolled_top, 2, scrolled_lines.len()),
        Some((10, 11))
    );
    assert!(apply_history_lines(
        selection,
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 10,
            lines: vec![history_row("progress 100%"), history_row("status done")],
            has_more: false,
            unavailable: false,
        },
    ));
    assert_eq!(
        extract_selection_text(selection, &scrolled_lines, &cache, scrolled_top, 2, 40),
        Some(ExtractedSelection {
            text: String::from("progress 100%\nstatus do"),
            missing_lines: 0,
        })
    );
}

#[test]
fn in_flight_gating_refusal_disconnect_and_reconnect_recovery() {
    let sel = SelectionState::from_scrollback_range(
        BufferPos { row: 10, col: 0 },
        BufferPos { row: 20, col: 4 },
        SelectionOrigin::Pointer,
    );
    let visible = vec![text_row(0, "L25"), text_row(1, "L26")];
    let mut cache = SelectionCache::default();
    cache.reset_for_selection(sel, 25, &visible);

    assert_eq!(
        cache.take_next_request(Some(sel), 25, 2, visible.len()),
        Some((10, 20))
    );
    cache.mark_needs_gap_scan();
    assert_eq!(
        cache.take_next_request(Some(sel), 25, 2, visible.len()),
        None
    );

    cache.clear_in_flight();
    assert_eq!(
        cache.take_next_request(Some(sel), 25, 2, visible.len()),
        Some((10, 20))
    );

    let should_continue = apply_history_lines(
        Some(sel),
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 10,
            lines: Vec::new(),
            has_more: false,
            unavailable: true,
        },
    );
    assert!(!should_continue);
    cache.mark_needs_gap_scan();
    assert_eq!(
        cache.take_next_request(Some(sel), 25, 2, visible.len()),
        None
    );

    let mut selection = Some(sel);
    reconcile_selection_after_frame(
        &mut selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 2,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 25,
            old_viewport_top: 25,
            new_cols: 40,
            new_rows: 2,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 0,
            new_viewport_top: 25,
            pointer_cell: None,
            is_snapshot: true,
            lines: &visible,
            changed_rows: &[],
        },
    );
    assert_eq!(selection, Some(sel));
    assert_eq!(
        cache.take_next_request(selection, 25, 2, visible.len()),
        Some((10, 20))
    );
}

#[test]
fn alt_screen_selection_survives_resize_while_scrollback_clears() {
    let lines = vec![text_row(0, "hello"), text_row(1, "world")];
    let mut cache = SelectionCache::default();
    let mut alt_selection = Some(SelectionState::from_viewport_range(
        CellPos { row: 0, col: 1 },
        CellPos { row: 1, col: 4 },
        SelectionOrigin::Pointer,
        true,
        0,
    ));
    reconcile_selection_after_frame(
        &mut alt_selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 2,
            old_alt: true,
            old_history_base: 0,
            old_history_size: 0,
            old_viewport_top: 0,
            new_cols: 80,
            new_rows: 5,
            new_alt: true,
            new_history_base: 0,
            new_display_offset: 0,
            new_viewport_top: 0,
            pointer_cell: None,
            is_snapshot: false,
            lines: &lines,
            changed_rows: &[0, 1],
        },
    );
    assert_eq!(
        alt_selection.map(|sel| sel.coords),
        Some(SelectionCoords::Viewport {
            anchor: CellPos { row: 0, col: 1 },
            active: CellPos { row: 1, col: 4 },
        })
    );

    let top = viewport_top_row(0, 20, 0);
    let mut scrollback_selection = Some(SelectionState::from_viewport_range(
        CellPos { row: 0, col: 0 },
        CellPos { row: 1, col: 4 },
        SelectionOrigin::Pointer,
        false,
        top,
    ));
    if let Some(sel) = scrollback_selection {
        cache.reset_for_selection(sel, top, &lines);
    }
    reconcile_selection_after_frame(
        &mut scrollback_selection,
        &mut cache,
        &FrameSelectionTransition {
            old_cols: 40,
            old_rows: 2,
            old_alt: false,
            old_history_base: 0,
            old_history_size: 20,
            old_viewport_top: top,
            new_cols: 80,
            new_rows: 2,
            new_alt: false,
            new_history_base: 0,
            new_display_offset: 0,
            new_viewport_top: top,
            pointer_cell: None,
            is_snapshot: false,
            lines: &lines,
            changed_rows: &[0, 1],
        },
    );
    assert_eq!(scrollback_selection, None);
    assert_eq!(cache.get(top), None);
}

#[test]
fn visible_selection_range_clips_offscreen_endpoints() {
    let sel = SelectionState::from_scrollback_range(
        BufferPos { row: 10, col: 5 },
        BufferPos { row: 25, col: 12 },
        SelectionOrigin::Pointer,
    );
    assert_eq!(
        visible_selection_range(sel, 20, 10, 80),
        Some((CellPos { row: 0, col: 0 }, CellPos { row: 5, col: 12 }))
    );
    assert_eq!(
        visible_selection_range(sel, 5, 10, 80),
        Some((CellPos { row: 5, col: 5 }, CellPos { row: 9, col: 79 }))
    );
    assert_eq!(
        visible_selection_range(sel, 12, 5, 80),
        Some((CellPos { row: 0, col: 0 }, CellPos { row: 4, col: 79 }))
    );
    assert_eq!(visible_selection_range(sel, 0, 10, 80), None);
    assert_eq!(visible_selection_range(sel, 26, 10, 80), None);
}

#[test]
fn extract_selection_text_handles_wide_glyphs_and_reports_missing_lines_honestly() {
    let sel = SelectionState::from_scrollback_range(
        BufferPos { row: 10, col: 2 },
        BufferPos { row: 13, col: 4 },
        SelectionOrigin::Pointer,
    );
    let visible_lines = vec![
        text_row(0, "visible-12"),
        wide_row(1, "end-", '\u{65e5}', "!"),
    ];
    let mut cache = SelectionCache::default();
    let offscreen_wide = wide_row(0, "a", '\u{4e2d}', "b");
    assert!(apply_history_lines(
        Some(sel),
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 10,
            lines: vec![TermHistoryRow {
                wrapped: false,
                spans: offscreen_wide.spans,
            }],
            has_more: false,
            unavailable: false,
        },
    ));

    let partial = extract_selection_text(Some(sel), &visible_lines, &cache, 12, 2, 20);
    assert_eq!(
        partial,
        Some(ExtractedSelection {
            text: String::from("\u{4e2d}b\nvisible-12\nend-\u{65e5}"),
            missing_lines: 1,
        })
    );
    assert_eq!(
        missing_lines_toast(true, 1),
        "Copied available text (1 off-screen line unavailable)"
    );
    assert_eq!(
        missing_lines_toast(false, 2),
        "Selected off-screen lines are unavailable"
    );

    assert!(apply_history_lines(
        Some(sel),
        false,
        0,
        &mut cache,
        HistoryLinesReply {
            start_line: 11,
            lines: vec![history_row("middle")],
            has_more: false,
            unavailable: false,
        },
    ));
    assert_eq!(
        missing_selection_line_range(sel, 12, 2, visible_lines.len(), &cache),
        None
    );
    assert_eq!(
        extract_selection_text(Some(sel), &visible_lines, &cache, 12, 2, 20),
        Some(ExtractedSelection {
            text: String::from("\u{4e2d}b\nmiddle\nvisible-12\nend-\u{65e5}"),
            missing_lines: 0,
        })
    );
}

#[test]
fn autoscroll_delta_and_backpressure_gate() {
    assert_eq!(edge_autoscroll_delta(150.0, 100.0, 400.0, 24, false), 0);
    assert_eq!(edge_autoscroll_delta(100.0, 100.0, 400.0, 24, false), 0);
    assert_eq!(edge_autoscroll_delta(400.0, 100.0, 400.0, 24, false), 0);
    assert_eq!(edge_autoscroll_delta(90.0, 100.0, 400.0, 24, false), 1);
    assert_eq!(edge_autoscroll_delta(82.0, 100.0, 400.0, 24, false), 2);
    assert_eq!(edge_autoscroll_delta(64.0, 100.0, 400.0, 24, false), 3);
    assert_eq!(edge_autoscroll_delta(-1000.0, 100.0, 400.0, 6, false), 6);
    assert_eq!(edge_autoscroll_delta(410.0, 100.0, 400.0, 24, false), -1);
    assert_eq!(edge_autoscroll_delta(418.0, 100.0, 400.0, 24, false), -2);
    assert_eq!(edge_autoscroll_delta(50.0, 100.0, 400.0, 24, true), 0);

    let mut gate = AutoScrollGate::default();
    assert_eq!(gate.update_delta(2), GateAction::ScheduleRaf);
    assert_eq!(gate.update_delta(3), GateAction::Noop);
    assert_eq!(gate.on_raf_fire(true), Some(3));
    assert_eq!(gate.update_delta(3), GateAction::Noop);
    assert_eq!(gate.on_raf_fire(true), None);
    assert_eq!(gate.on_frame_update(true, true), GateAction::ScheduleRaf);
    assert_eq!(gate.update_delta(0), GateAction::CancelRaf);
    assert_eq!(gate.on_frame_update(true, true), GateAction::Noop);
}
