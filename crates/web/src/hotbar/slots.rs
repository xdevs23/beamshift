// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::atomic::{AtomicU64, Ordering};

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, KeyboardEvent, PointerEvent};

use super::HotbarCtx;
use super::listeners::keyboard_modifiers;
use super::tile_canvas::HotbarTileCanvas;
use crate::icons::IconClose;
use crate::tiles::project_initial;

const SLOT_BTN_SELECTOR: &str = "[data-hotbar-slot-btn]";

static NEXT_TOOLTIP_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
enum DropIndicatorEdge {
    Leading,
    Trailing,
}

impl DropIndicatorEdge {
    const fn class(self) -> &'static str {
        match self {
            Self::Leading => {
                "pointer-events-none absolute -left-[2px] top-[5px] bottom-[5px] z-30 w-[2px] rounded-full bg-[color-mix(in_oklch,var(--text-strong)_88%,transparent)] shadow-[0_0_8px_color-mix(in_oklch,var(--text-strong)_40%,transparent)]"
            }
            Self::Trailing => {
                "pointer-events-none absolute -right-[2px] top-[5px] bottom-[5px] z-30 w-[2px] rounded-full bg-[color-mix(in_oklch,var(--text-strong)_88%,transparent)] shadow-[0_0_8px_color-mix(in_oklch,var(--text-strong)_40%,transparent)]"
            }
        }
    }
}

#[component]
fn DropIndicator(visible: Memo<bool>, edge: DropIndicatorEdge) -> impl IntoView {
    view! {
        <Show when=move || visible.get()>
            <span
                data-hotbar-drop-indicator=""
                class=edge.class()
                aria-hidden="true"
            ></span>
        </Show>
    }
}

const fn slot_button_class(dimmed: bool) -> &'static str {
    if dimmed {
        "group/btn relative w-8 h-9 rounded-[9px] bg-transparent hover:bg-hover grid place-items-center cursor-pointer transition-[background-color,transform,opacity] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 opacity-45"
    } else {
        "group/btn relative w-8 h-9 rounded-[9px] bg-transparent hover:bg-hover grid place-items-center cursor-pointer transition-[background-color,transform,opacity] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 opacity-100"
    }
}

const fn tile_wrap_class(active: bool) -> &'static str {
    if active {
        "relative w-8 h-8 block -translate-y-px opacity-100 transition-[transform,opacity] duration-150 group-active/btn:scale-[0.93]"
    } else {
        "relative w-8 h-8 block opacity-[0.78] group-hover/btn:opacity-100 group-focus-visible/btn:opacity-100 transition-[transform,opacity] duration-150 group-active/btn:scale-[0.93]"
    }
}

const fn unpin_button_class(dragging: bool) -> &'static str {
    if dragging {
        "absolute -top-[5px] -left-[5px] z-10 w-4 h-4 rounded-full bg-surface-hi shadow-[inset_0_0_0_1px_var(--border-strong),0_4px_10px_-2px_var(--shade)] text-text-muted hover:text-text-strong grid place-items-center cursor-pointer transition-[opacity,color] duration-120 opacity-0 pointer-events-none"
    } else {
        "absolute -top-[5px] -left-[5px] z-10 w-4 h-4 rounded-full bg-surface-hi shadow-[inset_0_0_0_1px_var(--border-strong),0_4px_10px_-2px_var(--shade)] text-text-muted hover:text-text-strong grid place-items-center cursor-pointer transition-[opacity,color] duration-120 opacity-0 pointer-events-none group-hover/slot:opacity-100 group-hover/slot:pointer-events-auto focus-visible:opacity-100 focus-visible:pointer-events-auto"
    }
}

fn tooltip_class(is_first: bool, dragging: bool) -> String {
    let anchor = if is_first {
        "left-0"
    } else {
        "left-1/2 -translate-x-1/2"
    };
    let reveal = if dragging {
        "translate-y-1 opacity-0"
    } else {
        "translate-y-1 opacity-0 group-hover/slot:opacity-100 group-hover/slot:translate-y-0 group-focus-within/slot:opacity-100 group-focus-within/slot:translate-y-0"
    };
    format!(
        "pointer-events-none absolute bottom-[calc(100%+10px)] {anchor} {reveal} transition-[opacity,transform] duration-120 px-2 py-[5px] rounded-lg bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_12px_26px_-10px_var(--shade)] whitespace-nowrap text-[11.5px] text-text-strong inline-flex items-center gap-1.5 z-20"
    )
}

