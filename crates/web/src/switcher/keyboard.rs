// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, HtmlElement, HtmlInputElement, KeyboardEvent};

use super::{SwitcherCtx, SwitcherPane};
use crate::board_draft_modal::focus_element;

const NAV_ITEM: &str = "[data-nav]";
const FILTER_INPUT: &str = "[data-filter]";
const FILTER_RESULTS: &str = "[data-filter-results]";

pub fn handle_switcher_key(event: &KeyboardEvent, root: &HtmlElement, ctx: SwitcherCtx) {
    if let Some(action) = list_key_action(event) {
        perform_list_key_action(action, event, root);
        return;
    }
    let filter = focused_filter_input(event);
    let pane = ctx.pane.with_untracked(|view| view.pane.clone());
    let key = event.key();
    let returns_back = key == "Backspace"
        && pane != SwitcherPane::Main
        && filter.as_ref().is_none_or(|input| input.value().is_empty());
    if returns_back {
        event.prevent_default();
        ctx.go_back();
        return;
    }
    if filter.is_none()
        && key.len() == 1
        && key.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(pane, SwitcherPane::ChooseHarness(_))
        && let Some(option) = root
            .query_selector(&format!("[data-shortcut=\"{key}\"]"))
            .ok()
            .flatten()
            .and_then(|element| as_html_element(&element))
    {
        event.prevent_default();
        option.click();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKeyAction {
    Focus(FocusStep),
    ActivateFirstResult,
}

pub fn list_key_action(event: &KeyboardEvent) -> Option<ListKeyAction> {
    match event.key().as_str() {
        "ArrowDown" => Some(ListKeyAction::Focus(FocusStep::Next)),
        "ArrowUp" => Some(ListKeyAction::Focus(FocusStep::Previous)),
        "Enter" if focused_filter_input(event).is_some() => {
            Some(ListKeyAction::ActivateFirstResult)
        }
        _ => None,
    }
}

pub fn perform_list_key_action(
    action: ListKeyAction,
    event: &KeyboardEvent,
    container: &HtmlElement,
) {
    event.prevent_default();
    match action {
        ListKeyAction::Focus(step) => move_focus(container, step),
        ListKeyAction::ActivateFirstResult => {
            if let Some(first) = container
                .query_selector(FILTER_RESULTS)
                .ok()
                .flatten()
                .and_then(|results| visible_nav_items(&results).into_iter().next())
            {
                first.click();
            }
        }
    }
}

pub fn focus_nav_item(container: &Element, index: usize) {
    if let Some(item) = visible_nav_items(container).get(index) {
        focus_element(item);
    }
}

pub fn as_html_element(element: &Element) -> Option<HtmlElement> {
    element.dyn_ref::<HtmlElement>().cloned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusStep {
    Next,
    Previous,
}

fn move_focus(container: &HtmlElement, step: FocusStep) {
    let items = visible_nav_items(container);
    let focused = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element());
    let position = focused.and_then(|active| {
        items.iter().position(|item| {
            let element: &Element = item;
            element == &active
        })
    });
    let filter = container
        .query_selector(FILTER_INPUT)
        .ok()
        .flatten()
        .and_then(|element| as_html_element(&element));
    let target = match (position, step) {
        (None, FocusStep::Next) => items.first().cloned(),
        (None, FocusStep::Previous) => items.last().cloned(),
        (Some(0), FocusStep::Previous) => filter.or_else(|| items.last().cloned()),
        (Some(index), FocusStep::Previous) => items.get(index - 1).cloned(),
        (Some(index), FocusStep::Next) => items.get(index + 1).or_else(|| items.first()).cloned(),
    };
    if let Some(element) = target {
        focus_element(&element);
    }
}

fn visible_nav_items(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(NAV_ITEM) else {
        return Vec::new();
    };
    (0..nodes.length())
        .filter_map(|index| nodes.item(index))
        .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
        .filter(|element| element.get_bounding_client_rect().height() > 0.0)
        .collect()
}

fn focused_filter_input(event: &KeyboardEvent) -> Option<HtmlInputElement> {
    event
        .target()
        .and_then(|target| target.dyn_into::<HtmlInputElement>().ok())
        .filter(|input| input.has_attribute("data-filter"))
}
