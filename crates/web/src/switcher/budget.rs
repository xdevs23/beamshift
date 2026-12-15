// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Document, Element, HtmlElement, ResizeObserver};

use super::SwitcherCtx;
use crate::dom_events::ViewportMetrics;
use crate::float_convert::float_to_u32;

const FLOOR_GAP_PX: f64 = 10.0;
const FLOOR_SELECTOR: &str = "[data-switcher-floor]";
const SCROLLER_SELECTOR: &str = "[data-fit-scroller]";
const ROW_SELECTOR: &str = "[data-fit-row]";
const MORE_SELECTOR: &str = "[data-fit-more]";
const MAX_HEIGHT_VARIABLE: &str = "--switcher-max-h";
const STARTING_ROWS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowBudget {
    pub projects: usize,
    pub sessions: usize,
}

impl RowBudget {
    pub const STARTING: Self = Self {
        projects: STARTING_ROWS,
        sessions: STARTING_ROWS,
    };

    const fn get(self, kind: RowKind) -> usize {
        match kind {
            RowKind::Projects => self.projects,
            RowKind::Sessions => self.sessions,
        }
    }

    const fn with(self, kind: RowKind, rows: usize) -> Self {
        match kind {
            RowKind::Projects => Self {
                projects: rows,
                ..self
            },
            RowKind::Sessions => Self {
                sessions: rows,
                ..self
            },
        }
    }

    fn row_count(self) -> i64 {
        count_as_i64(self.projects).saturating_add(count_as_i64(self.sessions))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Projects,
    Sessions,
}

#[derive(Debug, Clone, Copy)]
struct RowMetrics {
    available: i64,
    fixed: i64,
    row: i64,
    more: i64,
}

impl RowMetrics {
    fn fits(self, budget: RowBudget, totals: RowBudget) -> bool {
        let more_rows = [RowKind::Projects, RowKind::Sessions]
            .into_iter()
            .filter(|kind| budget.get(*kind) < totals.get(*kind))
            .count();
        let content = self
            .fixed
            .saturating_add(budget.row_count().saturating_mul(self.row))
            .saturating_add(count_as_i64(more_rows).saturating_mul(self.more));
        content <= self.available
    }
}

pub struct FloorResizeObserver {
    handle: (ResizeObserver, Closure<dyn FnMut(js_sys::Array)>),
}

impl FloorResizeObserver {
    pub fn new(on_resize: impl Fn() + 'static) -> Option<Self> {
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |_: js_sys::Array| {
            on_resize();
        });
        let observer = match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => observer,
            Err(error) => {
                leptos::logging::warn!("could not observe switcher floor size: {error:?}");
                return None;
            }
        };
        let watcher = Self {
            handle: (observer, callback),
        };
        watcher.sync_targets();
        Some(watcher)
    }

    pub fn sync_targets(&self) {
        self.handle.0.disconnect();
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        for element in floor_elements(&document) {
            self.handle.0.observe(&element);
        }
    }
}

impl Drop for FloorResizeObserver {
    fn drop(&mut self) {
        self.handle.0.disconnect();
    }
}

pub fn fit_switcher(root: &HtmlElement, fits_main: bool, ctx: SwitcherCtx) {
    if !is_rendered(root) {
        return;
    }
    let Some(viewport) = ctx.viewport.try_metrics_untracked() else {
        return;
    };
    let available = available_height(root, viewport);
    if let Err(error) = root
        .style()
        .set_property(MAX_HEIGHT_VARIABLE, &format!("{available}px"))
    {
        leptos::logging::warn!("could not size the switcher: {error:?}");
    }
    if !fits_main {
        return;
    }
    let Some(projects) = ctx.projects.try_with_untracked(Vec::len) else {
        return;
    };
    let Some(sessions) = ctx.sessions.try_with_untracked(Vec::len) else {
        return;
    };
    let totals = RowBudget { projects, sessions };
    if let Some(metrics) = measure_rows(root, available) {
        let next = fit_budget(totals, metrics);
        if let Some(current) = ctx.budget.try_get_untracked()
            && current != next
        {
            ctx.budget.set(next);
        }
    }
}

fn available_height(root: &HtmlElement, viewport: ViewportMetrics) -> i64 {
    let floor_tops = web_sys::window()
        .and_then(|window| window.document())
        .map_or_else(Vec::new, |document| floor_elements(&document))
        .into_iter()
        .map(|floor| floor.get_bounding_client_rect())
        .filter(|rect| rect.height() > 0.0)
        .map(|rect| rect.top());
    compute_available_height(viewport, floor_tops, root.get_bounding_client_rect().top())
}

fn floor_elements(document: &Document) -> Vec<Element> {
    let Ok(nodes) = document.query_selector_all(FLOOR_SELECTOR) else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|index| nodes.item(index))
        .filter_map(|node| node.dyn_into::<Element>().ok())
        .collect()
}

fn compute_available_height(
    viewport: ViewportMetrics,
    floor_tops: impl IntoIterator<Item = f64>,
    root_top: f64,
) -> i64 {
    let floor_top = floor_tops
        .into_iter()
        .filter(|top| top.is_finite())
        .fold(viewport.visual_bottom, f64::min);
    i64::from(float_to_u32(floor_top - FLOOR_GAP_PX - root_top))
}