#[component]
pub(super) fn HotbarAddSlot(
    ctx: HotbarCtx,
    add_btn_ref: NodeRef<html::Button>,
    picker_open: Memo<bool>,
    drag_over_empty: Memo<bool>,
    drag_letter: Memo<String>,
) -> impl IntoView {
    let box_cls = move || {
        if drag_over_empty.get() {
            "w-[26px] h-[26px] rounded-[7px] border-[1.5px] border-dashed border-[color-mix(in_oklch,var(--text-strong)_48%,transparent)] bg-[color-mix(in_oklch,var(--text-strong)_10%,transparent)] grid place-items-center font-bold text-[11px] leading-none text-[color-mix(in_oklch,var(--text-strong)_72%,transparent)] transition-[border-color,background-color] duration-150"
        } else {
            "w-[26px] h-[26px] rounded-[7px] border-[1.5px] border-dashed border-[color-mix(in_oklch,var(--text-strong)_26%,transparent)] bg-[color-mix(in_oklch,var(--text-strong)_5.5%,transparent)] group-hover:border-[color-mix(in_oklch,var(--text-strong)_44%,transparent)] group-hover:bg-[color-mix(in_oklch,var(--text-strong)_9.5%,transparent)] group-aria-[expanded=true]:border-[color-mix(in_oklch,var(--text-strong)_44%,transparent)] group-aria-[expanded=true]:bg-[color-mix(in_oklch,var(--text-strong)_9.5%,transparent)] transition-[border-color,background-color] duration-150"
        }
    };

    view! {
        <button
            node_ref=add_btn_ref
            type="button"
            class="group w-8 h-9 rounded-[9px] bg-transparent hover:bg-hover aria-[expanded=true]:bg-hover grid place-items-center cursor-pointer transition-[background-color,transform] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            title="Pin project to hotbar"
            aria-label="Pin project to hotbar"
            aria-haspopup="dialog"
            aria-expanded=move || if picker_open.get() { "true" } else { "false" }
            on:click=move |_| ctx.toggle_picker()
        >
            <span class=box_cls aria-hidden="true">
                {move || drag_over_empty.get().then(|| drag_letter.get())}
            </span>
        </button>
    }
}

#[component]
pub(super) fn HotbarSlot(
    ctx: HotbarCtx,
    project_id: String,
    slot_index: ReadSignal<usize>,
    slot_count: Memo<usize>,
    add_btn_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let (hovered, set_hovered) = signal(false);
    let digit = Signal::derive(move || (slot_index.get() + 1).to_string());
    let tooltip_id = format!(
        "hotbar-slot-tip-{}",
        NEXT_TOOLTIP_ID.fetch_add(1, Ordering::Relaxed)
    );

    let id_for_name = project_id.clone();
    let project_name = Memo::new(move |_| ctx.project_name(&id_for_name));
    let initial = Signal::derive(move || project_name.with(|name| project_initial(name)));

    let id_for_active = project_id.clone();
    let is_active = Signal::derive(move || ctx.is_project_active(&id_for_active));

    let id_for_stage = project_id.clone();
    let remembered_stage = Signal::derive(move || ctx.stage_for(&id_for_stage).label());

    let id_for_dragged = project_id.clone();
    let is_dragged_source = Memo::new(move |_| ctx.is_reordering_project(&id_for_dragged));
    let is_dragging = Memo::new(move |_| ctx.is_dragging());

    let show_leading_indicator =
        Memo::new(move |_| ctx.effective_drop_indicator() == Some(slot_index.get()));
    let show_trailing_indicator = Memo::new(move |_| {
        let count = slot_count.get();
        slot_index.get() + 1 == count && ctx.effective_drop_indicator() == Some(count)
    });

    let slot_btn_ref = NodeRef::<html::Button>::new();
    let id_for_canvas = Signal::stored(project_id.clone());
    let id_for_drag = project_id.clone();
    let id_for_click = project_id.clone();
    let id_for_keydown = project_id.clone();
    let id_for_unpin = project_id;

    view! {
        <div
            data-hotbar-slot=""
            class="group/slot relative"
            on:pointerenter=move |_| set_hovered.set(true)
            on:pointerleave=move |_| set_hovered.set(false)
        >
            <DropIndicator visible=show_leading_indicator edge=DropIndicatorEdge::Leading />

            <button
                node_ref=slot_btn_ref
                type="button"
                data-hotbar-slot-btn=""
                class=move || slot_button_class(is_dragged_source.get())
                aria-label=move || format!("Switch to {} (Alt+{})", project_name.get(), digit.get())
                aria-describedby=tooltip_id.clone()
                aria-current=move || is_active.get().then_some("page")
                on:pointerdown=move |event: PointerEvent| {
                    ctx.begin_slot_drag(&event, id_for_drag.clone(), project_name.get_untracked());
                }
                on:keydown=move |event: KeyboardEvent| {
                    handle_slot_keydown(&event, ctx, &id_for_keydown, project_name, slot_btn_ref);
                }
                on:click=move |_| {
                    if ctx.take_suppressed_click(&id_for_click) {
                        return;
                    }
                    ctx.activate_project(id_for_click.clone());
                }
            >
                <span class=move || tile_wrap_class(is_active.get())>
                    <HotbarTileCanvas
                        project_id=id_for_canvas
                        initial=initial
                        digit=digit
                        active=is_active
                        hovered=hovered
                        theme=ctx.theme()
                        repaint_tick=ctx.repaint_tick()
                    />
                </span>
                <Show when=move || is_active.get()>
                    <span
                        class="pointer-events-none absolute left-1/2 bottom-0 -translate-x-1/2 w-[10px] h-[2.5px] rounded-full bg-[color-mix(in_oklch,var(--text-strong)_72%,transparent)]"
                        aria-hidden="true"
                    ></span>
                </Show>
            </button>

            <DropIndicator visible=show_trailing_indicator edge=DropIndicatorEdge::Trailing />

            <button
                type="button"
                class=move || unpin_button_class(is_dragging.get())
                aria-label=move || format!("Unpin {}", project_name.get())
                on:click=move |event| {
                    event.stop_propagation();
                    let removed_index = slot_index.get_untracked();
                    ctx.unpin(&id_for_unpin);
                    focus_after_unpin(ctx.pill_ref(), add_btn_ref, removed_index);
                }
            >
                <IconClose class="!w-2.5 !h-2.5 [stroke-width:2.4]" />
            </button>

            <SlotTooltip
                tooltip_id=tooltip_id
                project_name=project_name
                remembered_stage=remembered_stage
                digit=digit
                slot_index=slot_index
                is_dragging=is_dragging
            />
        </div>
    }
}

