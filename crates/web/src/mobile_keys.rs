// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use web_sys::PointerEvent;

use crate::icons::{IconArrowDown, IconArrowLeft, IconArrowRight, IconArrowUp, IconKeyboard};

const SWIPE_ACTIVATE_PX: f64 = 10.0;
const SWIPE_COLLAPSE_PX: f64 = 56.0;
const SWIPE_FADE_SPAN_PX: f64 = 240.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileExtraKey {
    Escape,
    Tab,
    Home,
    ArrowUp,
    End,
    PageUp,
    Ctrl,
    Alt,
    ArrowLeft,
    ArrowDown,
    ArrowRight,
    PageDown,
}

impl MobileExtraKey {
    pub const fn dom_key(self) -> Option<&'static str> {
        match self {
            Self::Escape => Some("Escape"),
            Self::Tab => Some("Tab"),
            Self::Home => Some("Home"),
            Self::ArrowUp => Some("ArrowUp"),
            Self::End => Some("End"),
            Self::PageUp => Some("PageUp"),
            Self::ArrowLeft => Some("ArrowLeft"),
            Self::ArrowDown => Some("ArrowDown"),
            Self::ArrowRight => Some("ArrowRight"),
            Self::PageDown => Some("PageDown"),
            Self::Ctrl | Self::Alt => None,
        }
    }

    const fn aria_label(self) -> &'static str {
        match self {
            Self::Escape => "Escape",
            Self::Tab => "Tab",
            Self::Home => "Home",
            Self::ArrowUp => "Arrow Up",
            Self::End => "End",
            Self::PageUp => "Page Up",
            Self::Ctrl => "Control modifier",
            Self::Alt => "Alt modifier",
            Self::ArrowLeft => "Arrow Left",
            Self::ArrowDown => "Arrow Down",
            Self::ArrowRight => "Arrow Right",
            Self::PageDown => "Page Down",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierFlags {
    pub ctrl: bool,
    pub alt: bool,
}

impl ModifierFlags {
    pub const fn any(self) -> bool {
        self.ctrl || self.alt
    }
}

#[derive(Clone, Copy)]
pub struct MobileModifiers {
    ctrl: ReadSignal<bool>,
    set_ctrl: WriteSignal<bool>,
    alt: ReadSignal<bool>,
    set_alt: WriteSignal<bool>,
}

impl MobileModifiers {
    pub fn new() -> Self {
        let (ctrl, set_ctrl) = signal(false);
        let (alt, set_alt) = signal(false);
        Self {
            ctrl,
            set_ctrl,
            alt,
            set_alt,
        }
    }

    pub fn ctrl(self) -> bool {
        self.ctrl.get()
    }

    pub fn alt(self) -> bool {
        self.alt.get()
    }

    pub fn peek(self) -> ModifierFlags {
        ModifierFlags {
            ctrl: self.ctrl.get_untracked(),
            alt: self.alt.get_untracked(),
        }
    }

    pub fn take(self) -> ModifierFlags {
        let flags = self.peek();
        if flags.ctrl {
            self.set_ctrl.set(false);
        }
        if flags.alt {
            self.set_alt.set(false);
        }
        flags
    }

    pub fn toggle_ctrl(self) {
        self.set_ctrl.update(|active| *active = !*active);
    }

    pub fn toggle_alt(self) {
        self.set_alt.update(|active| *active = !*active);
    }

    pub fn clear(self) {
        if self.ctrl.get_untracked() {
            self.set_ctrl.set(false);
        }
        if self.alt.get_untracked() {
            self.set_alt.set(false);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct SwipeTrack {
    pointer_id: Option<i32>,
    start_x: f64,
    start_y: f64,
    drag_x: f64,
    dragging: bool,
    suppress_click: bool,
}

const KEY_BASE_CLS: &str = "relative h-[44px] bg-surface hover:bg-surface-hi active:bg-active text-text hover:text-text-strong text-xs font-medium grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";
const MOD_IDLE_CLS: &str = "relative h-[44px] bg-surface hover:bg-surface-hi active:bg-active text-text-strong text-xs font-semibold grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";
const MOD_ACTIVE_CLS: &str = "relative h-[44px] bg-brand text-on-brand text-xs font-semibold grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";

const ROW_KEYS: [MobileExtraKey; 12] = [
    MobileExtraKey::Escape,
    MobileExtraKey::Tab,
    MobileExtraKey::Home,
    MobileExtraKey::ArrowUp,
    MobileExtraKey::End,
    MobileExtraKey::PageUp,
    MobileExtraKey::Ctrl,
    MobileExtraKey::Alt,
    MobileExtraKey::ArrowLeft,
    MobileExtraKey::ArrowDown,
    MobileExtraKey::ArrowRight,
    MobileExtraKey::PageDown,
];

#[component]
pub fn MobileKeysBar(
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    set_collapsed: WriteSignal<bool>,
    on_key: Callback<MobileExtraKey>,
) -> impl IntoView {
    let rail_ref = NodeRef::<html::Div>::new();
    let swipe = StoredValue::new_local(Rc::new(Cell::new(SwipeTrack::default())));
    let (dragging, set_dragging) = signal(false);

    let press_key = move |key: MobileExtraKey| {
        if consume_suppressed_click(swipe) {
            return;
        }
        on_key.run(key);
    };

    view! {
        <div
            class=move || {
                let height = if collapsed.get() { "h-[54px]" } else { "h-[90px]" };
                format!(
                    "hidden max-md:block [@media(pointer:coarse)]:block flex-none relative overflow-hidden bg-term-bg transition-[height] duration-200 ease-out motion-reduce:transition-none {height}"
                )
            }
            on:mousedown=move |event| {
                event.prevent_default();
                event.stop_propagation();
            }
            on:click=move |event| event.stop_propagation()
        >
            <div
                node_ref=rail_ref
                role="toolbar"
                aria-label="Terminal extra keys"
                class=move || {
                    let motion = if dragging.get() {
                        "translate-x-[var(--rail-x,0px)] opacity-[var(--rail-opacity,1)]"
                    } else if collapsed.get() {
                        "-translate-x-full opacity-0 pointer-events-none transition-[transform,opacity] duration-200 ease-out motion-reduce:transition-none"
                    } else {
                        "translate-x-0 opacity-100 transition-[transform,opacity] duration-200 ease-out motion-reduce:transition-none"
                    };
                    format!(
                        "absolute inset-x-0 bottom-0 h-[90px] bg-border-strong border-t border-border-strong grid grid-cols-6 gap-px select-none touch-pan-y will-change-transform {motion}"
                    )
                }
                on:pointerdown=move |event| handle_swipe_down(&event, swipe)
                on:pointermove=move |event| handle_swipe_move(&event, rail_ref, swipe, set_dragging)
                on:pointerup=move |event| {
                    handle_swipe_finish(&event, rail_ref, swipe, set_dragging, set_collapsed);
                }
                on:pointercancel=move |event| {
                    handle_swipe_finish(&event, rail_ref, swipe, set_dragging, set_collapsed);
                }
            >
                {ROW_KEYS
                    .into_iter()
                    .map(|key| {
                        view! {
                            <ExtraKeyButton
                                key=key
                                modifiers=modifiers
                                on_press=Callback::new(move |()| press_key(key))
                            />
                        }
                    })
                    .collect_view()}
            </div>

            <RestoreKeysButton
                modifiers=modifiers
                collapsed=collapsed
                on_expand=Callback::new(move |()| {
                    reset_swipe_state(swipe);
                    set_collapsed.set(false);
                })
            />
        </div>
    }
}

#[component]
fn RestoreKeysButton(
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    on_expand: Callback<()>,
) -> impl IntoView {
    let badge_text = move || match (modifiers.ctrl(), modifiers.alt()) {
        (true, true) => Some("C·M"),
        (true, false) => Some("^"),
        (false, true) => Some("M"),
        (false, false) => None,
    };

    view! {
        <button
            type="button"
            aria-label="Show terminal keys"
            class=move || {
                let visibility = if collapsed.get() {
                    "opacity-100 translate-x-0 scale-100 pointer-events-auto"
                } else {
                    "opacity-0 -translate-x-2 scale-90 pointer-events-none"
                };
                format!(
                    "absolute left-2.5 bottom-[5px] z-10 w-[44px] h-[44px] rounded-[11px] bg-glass-fill backdrop-blur-2xl text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)] hover:bg-surface-hi active:bg-active grid place-items-center cursor-pointer transition-[transform,opacity,background-color] duration-200 ease-out motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 {visibility}"
                )
            }
            on:click=move |_| on_expand.run(())
        >
            <IconKeyboard />
            <Show when=move || badge_text().is_some()>
                <span
                    class="absolute -top-1 -right-1 min-w-4 h-4 px-1 rounded-[5px] bg-brand text-on-brand font-mono text-[10px] font-bold grid place-items-center"
                    aria-hidden="true"
                >
                    {move || badge_text().unwrap_or_default()}
                </span>
            </Show>
        </button>
    }
}

fn handle_swipe_down(event: &PointerEvent, swipe: StoredValue<Rc<Cell<SwipeTrack>>, LocalStorage>) {
    if event.pointer_type() == "mouse" && event.button() != 0 {
        return;
    }
    swipe.with_value(|slot| {
        slot.set(SwipeTrack {
            pointer_id: Some(event.pointer_id()),
            start_x: f64::from(event.client_x()),
            start_y: f64::from(event.client_y()),
            drag_x: 0.0,
            dragging: false,
            suppress_click: false,
        });
    });
}

fn handle_swipe_move(
    event: &PointerEvent,
    rail_ref: NodeRef<html::Div>,
    swipe: StoredValue<Rc<Cell<SwipeTrack>>, LocalStorage>,
    set_dragging: WriteSignal<bool>,
) {
    let Some((drag_x, started_now)) = swipe.with_value(|slot| {
        let mut state = slot.get();
        if state.pointer_id != Some(event.pointer_id()) {
            return None;
        }
        let dx = f64::from(event.client_x()) - state.start_x;
        let dy = f64::from(event.client_y()) - state.start_y;
        let mut started_now = false;
        if !state.dragging {
            if dx < -SWIPE_ACTIVATE_PX && dx.abs() > dy.abs() * 1.25 {
                state.dragging = true;
                state.suppress_click = true;
                started_now = true;
            } else {
                return None;
            }
        }
        state.drag_x = dx.min(0.0);
        slot.set(state);
        Some((state.drag_x, started_now))
    }) else {
        return;
    };

    if started_now {
        set_dragging.set(true);
        if let Some(el) = rail_ref.get_untracked() {
            let _captured = el.set_pointer_capture(event.pointer_id());
        }
    }
    if let Some(el) = rail_ref.get_untracked() {
        set_drag_vars(&el, drag_x);
    }
}

fn handle_swipe_finish(
    event: &PointerEvent,
    rail_ref: NodeRef<html::Div>,
    swipe: StoredValue<Rc<Cell<SwipeTrack>>, LocalStorage>,
    set_dragging: WriteSignal<bool>,
    set_collapsed: WriteSignal<bool>,
) {
    let should_collapse = swipe.with_value(|slot| {
        let mut state = slot.get();
        if state.pointer_id != Some(event.pointer_id()) {
            return None;
        }
        state.pointer_id = None;
        let was_dragging = state.dragging;
        let collapse = was_dragging && state.drag_x < -SWIPE_COLLAPSE_PX;
        state.dragging = false;
        state.drag_x = 0.0;
        slot.set(state);
        was_dragging.then_some(collapse)
    });

    let Some(collapse) = should_collapse else {
        return;
    };
    set_dragging.set(false);
    if let Some(el) = rail_ref.get_untracked() {
        clear_drag_vars(&el);
        let _released = el.release_pointer_capture(event.pointer_id());
    }
    if collapse {
        set_collapsed.set(true);
    }
}

fn reset_swipe_state(swipe: StoredValue<Rc<Cell<SwipeTrack>>, LocalStorage>) {
    swipe.with_value(|slot| slot.set(SwipeTrack::default()));
}

fn consume_suppressed_click(swipe: StoredValue<Rc<Cell<SwipeTrack>>, LocalStorage>) -> bool {
    swipe.with_value(|slot| {
        let mut state = slot.get();
        let was = state.suppress_click;
        state.suppress_click = false;
        slot.set(state);
        was
    })
}

#[component]
fn ExtraKeyButton(
    key: MobileExtraKey,
    modifiers: MobileModifiers,
    on_press: Callback<()>,
) -> impl IntoView {
    let is_mod = matches!(key, MobileExtraKey::Ctrl | MobileExtraKey::Alt);
    let is_active = move || match key {
        MobileExtraKey::Ctrl => modifiers.ctrl(),
        MobileExtraKey::Alt => modifiers.alt(),
        _ => false,
    };

    view! {
        <button
            type="button"
            aria-label=key.aria_label()
            aria-pressed=move || is_mod.then_some(if is_active() { "true" } else { "false" })
            class=move || {
                if !is_mod {
                    KEY_BASE_CLS
                } else if is_active() {
                    MOD_ACTIVE_CLS
                } else {
                    MOD_IDLE_CLS
                }
            }
            on:click=move |_| on_press.run(())
        >
            <KeyFace key=key />
            <Show when=move || is_mod && is_active()>
                <span
                    class="absolute bottom-[5px] w-3.5 h-0.5 rounded-[1px] bg-current opacity-75"
                    aria-hidden="true"
                ></span>
            </Show>
        </button>
    }
}

#[component]
fn KeyFace(key: MobileExtraKey) -> impl IntoView {
    match key {
        MobileExtraKey::Escape => view! { <span>"Esc"</span> }.into_any(),
        MobileExtraKey::Tab => view! { <span>"Tab"</span> }.into_any(),
        MobileExtraKey::Home => view! { <span>"Home"</span> }.into_any(),
        MobileExtraKey::ArrowUp => view! { <IconArrowUp /> }.into_any(),
        MobileExtraKey::End => view! { <span>"End"</span> }.into_any(),
        MobileExtraKey::PageUp => view! { <span>"PgUp"</span> }.into_any(),
        MobileExtraKey::Ctrl => view! { <span>"Ctrl"</span> }.into_any(),
        MobileExtraKey::Alt => view! { <span>"Alt"</span> }.into_any(),
        MobileExtraKey::ArrowLeft => view! { <IconArrowLeft /> }.into_any(),
        MobileExtraKey::ArrowDown => view! { <IconArrowDown /> }.into_any(),
        MobileExtraKey::ArrowRight => view! { <IconArrowRight /> }.into_any(),
        MobileExtraKey::PageDown => view! { <span>"PgDn"</span> }.into_any(),
    }
}

fn set_drag_vars(el: &web_sys::HtmlElement, drag_x: f64) {
    let style = el.style();
    let opacity = (1.0 + drag_x / SWIPE_FADE_SPAN_PX).clamp(0.25, 1.0);
    let _x = style.set_property("--rail-x", &format!("{drag_x:.0}px"));
    let _o = style.set_property("--rail-opacity", &format!("{opacity:.2}"));
}

fn clear_drag_vars(el: &web_sys::HtmlElement) {
    let style = el.style();
    let _x = style.remove_property("--rail-x");
    let _o = style.remove_property("--rail-opacity");
}
