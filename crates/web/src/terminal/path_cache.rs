// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use beamshift_contracts::{MAX_CHECK_PATHS_BATCH, MAX_CHECK_PATHS_TOTAL_BYTES, ResolvedPathEntry};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::links;
use crate::timer::BrowserTimer;

use super::{
    CellPos, HoverUpdate, SelectionState, TermGridState, apply_hovered_link_update,
    compute_next_hovered_link, find_interactive_link_at, link_hit_bounds, open_link_target,
    paint_canvas, touch_selection, warn_terminal_failure,
};

const PATH_SCAN_INTERVAL_MS: i32 = 120;
const MAX_CACHED_PATHS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingProbeAction {
    OpenLink,
    AttachTouchSelection(SelectionState),
}

#[derive(Debug, Clone)]
struct PendingCellProbe {
    generation: u64,
    pos: CellPos,
    candidates: Vec<String>,
    action: PendingProbeAction,
}

struct PathCheckBatch {
    tab_id: String,
    generation: u64,
    paths: Vec<String>,
    has_more: bool,
}

#[derive(Debug, Default)]
pub(super) struct PathCheckState {
    tab_id: Option<String>,
    generation: u64,
    resolved: HashMap<String, String>,
    missing: HashSet<String>,
    in_flight: HashSet<String>,
    pending_tap_open: Option<PendingCellProbe>,
}

impl PathCheckState {
    pub(super) fn reset_for_tab(&mut self, next_tab: Option<String>) {
        self.generation = self.generation.wrapping_add(1);
        self.tab_id = next_tab;
        self.resolved.clear();
        self.missing.clear();
        self.in_flight.clear();
        self.pending_tap_open = None;
    }

    pub(super) const fn resolved(&self) -> &HashMap<String, String> {
        &self.resolved
    }

    pub(super) fn invalidate_missing(&mut self) {
        self.missing.clear();
    }

    pub(super) fn clear_pending_tap_open(&mut self) {
        self.pending_tap_open = None;
    }

    fn arm_pending_probe(
        &mut self,
        pos: CellPos,
        candidates: Vec<String>,
        action: PendingProbeAction,
    ) {
        if candidates.is_empty() {
            return;
        }
        self.pending_tap_open = Some(PendingCellProbe {
            generation: self.generation,
            pos,
            candidates,
            action,
        });
    }

    fn take_uncached(
        &mut self,
        candidates: Vec<String>,
        reprobe_missing: bool,
    ) -> Option<PathCheckBatch> {
        let tab_id = self.tab_id.clone()?;
        let mut paths = Vec::new();
        let mut total_bytes = 0_usize;
        let mut has_more = false;
        for candidate in candidates {
            if self.resolved.contains_key(&candidate) || self.in_flight.contains(&candidate) {
                continue;
            }
            if !reprobe_missing && self.missing.contains(&candidate) {
                continue;
            }
            let next_bytes = total_bytes.saturating_add(candidate.len());
            if !paths.is_empty()
                && (paths.len() >= MAX_CHECK_PATHS_BATCH
                    || next_bytes > MAX_CHECK_PATHS_TOTAL_BYTES)
            {
                has_more = true;
                break;
            }
            if self.in_flight.insert(candidate.clone()) {
                total_bytes = next_bytes;
                paths.push(candidate);
            }
        }
        if paths.is_empty() {
            return None;
        }
        Some(PathCheckBatch {
            tab_id,
            generation: self.generation,
            paths,
            has_more,
        })
    }

    fn finish_success(
        &mut self,
        generation: u64,
        batch: &[String],
        existing: Vec<ResolvedPathEntry>,
    ) -> bool {
        if self.generation != generation {
            return false;
        }
        let batch_set: HashSet<&str> = batch.iter().map(String::as_str).collect();
        self.in_flight
            .retain(|item| !batch_set.contains(item.as_str()));

        if self.resolved.len().saturating_add(existing.len()) > MAX_CACHED_PATHS {
            self.resolved.clear();
        }
        for entry in existing {
            self.resolved
                .extend(std::iter::once((entry.raw, entry.resolved)));
        }

        if self.missing.len().saturating_add(batch.len()) > MAX_CACHED_PATHS {
            self.missing.clear();
        }
        self.missing.extend(
            batch
                .iter()
                .filter(|raw| !self.resolved.contains_key(raw.as_str()))
                .cloned(),
        );
        self.missing
            .retain(|item| !self.resolved.contains_key(item));
        true
    }

