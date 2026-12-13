// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::mem;
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    Element, Event, FocusOptions, HtmlCanvasElement, HtmlElement, KeyboardEvent, MouseEvent,
    PointerEvent,
};

use crate::clipboard::{self, BrowserClipboard};
use crate::icons::{IconCheck, IconClipboardPaste, IconCopy, IconLink, IconLoaderCircle};
use crate::links::{LinkHit, LinkTarget};
use crate::styles::POP_SHEET;

use super::link_copy::{
    LinkCopyController, LinkCopyState, show_paste_failure, show_terminal_toast,
};
use super::{
    AttachedEventListener, CELL_HEIGHT_PX, LiveTermConn, TermGridState, send_pasted_text,
    warn_terminal_failure,
};

const MENU_BAR_HEIGHT_PX: f64 = 44.0;
const MENU_BAR_GAP_PX: f64 = 8.0;
const MENU_COPIED_DISMISS_MS: i32 = 650;

const MENU_BUTTON_BASE: &str = "h-full px-[11px] inline-flex items-center gap-[7px] whitespace-nowrap rounded-[9px] text-[13px] font-medium transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus";
const MENU_BUTTON_IDLE: &str = "text-text-strong hover:bg-hover active:bg-active";
const MENU_BUTTON_LOADING: &str = "text-text-muted";
const MENU_BUTTON_COPIED: &str = "text-done bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)]";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct LinkContextMenuState {
    pub(super) target: LinkTarget,
    left_px: f64,
    top_px: f64,
}

impl LinkContextMenuState {
    pub(super) fn from_context_event(
        canvas: &HtmlCanvasElement,
        client_x: i32,
        hit: &LinkHit,
        fallback_row: u16,
    ) -> Self {
        let rect = canvas.get_bounding_client_rect();
        let width = rect.width().max(1.0);
        let left_px = (f64::from(client_x) - rect.left()).clamp(0.0, width);
        let top_row = hit.segments.first().map_or(fallback_row, |seg| seg.row);
        let bottom_row = hit.segments.last().map_or(fallback_row, |seg| seg.row);
        let row_top = f64::from(top_row) * CELL_HEIGHT_PX;
        let row_bottom = (f64::from(bottom_row) + 1.0) * CELL_HEIGHT_PX;
        let top_px = if row_top >= MENU_BAR_HEIGHT_PX + MENU_BAR_GAP_PX {
            row_top - MENU_BAR_GAP_PX - MENU_BAR_HEIGHT_PX
        } else {
            row_bottom + MENU_BAR_GAP_PX
        };
        Self {
            target: hit.target.clone(),
            left_px,
            top_px,
        }
    }
}

#[derive(Clone, Copy)]
struct LinkContextActions {
    menu: RwSignal<Option<LinkContextMenuState>>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    clipboard: StoredValue<Rc<BrowserClipboard>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    pasting: StoredValue<bool, LocalStorage>,
    link_copy: LinkCopyController,
    on_toast: Callback<(String, bool)>,
}

impl LinkContextActions {
    fn dismiss(self) {
        if !self.menu.is_disposed() {
            self.menu.set(None);
        }
    }

    fn copy_text(self) {
        let Some(text) = self
            .menu
            .with_untracked(|current| current.as_ref().map(|item| item.target.display_label()))
        else {
            return;
        };
        if self
            .clipboard
            .try_with_value(|cb| cb.clear_capture())
            .is_none()
        {
            return;
        }
        self.dismiss();
        let on_toast = self.on_toast;
        spawn_local(async move {
            let Some(window) = web_sys::window() else {
                return;
            };
            match clipboard::write_text_to_clipboard(&window, &text).await {
                Ok(()) => show_terminal_toast(on_toast, "Copied", false),
                Err(failure) => {
                    failure.report();
                    show_terminal_toast(on_toast, "Copy failed", true);
                }
            }
        });
    }

