// SPDX-License-Identifier: AGPL-3.0-only

use std::mem;
use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Grid, Scroll};
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Config as TermConfig, TermMode};
use beamshift_actor::lock_unpoison;
use beamshift_core::terminal::TabId;
use tracing::warn;

use crate::SessionHandle;
use crate::host_memory::HostMemoryMonitor;
use crate::runtime_tabs::RuntimeTabs;

const MAX_SCREEN_ROWS: usize = u16::MAX as usize;
pub(crate) const UNBOUNDED_SCROLLBACK: usize = (i32::MAX as usize) - MAX_SCREEN_ROWS;

pub(crate) fn unbounded_term_config() -> TermConfig {
    TermConfig {
        scrolling_history: UNBOUNDED_SCROLLBACK,
        ..TermConfig::default()
    }
}

pub(crate) fn scroll_within_history<T>(grid: &Grid<T>, delta_lines: i32) -> Scroll {
    let display_offset = grid.display_offset();
    let distance = usize::try_from(delta_lines.unsigned_abs()).unwrap_or(usize::MAX);
    if delta_lines >= 0 && distance >= grid.history_size().saturating_sub(display_offset) {
        Scroll::Top
    } else if delta_lines < 0 && distance >= display_offset {
        Scroll::Bottom
    } else {
        Scroll::Delta(delta_lines)
    }
}

pub(crate) struct ScrollbackGrowth {
    bytes: usize,
}

#[derive(Default)]
pub(crate) struct PrimaryScrollback {
    lines: usize,
    lines_at_last_pressure_check: usize,
    history_base: u64,
}

impl PrimaryScrollback {
    pub(crate) const fn history_base(&self) -> u64 {
        self.history_base
    }

    pub(crate) fn record_growth<T: EventListener>(
        &mut self,
        term: &Term<T>,
    ) -> Option<ScrollbackGrowth> {
        self.set_lines(primary_history_size(term)?);
        let grown_lines = self.lines - self.lines_at_last_pressure_check;
        if grown_lines < term.screen_lines().max(1) {
            return None;
        }
        self.lines_at_last_pressure_check = self.lines;
        Some(ScrollbackGrowth {
            bytes: estimate_row_bytes(grown_lines, term.columns()),
        })
    }

    pub(crate) fn sync<T>(&mut self, term: &Term<T>) {
        if let Some(lines) = primary_history_size(term) {
            self.set_lines(lines);
        }
    }

    pub(crate) fn trim_term_to<T: EventListener>(
        &mut self,
        term: &mut Term<T>,
        lines_after: usize,
    ) -> (usize, usize) {
        let Some(lines_before) = primary_history_size(term) else {
            return (self.lines, self.lines);
        };
        self.set_lines(lines_before);
        term.set_options(TermConfig {
            scrolling_history: lines_after,
            ..unbounded_term_config()
        });
        term.set_options(unbounded_term_config());
        let actual_after = primary_history_size(term).unwrap_or(lines_after);
        self.set_lines(actual_after);
        (lines_before, actual_after)
    }

    fn set_lines(&mut self, lines: usize) {
        if let Some(dropped) = self.lines.checked_sub(lines)
            && dropped > 0
        {
            let delta = u64::try_from(dropped).unwrap_or(u64::MAX);
            self.history_base = self.history_base.saturating_add(delta);
        }
        self.lines = lines;
        self.lines_at_last_pressure_check = self.lines_at_last_pressure_check.min(lines);
    }
}

pub(crate) fn reclaim_scrollback_under_pressure(
    monitor: &Mutex<HostMemoryMonitor>,
    tabs: &Mutex<RuntimeTabs>,
    growth: &ScrollbackGrowth,
) {
    let Some(pressure) = lock_unpoison(monitor).observe(growth.bytes) else {
        return;
    };
    let Some((tab_id, session)) = find_largest_scrollback(tabs) else {
        return;
    };

    let (lines_before, lines_after, viewport_changed) = {
        let mut guard = lock_unpoison(&session.inner);
        let session_inner = &mut *guard;
        let viewport_before = viewport_position(&session_inner.term);
        let target_lines = session_inner.scrollback.lines / 2;
        let (lines_before, lines_after) = session_inner
            .scrollback
            .trim_term_to(&mut session_inner.term, target_lines);
        let viewport_changed = viewport_position(&session_inner.term) != viewport_before;
        (lines_before, lines_after, viewport_changed)
    };

    if viewport_changed {
        session.notify.notify_one();
    }
    if lines_after < lines_before {
        warn!(
            tab = %tab_id,
            %pressure,
            lines_before,
            lines_after,
            "trimmed terminal scrollback under host memory pressure"
        );
    }
}

fn find_largest_scrollback(tabs: &Mutex<RuntimeTabs>) -> Option<(TabId, Arc<SessionHandle>)> {
    let candidates: Vec<(TabId, Arc<SessionHandle>)> = {
        let tabs = lock_unpoison(tabs);
        tabs.sessions
            .iter()
            .chain(tabs.background_boots.iter())
            .map(|(tab_id, session)| (tab_id.clone(), Arc::clone(session)))
            .collect()
    };
    candidates
        .into_iter()
        .map(|(tab_id, session)| {
            let bytes = {
                let guard = lock_unpoison(&session.inner);
                primary_history_size(&guard.term)
                    .map_or(0, |lines| estimate_row_bytes(lines, guard.term.columns()))
            };
            (bytes, tab_id, session)
        })
        .filter(|(bytes, _, _)| *bytes > 0)
        .max_by(|(left_bytes, left_id, _), (right_bytes, right_id, _)| {
            left_bytes
                .cmp(right_bytes)
                .then_with(|| left_id.cmp(right_id))
        })
        .map(|(_, tab_id, session)| (tab_id, session))
}

fn primary_history_size<T>(term: &Term<T>) -> Option<usize> {
    (!term.mode().contains(TermMode::ALT_SCREEN)).then(|| term.grid().history_size())
}

fn viewport_position<T>(term: &Term<T>) -> (usize, usize) {
    let grid = term.grid();
    (grid.display_offset(), grid.history_size())
}

fn estimate_row_bytes(lines: usize, columns: usize) -> usize {
    lines
        .saturating_mul(columns)
        .saturating_mul(mem::size_of::<Cell>())
}