    fn finish_failure(&mut self, generation: u64, batch: &[String]) {
        if self.generation != generation {
            return;
        }
        let batch_set: HashSet<&str> = batch.iter().map(String::as_str).collect();
        self.in_flight
            .retain(|item| !batch_set.contains(item.as_str()));
        if self.pending_tap_open.as_ref().is_some_and(|pending| {
            pending.generation == generation
                && !pending
                    .candidates
                    .iter()
                    .any(|cand| self.in_flight.contains(cand))
        }) {
            self.pending_tap_open = None;
        }
    }

    fn take_ready_probe(
        &mut self,
        generation: u64,
    ) -> Option<(String, CellPos, PendingProbeAction)> {
        let pending = self.pending_tap_open.as_ref()?;
        if pending.generation != generation {
            return None;
        }
        if pending
            .candidates
            .iter()
            .any(|cand| self.resolved.contains_key(cand))
        {
            let ready = self.pending_tap_open.take()?;
            return self
                .tab_id
                .clone()
                .map(|tab_id| (tab_id, ready.pos, ready.action));
        }
        if !pending
            .candidates
            .iter()
            .any(|cand| self.in_flight.contains(cand))
        {
            self.pending_tap_open = None;
        }
        None
    }
}

pub(super) struct PathScanScheduler {
    alive: bool,
    timer: Option<BrowserTimer>,
    canvas_ref: NodeRef<html::Canvas>,
    grid: Rc<RefCell<TermGridState>>,
    set_hovered_url: WriteSignal<Option<String>>,
}

impl PathScanScheduler {
    pub(super) fn new_shared(
        canvas_ref: NodeRef<html::Canvas>,
        grid: Rc<RefCell<TermGridState>>,
        set_hovered_url: WriteSignal<Option<String>>,
    ) -> Rc<RefCell<Self>> {
        let window = web_sys::window();
        Rc::new_cyclic(|scheduler| {
            RefCell::new(Self {
                alive: true,
                timer: window.as_ref().map(|window| {
                    BrowserTimer::new(
                        window,
                        scheduler,
                        |state: &mut Self| state.timer.as_mut(),
                        move |scheduler| {
                            scan_visible_paths(scheduler);
                        },
                    )
                }),
                canvas_ref,
                grid,
                set_hovered_url,
            })
        })
    }

    pub(super) fn schedule(&mut self) {
        if !self.alive {
            return;
        }
        if let Some(timer) = self.timer.as_mut() {
            if timer.is_pending() {
                return;
            }
            if let Err(cause) = timer.arm(PATH_SCAN_INTERVAL_MS) {
                warn_terminal_failure("scheduling terminal path scan", &cause);
            }
        }
    }

    pub(super) fn cancel(&mut self) {
        if let Some(timer) = self.timer.as_mut() {
            timer.cancel();
        }
    }

    pub(super) fn teardown(&mut self) {
        self.alive = false;
        self.cancel();
        self.grid.borrow_mut().path_checks.reset_for_tab(None);
    }
}

pub(super) fn scan_visible_paths(scheduler: &Rc<RefCell<PathScanScheduler>>) {
    let candidates = {
        let sched = scheduler.borrow();
        if !sched.alive {
            return;
        }
        let guard = sched.grid.borrow();
        links::extract_path_candidates(&guard.lines, guard.cols, guard.modes.alt_screen())
    };
    dispatch_path_candidates(scheduler, candidates, false);
}

pub(super) fn probe_candidates(
    scheduler: &Rc<RefCell<PathScanScheduler>>,
    candidates: Vec<String>,
) {
    dispatch_path_candidates(scheduler, candidates, true);
}