    fn paste_text(self) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some((grid_rc, conn_rc)) = self.grid.try_get_value().zip(self.conn.try_get_value())
        else {
            return;
        };
        let Some(pasting_tab) = self.tab_id.try_get_untracked() else {
            return;
        };
        let already_pasting = self
            .pasting
            .try_update_value(|flag| mem::replace(flag, true))
            .unwrap_or(true);
        if already_pasting {
            return;
        }
        let pending = match clipboard::start_clipboard_text_read(&window) {
            Ok(pending) => pending,
            Err(failure) => {
                self.pasting.set_value(false);
                show_paste_failure(self.on_toast, &failure);
                return;
            }
        };
        self.dismiss();
        let tab_id = self.tab_id;
        let pasting = self.pasting;
        let on_toast = self.on_toast;
        spawn_local(async move {
            match pending.finish().await {
                Ok(text) if text.is_empty() => {
                    show_terminal_toast(on_toast, "Clipboard is empty", false);
                }
                Ok(text) => {
                    if tab_id.try_get_untracked().as_ref() != Some(&pasting_tab) {
                        web_sys::console::debug_1(&JsValue::from_str(
                            "terminal: dropped a paste because the active tab changed",
                        ));
                    } else if !send_pasted_text(&grid_rc, &conn_rc, text) {
                        show_terminal_toast(on_toast, "Terminal disconnected", true);
                    }
                }
                Err(failure) => show_paste_failure(on_toast, &failure),
            }
            if !pasting.is_disposed() {
                pasting.set_value(false);
            }
        });
    }

    fn copy_link(self) {
        let Some(target) = self
            .menu
            .with_untracked(|current| current.as_ref().map(|item| item.target.clone()))
        else {
            return;
        };
        self.link_copy.copy_link(
            target,
            self.clipboard,
            self.tab_id,
            self.on_toast,
            MENU_COPIED_DISMISS_MS,
        );
    }
}

#[component]
pub(super) fn LinkContextMenuOverlay(
    menu: RwSignal<Option<LinkContextMenuState>>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    clipboard: StoredValue<Rc<BrowserClipboard>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    view! {
        <Show when=move || menu.with(Option::is_some)>
            <LinkContextMenuSurface
                menu=menu
                grid=grid
                conn=conn
                clipboard=clipboard
                tab_id=tab_id
                on_toast=on_toast
            />
        </Show>
    }
}