fn measure_rows(root: &HtmlElement, available: i64) -> Option<RowMetrics> {
    let scroller = root
        .query_selector(SCROLLER_SELECTOR)
        .ok()
        .flatten()?
        .dyn_into::<HtmlElement>()
        .ok()?;
    let rows = element_heights(&scroller, ROW_SELECTOR);
    let more_rows = element_heights(&scroller, MORE_SELECTOR);
    let row = rows.iter().copied().max()?;
    let chrome = i64::from(root.offset_height()) - i64::from(scroller.client_height());
    let measured: i64 = rows.iter().chain(more_rows.iter()).sum();
    Some(RowMetrics {
        available: available - chrome,
        fixed: i64::from(scroller.scroll_height()) - measured,
        row,
        more: more_rows.iter().copied().max().unwrap_or(row),
    })
}

fn element_heights(container: &Element, selector: &str) -> Vec<i64> {
    let Ok(nodes) = container.query_selector_all(selector) else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|index| nodes.item(index))
        .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
        .map(|element| i64::from(element.offset_height()))
        .collect()
}

fn fit_budget(totals: RowBudget, metrics: RowMetrics) -> RowBudget {
    let mut budget = RowBudget {
        projects: totals.projects.min(STARTING_ROWS),
        sessions: totals.sessions.min(STARTING_ROWS),
    };
    while !metrics.fits(budget, totals) && (budget.projects > 1 || budget.sessions > 1) {
        let kind = if budget.projects >= budget.sessions {
            RowKind::Projects
        } else {
            RowKind::Sessions
        };
        budget = budget.with(kind, budget.get(kind) - 1);
    }
    loop {
        let order = if budget.projects <= budget.sessions {
            [RowKind::Projects, RowKind::Sessions]
        } else {
            [RowKind::Sessions, RowKind::Projects]
        };
        let grown = order
            .into_iter()
            .filter(|kind| budget.get(*kind) < totals.get(*kind))
            .map(|kind| budget.with(kind, budget.get(kind) + 1))
            .find(|candidate| metrics.fits(*candidate, totals));
        match grown {
            Some(candidate) => budget = candidate,
            None => return budget,
        }
    }
}

pub fn is_rendered(element: &Element) -> bool {
    let rect = element.get_bounding_client_rect();
    rect.width() > 0.0 || rect.height() > 0.0
}

fn count_as_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{RowBudget, RowMetrics, compute_available_height, fit_budget};
    use crate::dom_events::compute_viewport_metrics;

    #[test]
    fn tight_budget_when_keyboard_open_expands_when_keyboard_closes() {
        let root_top = 60.0;
        let totals = RowBudget {
            projects: 5,
            sessions: 5,
        };
        let chrome = 65;

        let kb_open_available = compute_available_height(
            compute_viewport_metrics(844.0, Some((0.0, 460.0))),
            [320.0],
            root_top,
        );
        assert_eq!(kb_open_available, 250);

        let kb_open_budget = fit_budget(
            totals,
            RowMetrics {
                available: kb_open_available - chrome,
                fixed: 57,
                row: 44,
                more: 36,
            },
        );
        assert_eq!(
            kb_open_budget,
            RowBudget {
                projects: 1,
                sessions: 1,
            }
        );

        let kb_closed_available = compute_available_height(
            compute_viewport_metrics(844.0, Some((0.0, 844.0))),
            [780.0],
            root_top,
        );
        assert_eq!(kb_closed_available, 710);

        let kb_closed_budget = fit_budget(
            totals,
            RowMetrics {
                available: kb_closed_available - chrome,
                fixed: 57,
                row: 44,
                more: 36,
            },
        );
        assert_eq!(
            kb_closed_budget,
            RowBudget {
                projects: 5,
                sessions: 5,
            }
        );
    }

    #[test]
    fn accounts_for_scrolled_visual_viewport_and_clamps_to_inner_height() {
        let scrolled = compute_available_height(
            compute_viewport_metrics(844.0, Some((40.0, 500.0))),
            [],
            60.0,
        );
        assert_eq!(scrolled, 470);

        let overscrolled = compute_available_height(
            compute_viewport_metrics(844.0, Some((400.0, 500.0))),
            [],
            60.0,
        );
        assert_eq!(overscrolled, 774);
    }

    #[test]
    fn falls_back_to_viewport_bottom_without_floor_and_clamps_negative_space() {
        let without_floor_or_vv =
            compute_available_height(compute_viewport_metrics(800.0, None), [], 60.0);
        assert_eq!(without_floor_or_vv, 730);

        let hidden_floor_with_kb = compute_available_height(
            compute_viewport_metrics(844.0, Some((0.0, 500.0))),
            [],
            60.0,
        );
        assert_eq!(hidden_floor_with_kb, 430);

        let multiple_floors = compute_available_height(
            compute_viewport_metrics(844.0, Some((0.0, 844.0))),
            [780.0, 620.0, f64::NAN],
            60.0,
        );
        assert_eq!(multiple_floors, 550);

        let cramped = compute_available_height(
            compute_viewport_metrics(844.0, Some((0.0, 50.0))),
            [40.0],
            60.0,
        );
        assert_eq!(cramped, 0);
    }
}