pub(super) fn probe_tap_at_cell(
    scheduler: &Rc<RefCell<PathScanScheduler>>,
    pos: CellPos,
    candidates: Vec<String>,
) {
    probe_cell_with_action(scheduler, pos, candidates, PendingProbeAction::OpenLink);
}

pub(super) fn probe_touch_selection_at_cell(
    scheduler: &Rc<RefCell<PathScanScheduler>>,
    pos: CellPos,
    expected_selection: SelectionState,
    candidates: Vec<String>,
) {
    probe_cell_with_action(
        scheduler,
        pos,
        candidates,
        PendingProbeAction::AttachTouchSelection(expected_selection),
    );
}

fn probe_cell_with_action(
    scheduler: &Rc<RefCell<PathScanScheduler>>,
    pos: CellPos,
    candidates: Vec<String>,
    action: PendingProbeAction,
) {
    if candidates.is_empty() {
        return;
    }
    {
        let sched = scheduler.borrow();
        if !sched.alive {
            return;
        }
        sched
            .grid
            .borrow_mut()
            .path_checks
            .arm_pending_probe(pos, candidates.clone(), action);
    }
    dispatch_path_candidates(scheduler, candidates, true);
}

fn dispatch_path_candidates(
    scheduler: &Rc<RefCell<PathScanScheduler>>,
    candidates: Vec<String>,
    reprobe_missing: bool,
) {
    if candidates.is_empty() {
        return;
    }
    let pending = {
        let sched = scheduler.borrow();
        if !sched.alive {
            return;
        }
        let mut guard = sched.grid.borrow_mut();
        guard.path_checks.take_uncached(candidates, reprobe_missing)
    };
    let Some(batch) = pending else {
        return;
    };

    let scheduler_rc = Rc::clone(scheduler);
    spawn_local(async move {
        let response = api::check_tab_paths(&batch.tab_id, batch.paths.clone()).await;
        let (canvas_ref, grid, set_hovered_url) = {
            let sched = scheduler_rc.borrow();
            if !sched.alive || sched.set_hovered_url.is_disposed() || sched.canvas_ref.is_disposed()
            {
                return;
            }
            (
                sched.canvas_ref,
                Rc::clone(&sched.grid),
                sched.set_hovered_url,
            )
        };
        let (needs_paint, schedule_more, ready_open) = {
            let mut guard = grid.borrow_mut();
            if let Ok(result) = response {
                let applied = guard.path_checks.finish_success(
                    batch.generation,
                    &batch.paths,
                    result.existing,
                );
                if applied {
                    let mut paint =
                        if let HoverUpdate::Changed(updated) = compute_next_hovered_link(&guard) {
                            apply_hovered_link_update(&mut guard, set_hovered_url, updated);
                            true
                        } else {
                            false
                        };
                    let open = match guard.path_checks.take_ready_probe(batch.generation) {
                        Some((tab_id, pos, PendingProbeAction::OpenLink)) => {
                            find_interactive_link_at(&guard, pos).map(|hit| (tab_id, hit.target))
                        }
                        Some((_, pos, PendingProbeAction::AttachTouchSelection(expected))) => {
                            if guard.selection == Some(expected)
                                && let Some(hit) = find_interactive_link_at(&guard, pos)
                                && let Some((start, end)) = link_hit_bounds(&hit)
                            {
                                guard.touch.update_selecting_bounds(start, end);
                                if touch_selection::select_link_range(
                                    &mut guard, start, end, hit.target,
                                ) {
                                    paint = true;
                                }
                            }
                            None
                        }
                        None => None,
                    };
                    (paint, batch.has_more, open)
                } else {
                    (false, false, None)
                }
            } else {
                guard
                    .path_checks
                    .finish_failure(batch.generation, &batch.paths);
                (false, false, None)
            }
        };
        if needs_paint
            && !canvas_ref.is_disposed()
            && let Some(canvas) = canvas_ref.try_get_untracked().flatten()
        {
            paint_canvas(&canvas, &grid.borrow());
        }
        if let Some((tab_id, target)) = ready_open {
            open_link_target(&target, Some(&tab_id));
        }
        if schedule_more {
            scheduler_rc.borrow_mut().schedule();
        }
    });
}
