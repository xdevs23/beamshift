// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, MediaQueryList, MouseEvent, PointerEvent};

mod key_repeat;

use key_repeat::KeyRepeat;

use crate::attachments::AttachmentController;
use crate::attachments_ui::AttachFilesMobile;
use crate::icons::{IconArrowDown, IconArrowLeft, IconArrowRight, IconArrowUp, IconKeyboard};
use crate::shell::{MobileTerminalBarIsland, PopoverKind, TerminalBarCtx};
use crate::voice::VoiceController;
use crate::voice_ui::VoiceCompanionMobile;
use crate::worktree_launcher::WorktreeLauncherCtx;

// Matches the Tailwind variants that show this bar (`max-md:` and `[@media(pointer:coarse)]:`) and
// hide the desktop dictation control.
const MOBILE_LAYOUT_QUERY: &str = "(width < 48rem), (pointer: coarse)";

const SWIPE_ACTIVATE_PX: f64 = 10.0;
const SWIPE_SPAN_PX: f64 = 220.0;
const SWIPE_COLLAPSE_PROGRESS: f64 = 0.24;
const SWIPE_EXPAND_PROGRESS: f64 = 0.76;

const MORPH_SLOT_TRANSITION: &str = "transition-[height] duration-[280ms] ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none";
const MORPH_SHELL_TRANSITION: &str = "transition-[width,height,left,bottom,border-radius,background-color,box-shadow] duration-[280ms] ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none";
const MORPH_LAYER_TRANSITION: &str = "transition-[opacity,scale,background-color] duration-[280ms] ease-[cubic-bezier(0.22,1,0.36,1)] motion-reduce:transition-none";
const DOCK_INTERACTIVE_SELECTOR: &str = "[data-dock-interactive]";
const COLLAPSED_PILL_SURFACE: &str = "bg-glass-fill shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)]";
const EXPANDED_KEYS_SURFACE: &str = "bg-surface shadow-[inset_0_1px_0_0_var(--border-strong)]";
const MORPH_SHELL_BASE: &str =
    "absolute z-10 overflow-hidden backdrop-blur-2xl select-none touch-pan-y";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileExtraKey {
    Escape,
    Tab,
    Home,
    ArrowUp,
    End,
    PageUp,
    Delete,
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
            Self::Delete => Some("Delete"),
            Self::ArrowLeft => Some("ArrowLeft"),
            Self::ArrowDown => Some("ArrowDown"),
            Self::ArrowRight => Some("ArrowRight"),
            Self::PageDown => Some("PageDown"),
            Self::Ctrl | Self::Alt => None,
        }
    }

    const fn is_modifier(self) -> bool {
        self.dom_key().is_none()
    }

    const fn aria_label(self) -> &'static str {
        match self {
            Self::Escape => "Escape",
            Self::Tab => "Tab",
            Self::Home => "Home",
            Self::ArrowUp => "Arrow Up",
            Self::End => "End",
            Self::PageUp => "Page Up",
            Self::Delete => "Delete",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileKeyAction {
    Tap(MobileExtraKey),
    Repeat {
        key: MobileExtraKey,
        modifiers: ModifierFlags,
    },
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
        self.release(flags);
        flags
    }

    pub fn try_take(self) -> Option<ModifierFlags> {
        let flags = self.try_peek()?;
        self.release(flags);
        Some(flags)
    }

    pub fn try_peek(self) -> Option<ModifierFlags> {
        Some(ModifierFlags {
            ctrl: self.ctrl.try_get_untracked()?,
            alt: self.alt.try_get_untracked()?,
        })
    }

    pub fn toggle_ctrl(self) {
        self.set_ctrl.update(|active| *active = !*active);
    }

    pub fn toggle_alt(self) {
        self.set_alt.update(|active| *active = !*active);
    }

    pub fn clear(self) {
        self.release(self.peek());
    }

    fn release(self, latched: ModifierFlags) {
        if latched.ctrl {
            self.set_ctrl.set(false);
        }
        if latched.alt {
            self.set_alt.set(false);
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct MorphDrag {
    pointer_id: Option<i32>,
    start_x: f64,
    start_y: f64,
    start_collapsed: bool,
    progress: f64,
    dragging: bool,
    suppress_for_collapsed: Option<bool>,
}

const KEY_BASE_CLS: &str = "relative h-[44px] bg-surface hover:bg-surface-hi active:bg-active text-text hover:text-text-strong text-xs font-medium grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";
const MOD_IDLE_CLS: &str = "relative h-[44px] bg-surface hover:bg-surface-hi active:bg-active text-text-strong text-xs font-semibold grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";
const MOD_ACTIVE_CLS: &str = "relative h-[44px] bg-brand text-on-brand text-xs font-semibold grid place-items-center cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";

const GRID_SLOTS: [Option<MobileExtraKey>; 14] = [
    Some(MobileExtraKey::Escape),
    Some(MobileExtraKey::Tab),
    Some(MobileExtraKey::Home),
    Some(MobileExtraKey::ArrowUp),
    Some(MobileExtraKey::End),
    Some(MobileExtraKey::PageUp),
    Some(MobileExtraKey::Delete),
    Some(MobileExtraKey::Ctrl),
    Some(MobileExtraKey::Alt),
    Some(MobileExtraKey::ArrowLeft),
    Some(MobileExtraKey::ArrowDown),
    Some(MobileExtraKey::ArrowRight),
    Some(MobileExtraKey::PageDown),
    None,
];

#[component]
pub fn MobileKeysBar(
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    set_collapsed: WriteSignal<bool>,
    on_key: Callback<MobileKeyAction>,
    voice: VoiceController,
    attachments: AttachmentController,
    term_bar: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
) -> impl IntoView {
    let slot_ref = NodeRef::<html::Div>::new();
    let drag = StoredValue::new_local(Rc::new(Cell::new(MorphDrag::default())));
    let (dragging, set_dragging) = signal(false);
    let mobile_layout = watch_media_query(MOBILE_LAYOUT_QUERY);
    let key_repeat = KeyRepeat::new(on_key, modifiers, collapsed, dragging);
    let compact_row = Memo::new(move |_| collapsed.get() && !dragging.get());

    // The expanded bar covers the dictation control, so expanding it, or the window entering the
    // mobile layout while it is expanded, stops dictation instead of leaving the microphone
    // streaming without a visible stop control.
    let _stops_dictation_without_control = Effect::new(move |previous: Option<bool>| {
        let control_hidden = mobile_layout.get() && !collapsed.get();
        if previous == Some(false) && control_hidden {
            voice.stop();
        }
        control_hidden
    });

    let _sync_morph = Effect::new(move |_| {
        let is_collapsed = collapsed.get();
        if !dragging.get_untracked()
            && let Some(el) = slot_ref.get()
        {
            set_morph_var(&el, if is_collapsed { 1.0 } else { 0.0 });
        }
    });

    let press_key = build_key_click_handler(on_key, key_repeat, drag, collapsed);

    let restore_expand = Callback::new(move |()| {
        if consume_suppressed_click(drag, true) {
            return;
        }
        reset_drag_state(drag);
        if let Some(el) = slot_ref.get_untracked() {
            set_morph_var(&el, 0.0);
        }
        set_collapsed.set(false);
    });

    let new_tab_open = Memo::new(move |_| term_bar.open_popover.get() == PopoverKind::NewTab);

    view! {
        <div
            data-switcher-floor=""
            class=move || dock_class(compact_row.get(), new_tab_open.get())
            on:mousedown=move |event| handle_dock_mousedown(&event)
            on:click=move |event| event.stop_propagation()
        >
            <div class=move || tab_bar_wrapper_class(compact_row.get(), new_tab_open.get())>
                <div data-dock-interactive="">
                    <MobileTerminalBarIsland
                        ctx=term_bar
                        worktree_launcher=worktree_launcher
                        shared_row=compact_row
                    />
                </div>
            </div>

            <div class=move || action_cluster_class(compact_row.get())>
                <ExtraKeysMorphSlot
                    slot_ref=slot_ref
                    drag=drag
                    modifiers=modifiers
                    collapsed=collapsed
                    set_collapsed=set_collapsed
                    dragging=dragging
                    set_dragging=set_dragging
                    compact_row=compact_row
                    key_repeat=key_repeat
                    on_press=press_key
                    on_expand=restore_expand
                />

                <Show when=move || compact_row.get() && term_bar.active_tab_id.get().is_some()>
                    <VoiceCompanionMobile voice=voice active_tab_id=term_bar.active_tab_id />
                    <AttachFilesMobile attachments=attachments active_tab_id=term_bar.active_tab_id />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn ExtraKeysMorphSlot(
    slot_ref: NodeRef<html::Div>,
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    set_collapsed: WriteSignal<bool>,
    dragging: ReadSignal<bool>,
    set_dragging: WriteSignal<bool>,
    compact_row: Memo<bool>,
    key_repeat: KeyRepeat,
    on_press: Callback<(MobileExtraKey, MouseEvent)>,
    on_expand: Callback<()>,
) -> impl IntoView {
    let shell_ref = NodeRef::<html::Div>::new();

    view! {
        <div
            node_ref=slot_ref
            class=move || morph_slot_class(collapsed.get(), dragging.get())
        >
            <div
                node_ref=shell_ref
                role="toolbar"
                aria-label="Terminal extra keys"
                class=move || morph_shell_class(collapsed.get(), dragging.get())
                on:pointerdown=move |event| {
                    handle_drag_down(&event, drag, collapsed.get_untracked());
                }
                on:pointermove=move |event| {
                    handle_drag_move(&event, slot_ref, shell_ref, drag, set_dragging);
                }
                on:pointerup=move |event| {
                    handle_drag_finish(
                        &event,
                        slot_ref,
                        shell_ref,
                        drag,
                        set_dragging,
                        set_collapsed,
                    );
                }
                on:pointercancel=move |event| {
                    handle_drag_finish(
                        &event,
                        slot_ref,
                        shell_ref,
                        drag,
                        set_dragging,
                        set_collapsed,
                    );
                }
            >
                <ExtraKeysGrid
                    modifiers=modifiers
                    collapsed=collapsed
                    dragging=dragging
                    key_repeat=key_repeat
                    on_press=on_press
                />
                <RestoreOverlayButton
                    collapsed=collapsed
                    dragging=dragging
                    on_expand=on_expand
                />
            </div>

            <CollapsedModifierBadge modifiers=modifiers visible=compact_row />
        </div>
    }
}

fn handle_dock_mousedown(event: &MouseEvent) {
    if is_in_dock_interactive(event) {
        return;
    }
    event.prevent_default();
    event.stop_propagation();
}

fn is_in_dock_interactive(event: &MouseEvent) -> bool {
    let Some(target) = event.target() else {
        return false;
    };
    let element = target.dyn_ref::<web_sys::Element>().cloned().or_else(|| {
        target
            .dyn_ref::<web_sys::Node>()
            .and_then(web_sys::Node::parent_element)
    });
    element.is_some_and(|el| {
        el.closest(DOCK_INTERACTIVE_SELECTOR)
            .ok()
            .flatten()
            .is_some()
    })
}

const fn dock_class(compact_row: bool, new_tab_open: bool) -> &'static str {
    match (compact_row, new_tab_open) {
        (true, true) => {
            "hidden max-md:flex [@media(pointer:coarse)]:flex flex-none relative z-20 bg-term-bg pt-1.5 flex-row-reverse flex-wrap-reverse items-center justify-end gap-y-1.5 @mobile-dock-row:pt-0 @mobile-dock-row:bg-glass-fill @mobile-dock-row:backdrop-blur-2xl @mobile-dock-row:border-t @mobile-dock-row:border-border @mobile-dock-row:pb-[env(safe-area-inset-bottom,0px)] [[data-kb=open]_&]:pb-0"
        }
        (true, false) => {
            "hidden max-md:flex [@media(pointer:coarse)]:flex flex-none relative z-20 bg-term-bg pt-1.5 flex-row-reverse flex-wrap-reverse items-center justify-end gap-y-1.5 @mobile-dock-row:pt-0 @mobile-dock-row:bg-glass-fill @mobile-dock-row:backdrop-blur-2xl @mobile-dock-row:border-t @mobile-dock-row:border-border @mobile-dock-row:pb-[env(safe-area-inset-bottom,0px)] [[data-kb=open]_&]:py-1.5 [[data-kb=open]_&]:bg-term-bg [[data-kb=open]_&]:border-t-0 [[data-kb=open]_&]:backdrop-blur-none"
        }
        (false, _) => {
            "hidden max-md:flex [@media(pointer:coarse)]:flex flex-none relative z-20 bg-term-bg flex-row-reverse flex-wrap-reverse items-center justify-end"
        }
    }
}

const fn tab_bar_wrapper_class(compact_row: bool, new_tab_open: bool) -> &'static str {
    match (compact_row, new_tab_open) {
        (true, true) => "relative z-20 flex-1 min-w-full @mobile-dock-row:min-w-0 max-w-full",
        (true, false) => {
            "relative z-20 flex-1 min-w-full @mobile-dock-row:min-w-0 max-w-full [[data-kb=open]_&]:hidden"
        }
        (false, true) => "relative z-20 w-full flex-none",
        (false, false) => "relative z-20 w-full flex-none [[data-kb=open]_&]:hidden",
    }
}

const fn action_cluster_class(compact_row: bool) -> &'static str {
    if compact_row {
        "relative z-10 flex-none flex items-center gap-2 @mobile-dock-row:pr-1.5"
    } else {
        "relative z-10 w-full flex-none"
    }
}

fn morph_slot_class(collapsed: bool, dragging: bool) -> String {
    if collapsed && !dragging {
        return format!(
            "relative w-[calc(44px+max(6px,env(safe-area-inset-left,0px)))] h-11 flex-none {MORPH_SLOT_TRANSITION}"
        );
    }
    let motion = if dragging { "" } else { MORPH_SLOT_TRANSITION };
    format!(
        "relative w-full h-[calc(90px_-_42px_*_var(--morph,0))] [[data-kb=open]_&]:h-[calc(90px_-_34px_*_var(--morph,0))] {motion}"
    )
}

fn morph_shell_class(collapsed: bool, dragging: bool) -> String {
    if collapsed && !dragging {
        return format!(
            "{MORPH_SHELL_BASE} w-11 h-11 left-[max(6px,env(safe-area-inset-left,0px))] bottom-0 rounded-[11px] {COLLAPSED_PILL_SURFACE} {MORPH_SHELL_TRANSITION}"
        );
    }
    let motion = if dragging { "" } else { MORPH_SHELL_TRANSITION };
    let surface = if collapsed {
        COLLAPSED_PILL_SURFACE
    } else {
        EXPANDED_KEYS_SURFACE
    };
    format!(
        "{MORPH_SHELL_BASE} w-[calc(44px_+_(100%_-_44px)_*_(1_-_var(--morph,0)))] h-[calc(90px_-_46px_*_var(--morph,0))] left-[calc(max(6px,env(safe-area-inset-left,0px))_*_var(--morph,0))] bottom-0 [[data-kb=open]_&]:bottom-[calc(6px_*_var(--morph,0))] rounded-[calc(11px_*_var(--morph,0))] {surface} {motion}"
    )
}

fn watch_media_query(query: &'static str) -> ReadSignal<bool> {
    let (matches, set_matches) = signal(false);
    let list = match web_sys::window().map(|window| window.match_media(query)) {
        Some(Ok(Some(list))) => list,
        Some(Ok(None)) | None => return matches,
        Some(Err(cause)) => {
            warn_mobile_keys_failure("layout media query", &cause);
            return matches;
        }
    };
    set_matches.set(list.matches());
    let watched = list.clone();
    let on_change = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        set_matches.set(watched.matches());
    });
    if let Err(cause) =
        list.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref())
    {
        warn_mobile_keys_failure("layout media query listener", &cause);
        return matches;
    }
    let watch = StoredValue::new_local(Some(MediaQueryWatch { list, on_change }));
    on_cleanup(move || watch.update_value(|slot| drop(slot.take())));
    matches
}