#[component]
fn SlotTooltip(
    tooltip_id: String,
    project_name: Memo<String>,
    remembered_stage: Signal<&'static str>,
    digit: Signal<String>,
    slot_index: ReadSignal<usize>,
    is_dragging: Memo<bool>,
) -> impl IntoView {
    view! {
        <span
            id=tooltip_id
            class=move || tooltip_class(slot_index.get() == 0, is_dragging.get())
            role="tooltip"
        >
            <strong class="font-semibold">{move || project_name.get()}</strong>
            <span class="text-text-muted text-[11px]">
                {move || format!("{} · Alt+{}", remembered_stage.get(), digit.get())}
            </span>
        </span>
    }
}

fn handle_slot_keydown(
    event: &KeyboardEvent,
    ctx: HotbarCtx,
    project_id: &str,
    project_name: Memo<String>,
    slot_btn_ref: NodeRef<html::Button>,
) {
    if !keyboard_modifiers(event).is_alt_only() {
        return;
    }
    let delta = match event.key().as_str() {
        "ArrowLeft" => -1,
        "ArrowRight" => 1,
        _ => return,
    };
    event.prevent_default();
    event.stop_propagation();
    if ctx.nudge_slot(project_id, &project_name.get_untracked(), delta) {
        focus_button(slot_btn_ref);
    }
}

pub(super) fn focus_button(btn_ref: NodeRef<html::Button>) {
    request_animation_frame(move || {
        if let Some(button) = btn_ref.try_get_untracked().flatten()
            && let Err(err) = button.focus()
        {
            leptos::logging::warn!("hotbar button focus failed: {err:?}");
        }
    });
}

pub(super) fn focus_add_or_last_slot(
    pill_ref: NodeRef<html::Div>,
    add_btn_ref: NodeRef<html::Button>,
) {
    request_animation_frame(move || {
        if let Some(button) = add_btn_ref.try_get_untracked().flatten() {
            if let Err(err) = button.focus() {
                leptos::logging::warn!("hotbar add button focus failed: {err:?}");
            }
            return;
        }
        if let Some(pill) = pill_ref.try_get_untracked().flatten()
            && let Ok(nodes) = pill.query_selector_all(SLOT_BTN_SELECTOR)
            && nodes.length() > 0
            && let Some(last) = nodes
                .item(nodes.length() - 1)
                .and_then(|node| node.dyn_into::<HtmlElement>().ok())
            && let Err(err) = last.focus()
        {
            leptos::logging::warn!("hotbar last slot focus failed: {err:?}");
        }
    });
}

fn focus_after_unpin(
    pill_ref: NodeRef<html::Div>,
    add_btn_ref: NodeRef<html::Button>,
    removed_index: usize,
) {
    request_animation_frame(move || {
        if let Some(pill) = pill_ref.try_get_untracked().flatten()
            && let Ok(nodes) = pill.query_selector_all(SLOT_BTN_SELECTOR)
            && let Ok(index_u32) = u32::try_from(removed_index)
            && let Some(next_slot) = nodes
                .item(index_u32)
                .and_then(|node| node.dyn_into::<HtmlElement>().ok())
        {
            if let Err(err) = next_slot.focus() {
                leptos::logging::warn!("hotbar next slot focus failed: {err:?}");
            }
            return;
        }
        if let Some(button) = add_btn_ref.try_get_untracked().flatten()
            && let Err(err) = button.focus()
        {
            leptos::logging::warn!("hotbar add button focus failed: {err:?}");
        }
    });
}
