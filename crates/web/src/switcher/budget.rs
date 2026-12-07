// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement};

use super::SwitcherCtx;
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

pub fn fit_switcher(root: &HtmlElement, fits_main: bool, ctx: SwitcherCtx) {
    if !is_rendered(root) {
        return;
    }
    let available = available_height(root);
    if let Err(error) = root
        .style()
        .set_property(MAX_HEIGHT_VARIABLE, &format!("{available}px"))
    {
        leptos::logging::warn!("could not size the switcher: {error:?}");
    }
    if !fits_main {
        return;
    }
    let totals = RowBudget {
        projects: ctx.projects.with_untracked(Vec::len),
        sessions: ctx.sessions.with_untracked(Vec::len),
    };
    if let Some(metrics) = measure_rows(root, available) {
        ctx.budget.set(fit_budget(totals, metrics));
    }
}

fn available_height(root: &HtmlElement) -> i64 {
    let Some(window) = web_sys::window() else {
        return 0;
    };
    let viewport_bottom = window
        .inner_height()
        .ok()
        .and_then(|value| value.as_f64())
        .unwrap_or_default();
    let floor_top = window
        .document()
        .and_then(|document| document.query_selector_all(FLOOR_SELECTOR).ok())
        .map_or(viewport_bottom, |nodes| {
            (0..nodes.length())
                .filter_map(|index| nodes.item(index))
                .filter_map(|node| node.dyn_into::<Element>().ok())
                .map(|floor| floor.get_bounding_client_rect())
                .filter(|rect| rect.height() > 0.0)
                .map(|rect| rect.top())
                .fold(viewport_bottom, f64::min)
        });
    let top = root.get_bounding_client_rect().top();
    i64::from(float_to_u32(floor_top - FLOOR_GAP_PX - top))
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
    element.get_bounding_client_rect().height() > 0.0
}

fn count_as_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}