struct MediaQueryWatch {
    list: MediaQueryList,
    on_change: Closure<dyn FnMut(Event)>,
}

impl Drop for MediaQueryWatch {
    fn drop(&mut self) {
        if let Err(cause) = self
            .list
            .remove_event_listener_with_callback("change", self.on_change.as_ref().unchecked_ref())
        {
            warn_mobile_keys_failure("layout media query listener removal", &cause);
        }
    }
}

#[component]
fn ExtraKeysGrid(
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    dragging: ReadSignal<bool>,
    key_repeat: KeyRepeat,
    on_press: Callback<(MobileExtraKey, MouseEvent)>,
) -> impl IntoView {
    view! {
        <div
            class=move || {
                let motion = if dragging.get() { "" } else { MORPH_LAYER_TRANSITION };
                let interact = if collapsed.get() {
                    "pointer-events-none"
                } else {
                    "pointer-events-auto"
                };
                format!(
                    "absolute left-0 bottom-0 w-[100cqw] h-[90px] border-t border-border-strong bg-surface pl-[env(safe-area-inset-left,0px)] pr-[env(safe-area-inset-right,0px)] origin-left [-webkit-touch-callout:none] opacity-[clamp(0,calc(1_-_var(--morph,0)_*_1.65),1)] scale-[calc(1_-_0.1_*_var(--morph,0))] {interact} {motion}"
                )
            }
            on:pointerdown:capture=move |_| key_repeat.stop_for_new_press()
            on:contextmenu=|event| event.prevent_default()
        >
            <div class="w-full h-full bg-border-strong grid grid-cols-7 gap-px">
                {GRID_SLOTS
                    .into_iter()
                    .map(|slot| match slot {
                        Some(key) => view! {
                            <ExtraKeyButton
                                key=key
                                modifiers=modifiers
                                collapsed=collapsed
                                key_repeat=key_repeat
                                on_press=Callback::new(move |click| on_press.run((key, click)))
                            />
                        }
                        .into_any(),
                        None => {
                            view! { <div class="h-[44px] bg-surface" aria-hidden="true" /> }.into_any()
                        }
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

#[component]
fn RestoreOverlayButton(
    collapsed: ReadSignal<bool>,
    dragging: ReadSignal<bool>,
    on_expand: Callback<()>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            aria-label="Show terminal keys"
            tabindex=move || if collapsed.get() { "0" } else { "-1" }
            class=move || {
                let motion = if dragging.get() { "" } else { MORPH_LAYER_TRANSITION };
                let interact = if collapsed.get() {
                    "pointer-events-auto"
                } else {
                    "pointer-events-none"
                };
                format!(
                    "absolute inset-0 w-full h-full grid place-items-center text-text-strong hover:bg-surface-hi active:bg-active cursor-pointer opacity-[clamp(0,calc((var(--morph,0)_-_0.42)_*_1.8),1)] scale-[calc(0.65_+_0.35_*_var(--morph,0))] focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2 {interact} {motion}"
                )
            }
            on:click=move |_| on_expand.run(())
        >
            <IconKeyboard />
        </button>
    }
}

#[component]
fn CollapsedModifierBadge(modifiers: MobileModifiers, visible: Memo<bool>) -> impl IntoView {
    let badge_text = move || match (modifiers.ctrl(), modifiers.alt()) {
        (true, true) => Some("C·M"),
        (true, false) => Some("^"),
        (false, true) => Some("M"),
        (false, false) => None,
    };

    view! {
        <Show when=move || visible.get() && badge_text().is_some()>
            <span
                class="absolute left-[calc(32px+max(6px,env(safe-area-inset-left,0px)))] bottom-[32px] z-20 min-w-4 h-4 px-1 rounded-[5px] bg-brand text-on-brand font-mono text-[10px] font-bold grid place-items-center pointer-events-none"
                aria-hidden="true"
            >
                {move || badge_text().unwrap_or_default()}
            </span>
        </Show>
    }
}

fn handle_drag_down(
    event: &PointerEvent,
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    is_collapsed: bool,
) {
    if !is_main_button_or_contact(event) {
        return;
    }
    drag.with_value(|slot| {
        slot.set(MorphDrag {
            pointer_id: Some(event.pointer_id()),
            start_x: f64::from(event.client_x()),
            start_y: f64::from(event.client_y()),
            start_collapsed: is_collapsed,
            progress: if is_collapsed { 1.0 } else { 0.0 },
            dragging: false,
            suppress_for_collapsed: None,
        });
    });
}

fn handle_drag_move(
    event: &PointerEvent,
    slot_ref: NodeRef<html::Div>,
    shell_ref: NodeRef<html::Div>,
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    set_dragging: WriteSignal<bool>,
) {
    let Some((progress, started_now)) = drag.with_value(|slot| {
        let mut state = slot.get();
        if state.pointer_id != Some(event.pointer_id()) {
            return None;
        }
        let dx = f64::from(event.client_x()) - state.start_x;
        let dy = f64::from(event.client_y()) - state.start_y;
        let mut started_now = false;
        if !state.dragging {
            let valid_dir = if state.start_collapsed {
                dx > SWIPE_ACTIVATE_PX
            } else {
                dx < -SWIPE_ACTIVATE_PX
            };
            if valid_dir && dx.abs() > dy.abs() * 1.25 {
                state.dragging = true;
                state.suppress_for_collapsed = Some(state.start_collapsed);
                started_now = true;
            } else {
                return None;
            }
        }
        let base = if state.start_collapsed { 1.0 } else { 0.0 };
        state.progress = (base - dx / SWIPE_SPAN_PX).clamp(0.0, 1.0);
        slot.set(state);
        Some((state.progress, started_now))
    }) else {
        return;
    };

    if started_now {
        set_dragging.set(true);
        if let Some(el) = shell_ref.get_untracked() {
            let _captured = el.set_pointer_capture(event.pointer_id());
        }
    }
    if let Some(el) = slot_ref.get_untracked() {
        set_morph_var(&el, progress);
    }
}

fn handle_drag_finish(
    event: &PointerEvent,
    slot_ref: NodeRef<html::Div>,
    shell_ref: NodeRef<html::Div>,
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    set_dragging: WriteSignal<bool>,
    set_collapsed: WriteSignal<bool>,
) {
    let outcome = drag.with_value(|slot| {
        let mut state = slot.get();
        if state.pointer_id != Some(event.pointer_id()) {
            return None;
        }
        state.pointer_id = None;
        let was_dragging = state.dragging;
        let next_collapsed = if state.start_collapsed {
            state.progress >= SWIPE_EXPAND_PROGRESS
        } else {
            state.progress > SWIPE_COLLAPSE_PROGRESS
        };
        state.dragging = false;
        slot.set(state);
        was_dragging.then_some(next_collapsed)
    });

    let Some(next_collapsed) = outcome else {
        return;
    };
    set_dragging.set(false);
    if let Some(el) = shell_ref.get_untracked() {
        let _released = el.release_pointer_capture(event.pointer_id());
    }
    if let Some(el) = slot_ref.get_untracked() {
        set_morph_var(&el, if next_collapsed { 1.0 } else { 0.0 });
    }
    set_collapsed.set(next_collapsed);
}

fn build_key_click_handler(
    on_key: Callback<MobileKeyAction>,
    key_repeat: KeyRepeat,
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    collapsed: ReadSignal<bool>,
) -> Callback<(MobileExtraKey, MouseEvent)> {
    Callback::new(move |(key, click): (MobileExtraKey, MouseEvent)| {
        if key_repeat.consume_click_after_hold(&click)
            || consume_suppressed_click(drag, false)
            || collapsed.get_untracked()
        {
            return;
        }
        on_key.run(MobileKeyAction::Tap(key));
    })
}

fn warn_mobile_keys_failure(step: &str, cause: &JsValue) {
    web_sys::console::warn_2(
        &JsValue::from_str(&format!("mobile keys: {step} failed")),
        cause,
    );
}

fn is_main_button_or_contact(event: &PointerEvent) -> bool {
    event.pointer_type() != "mouse" || event.button() == 0
}

fn reset_drag_state(drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>) {
    drag.with_value(|slot| slot.set(MorphDrag::default()));
}

fn consume_suppressed_click(
    drag: StoredValue<Rc<Cell<MorphDrag>>, LocalStorage>,
    is_collapsed_target: bool,
) -> bool {
    drag.with_value(|slot| {
        let mut state = slot.get();
        let matched = state.suppress_for_collapsed == Some(is_collapsed_target);
        if matched {
            state.suppress_for_collapsed = None;
            slot.set(state);
        }
        matched
    })
}

#[component]
fn ExtraKeyButton(
    key: MobileExtraKey,
    modifiers: MobileModifiers,
    collapsed: ReadSignal<bool>,
    key_repeat: KeyRepeat,
    on_press: Callback<MouseEvent>,
) -> impl IntoView {
    let is_mod = key.is_modifier();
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
            tabindex=move || if collapsed.get() { "-1" } else { "0" }
            class=move || {
                if !is_mod {
                    KEY_BASE_CLS
                } else if is_active() {
                    MOD_ACTIVE_CLS
                } else {
                    MOD_IDLE_CLS
                }
            }
            on:pointerdown=move |event| key_repeat.hold(&event, key)
            on:pointerup=move |event| key_repeat.release(&event)
            on:pointercancel=move |event| key_repeat.release(&event)
            on:pointerleave=move |event| key_repeat.release(&event)
            on:click=move |event| on_press.run(event)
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
        MobileExtraKey::Delete => view! { <span>"Del"</span> }.into_any(),
        MobileExtraKey::Ctrl => view! { <span>"Ctrl"</span> }.into_any(),
        MobileExtraKey::Alt => view! { <span>"Alt"</span> }.into_any(),
        MobileExtraKey::ArrowLeft => view! { <IconArrowLeft /> }.into_any(),
        MobileExtraKey::ArrowDown => view! { <IconArrowDown /> }.into_any(),
        MobileExtraKey::ArrowRight => view! { <IconArrowRight /> }.into_any(),
        MobileExtraKey::PageDown => view! { <span>"PgDn"</span> }.into_any(),
    }
}

fn set_morph_var(el: &web_sys::HtmlElement, progress: f64) {
    let style = el.style();
    let _set = style.set_property("--morph", &format!("{progress:.4}"));
}

#[cfg(test)]
mod tests {
    use super::{action_cluster_class, dock_class, tab_bar_wrapper_class};

    #[test]
    fn expanded_dock_and_tab_bar_wrapper_sit_flush_with_zero_outer_padding() {
        let dock_idle = dock_class(false, false);
        let dock_open = dock_class(false, true);
        assert_eq!(dock_idle, dock_open);
        assert!(!dock_idle.contains("pb-2.5"));
        assert!(!dock_idle.contains("px-2.5"));

        let wrapper_idle = tab_bar_wrapper_class(false, false);
        assert!(wrapper_idle.contains("w-full"));
        assert!(wrapper_idle.contains("[[data-kb=open]_&]:hidden"));
        assert!(!wrapper_idle.contains("px-2.5"));
        assert!(!wrapper_idle.contains("pt-2"));
        assert!(!wrapper_idle.contains("pb-2.5"));

        let wrapper_open = tab_bar_wrapper_class(false, true);
        assert!(wrapper_open.contains("w-full"));
        assert!(!wrapper_open.contains("[[data-kb=open]_&]:hidden"));
        assert!(!wrapper_open.contains("px-2.5"));
        assert!(!wrapper_open.contains("pb-2.5"));
    }

    #[test]
    fn compact_dock_is_flush_on_phones_and_unified_single_row_on_wide_mobile() {
        let dock_idle = dock_class(true, false);
        assert!(!dock_idle.contains("pb-2.5"));
        assert!(dock_idle.contains("@mobile-dock-row:pt-0"));
        assert!(dock_idle.contains("@mobile-dock-row:bg-glass-fill"));
        assert!(dock_idle.contains("@mobile-dock-row:border-t"));
        assert!(dock_idle.contains("safe-area-inset-bottom"));
        assert!(dock_idle.contains("[[data-kb=open]_&]:py-1.5"));
        assert!(dock_idle.contains("[[data-kb=open]_&]:border-t-0"));

        let dock_open = dock_class(true, true);
        assert!(dock_open.contains("@mobile-dock-row:bg-glass-fill"));
        assert!(dock_open.contains("[[data-kb=open]_&]:pb-0"));
        assert!(!dock_open.contains("[[data-kb=open]_&]:border-t-0"));

        let wrapper_idle = tab_bar_wrapper_class(true, false);
        assert!(wrapper_idle.contains("min-w-full"));
        assert!(wrapper_idle.contains("@mobile-dock-row:min-w-0"));
        assert!(wrapper_idle.contains("[[data-kb=open]_&]:hidden"));
        assert!(!wrapper_idle.contains("px-2.5"));

        let wrapper_open = tab_bar_wrapper_class(true, true);
        assert!(wrapper_open.contains("min-w-full"));
        assert!(wrapper_open.contains("@mobile-dock-row:min-w-0"));
        assert!(!wrapper_open.contains("[[data-kb=open]_&]:hidden"));

        assert!(action_cluster_class(true).contains("@mobile-dock-row:pr-1.5"));
        assert_eq!(
            action_cluster_class(false),
            "relative z-10 w-full flex-none"
        );
    }
}