#[component]
fn LinkContextMenuSurface(
    menu: RwSignal<Option<LinkContextMenuState>>,
    grid: StoredValue<Rc<RefCell<TermGridState>>, LocalStorage>,
    conn: StoredValue<Rc<RefCell<Option<LiveTermConn>>>, LocalStorage>,
    clipboard: StoredValue<Rc<BrowserClipboard>, LocalStorage>,
    tab_id: Memo<Option<String>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let dismiss = Callback::new(move |()| {
        if !menu.is_disposed() {
            menu.set(None);
        }
    });
    let link_copy = LinkCopyController::new(Some(dismiss));
    let actions = LinkContextActions {
        menu,
        grid,
        conn,
        clipboard,
        tab_id,
        pasting: StoredValue::new_local(false),
        link_copy,
        on_toast,
    };

    let bar_ref = NodeRef::<html::Div>::new();
    let reset_on_change = Effect::new(move |_| {
        menu.track();
        link_copy.reset();
        if let Some(bar) = bar_ref.get() {
            focus_toolbar_button(&bar, ToolbarFocusMove::First);
        }
    });
    on_cleanup(move || reset_on_change.stop());

    install_dismiss_listeners(menu);

    let bar_class = format!(
        "{POP_SHEET} absolute left-[var(--ctx-x)] top-[var(--ctx-y)] h-[44px] translate-x-[clamp(calc(8px_-_var(--ctx-x)),-50%,calc(100cqw_-_var(--ctx-x)_-_100%_-_8px))] translate-y-[clamp(calc(8px_-_var(--ctx-y)),0px,calc(100cqh_-_var(--ctx-y)_-_100%_-_8px))] p-1 flex items-center gap-0.5 pointer-events-auto touch-manipulation z-20"
    );
    let link_btn_class = move || {
        let variant = match link_copy.state() {
            LinkCopyState::Idle => MENU_BUTTON_IDLE,
            LinkCopyState::Loading => MENU_BUTTON_LOADING,
            LinkCopyState::Copied => MENU_BUTTON_COPIED,
        };
        format!("{MENU_BUTTON_BASE} {variant}")
    };
    let action_cls = format!("{MENU_BUTTON_BASE} {MENU_BUTTON_IDLE}");

    view! {
        <div
            class="absolute inset-0 pointer-events-none z-20 [container-type:size]"
            style:--ctx-x=move || {
                menu.with(|current| {
                    current
                        .as_ref()
                        .map(|item| format!("{:.2}px", item.left_px))
                        .unwrap_or_default()
                })
            }
            style:--ctx-y=move || {
                menu.with(|current| {
                    current
                        .as_ref()
                        .map(|item| format!("{:.2}px", item.top_px))
                        .unwrap_or_default()
                })
            }
        >
            <div
                node_ref=bar_ref
                class=bar_class
                role="toolbar"
                aria-label="Link actions"
                on:keydown=move |event| handle_toolbar_keydown(&event, bar_ref)
                on:pointerdown=|event: PointerEvent| {
                    event.prevent_default();
                    event.stop_propagation();
                }
                on:mousedown=|event: MouseEvent| {
                    event.prevent_default();
                    event.stop_propagation();
                }
                on:click=|event: MouseEvent| event.stop_propagation()
                on:contextmenu=|event: MouseEvent| event.prevent_default()
            >
                <button
                    type="button"
                    class=action_cls.clone()
                    on:click=move |_| actions.copy_text()
                >
                    <IconCopy />
                    <span>"Copy"</span>
                </button>
                <button
                    type="button"
                    class=action_cls
                    on:click=move |_| actions.paste_text()
                >
                    <IconClipboardPaste />
                    <span>"Paste"</span>
                </button>
                <span class="w-px h-[22px] flex-none bg-divider mx-0.5" aria-hidden="true"></span>
                <button
                    type="button"
                    class=link_btn_class
                    disabled=move || link_copy.state() == LinkCopyState::Loading
                    on:click=move |_| actions.copy_link()
                >
                    {move || match link_copy.state() {
                        LinkCopyState::Idle => view! {
                            <IconLink />
                            <span>"Copy link"</span>
                        }
                        .into_any(),
                        LinkCopyState::Loading => view! {
                            <IconLoaderCircle class="motion-safe:animate-spin" />
                            <span>"Minting..."</span>
                        }
                        .into_any(),
                        LinkCopyState::Copied => view! {
                            <IconCheck />
                            <span>"Copied"</span>
                        }
                        .into_any(),
                    }}
                </button>
            </div>
        </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolbarFocusMove {
    First,
    Last,
    Previous,
    Next,
}

fn handle_toolbar_keydown(event: &KeyboardEvent, bar_ref: NodeRef<html::Div>) {
    let direction = match event.key().as_str() {
        "ArrowRight" => ToolbarFocusMove::Next,
        "ArrowLeft" => ToolbarFocusMove::Previous,
        "Home" => ToolbarFocusMove::First,
        "End" => ToolbarFocusMove::Last,
        _ => return,
    };
    event.prevent_default();
    event.stop_propagation();
    if let Some(bar) = bar_ref.try_get_untracked().flatten() {
        focus_toolbar_button(&bar, direction);
    }
}

fn focus_toolbar_button(bar: &Element, direction: ToolbarFocusMove) {
    let Ok(nodes) = bar.query_selector_all("button:not(:disabled)") else {
        return;
    };
    let buttons: Vec<HtmlElement> = (0..nodes.length())
        .filter_map(|index| nodes.item(index))
        .filter_map(|node| node.dyn_into::<HtmlElement>().ok())
        .collect();
    if buttons.is_empty() {
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element());
    let current = active.and_then(|focused| {
        buttons.iter().position(|button| {
            let element: &Element = button;
            element == &focused
        })
    });
    let target = match direction {
        ToolbarFocusMove::First => buttons.first(),
        ToolbarFocusMove::Last => buttons.last(),
        ToolbarFocusMove::Next => match current {
            Some(index) => buttons.get((index + 1) % buttons.len()),
            None => buttons.first(),
        },
        ToolbarFocusMove::Previous => match current {
            Some(0) | None => buttons.last(),
            Some(index) => buttons.get(index - 1),
        },
    };
    if let Some(button) = target {
        let options = FocusOptions::new();
        options.set_prevent_scroll(true);
        if let Err(cause) = button.focus_with_options(&options) {
            warn_terminal_failure("focusing link context menu button", &cause);
        }
    }
}

fn install_dismiss_listeners(menu: RwSignal<Option<LinkContextMenuState>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let target: web_sys::EventTarget = window.into();

    let on_pointerdown = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        if !menu.is_disposed() {
            menu.set(None);
        }
    }));
    let on_keydown = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if let Some(key_event) = event.dyn_ref::<KeyboardEvent>()
            && key_event.key() == "Escape"
            && !menu.is_disposed()
            && menu.with_untracked(Option::is_some)
        {
            key_event.prevent_default();
            key_event.stop_propagation();
            menu.set(None);
        }
    }));

    let mut attached = Vec::new();
    if let Some(listener) =
        AttachedEventListener::attach(target.clone(), "pointerdown", &on_pointerdown)
    {
        attached.push(listener);
    }
    if let Some(listener) = AttachedEventListener::attach_capture(target, "keydown", &on_keydown) {
        attached.push(listener);
    }
    let stored = StoredValue::new_local(attached);
    on_cleanup(move || stored.dispose());
}
