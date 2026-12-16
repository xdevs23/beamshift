// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::atomic::{AtomicU64, Ordering};

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlElement;

use super::HotbarCtx;
use super::tile_canvas::HotbarTileCanvas;
use crate::icons::IconClose;
use crate::tiles::project_initial;

const SLOT_BTN_SELECTOR: &str = "[data-hotbar-slot-btn]";

static NEXT_TOOLTIP_ID: AtomicU64 = AtomicU64::new(1);

#[component]
pub(super) fn HotbarAddSlot(
    ctx: HotbarCtx,
    add_btn_ref: NodeRef<html::Button>,
    picker_open: Memo<bool>,
    drag_over: ReadSignal<bool>,
    drag_letter: Memo<String>,
) -> impl IntoView {
    let preview_cls = move || {
        if drag_over.get() {
            "w-8 h-9 mr-0 opacity-100 overflow-hidden grid place-items-center rounded-[9px] transition-[width,margin-right,opacity] duration-200 ease-[cubic-bezier(0.22,1,0.36,1)]"
        } else {
            "w-0 h-9 -mr-[2px] opacity-0 overflow-hidden grid place-items-center rounded-[9px] transition-[width,margin-right,opacity] duration-200 ease-[cubic-bezier(0.22,1,0.36,1)]"
        }
    };

    view! {
        <div class=preview_cls aria-hidden="true">
            <div class="w-[26px] h-[26px] rounded-[7px] border-[1.5px] border-dashed border-[color-mix(in_oklch,var(--text-strong)_48%,transparent)] bg-[color-mix(in_oklch,var(--text-strong)_10%,transparent)] grid place-items-center font-bold text-[11px] leading-none text-[color-mix(in_oklch,var(--text-strong)_72%,transparent)]">
                {move || drag_letter.get()}
            </div>
        </div>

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
            <span
                class="w-[26px] h-[26px] rounded-[7px] border-[1.5px] border-dashed border-[color-mix(in_oklch,var(--text-strong)_26%,transparent)] bg-[color-mix(in_oklch,var(--text-strong)_5.5%,transparent)] group-hover:border-[color-mix(in_oklch,var(--text-strong)_44%,transparent)] group-hover:bg-[color-mix(in_oklch,var(--text-strong)_9.5%,transparent)] group-aria-[expanded=true]:border-[color-mix(in_oklch,var(--text-strong)_44%,transparent)] group-aria-[expanded=true]:bg-[color-mix(in_oklch,var(--text-strong)_9.5%,transparent)] transition-[border-color,background-color] duration-150"
                aria-hidden="true"
            ></span>
        </button>
    }
}

#[component]
pub(super) fn HotbarSlot(
    ctx: HotbarCtx,
    project_id: String,
    slot_number: Signal<usize>,
    add_btn_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let (hovered, set_hovered) = signal(false);
    let digit = Signal::derive(move || slot_number.get().to_string());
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

    let id_for_canvas = Signal::stored(project_id.clone());
    let id_for_click = project_id.clone();
    let id_for_unpin = project_id;

    let tile_wrap_cls = move || {
        if is_active.get() {
            "relative w-8 h-8 block -translate-y-px opacity-100 transition-[transform,opacity] duration-150 group-active/btn:scale-[0.93]"
        } else {
            "relative w-8 h-8 block opacity-[0.78] group-hover/btn:opacity-100 group-focus-visible/btn:opacity-100 transition-[transform,opacity] duration-150 group-active/btn:scale-[0.93]"
        }
    };

    let tip_cls = move || {
        let anchor = if slot_number.get() == 1 {
            "left-0"
        } else {
            "left-1/2 -translate-x-1/2"
        };
        format!(
            "pointer-events-none absolute bottom-[calc(100%+10px)] {anchor} translate-y-1 opacity-0 group-hover/slot:opacity-100 group-hover/slot:translate-y-0 group-focus-within/slot:opacity-100 group-focus-within/slot:translate-y-0 transition-[opacity,transform] duration-120 px-2 py-[5px] rounded-lg bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_12px_26px_-10px_var(--shade)] whitespace-nowrap text-[11.5px] text-text-strong inline-flex items-center gap-1.5 z-20"
        )
    };

    view! {
        <div
            class="group/slot relative"
            on:pointerenter=move |_| set_hovered.set(true)
            on:pointerleave=move |_| set_hovered.set(false)
        >
            <button
                type="button"
                data-hotbar-slot-btn=""
                class="group/btn relative w-8 h-9 rounded-[9px] bg-transparent hover:bg-hover grid place-items-center cursor-pointer transition-[background-color,transform] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                aria-label=move || format!("Switch to {} (Alt+{})", project_name.get(), digit.get())
                aria-describedby=tooltip_id.clone()
                aria-current=move || is_active.get().then_some("page")
                on:click=move |_| ctx.activate_project(id_for_click.clone())
            >
                <span class=tile_wrap_cls>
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

            <button
                type="button"
                class="absolute -top-[5px] -left-[5px] z-10 w-4 h-4 rounded-full bg-surface-hi shadow-[inset_0_0_0_1px_var(--border-strong),0_4px_10px_-2px_var(--shade)] text-text-muted hover:text-text-strong grid place-items-center opacity-0 pointer-events-none group-hover/slot:opacity-100 group-hover/slot:pointer-events-auto focus-visible:opacity-100 focus-visible:pointer-events-auto cursor-pointer transition-[opacity,color] duration-120"
                aria-label=move || format!("Unpin {}", project_name.get())
                on:click=move |event| {
                    event.stop_propagation();
                    let removed_index = slot_number.get_untracked().saturating_sub(1);
                    ctx.unpin(&id_for_unpin);
                    focus_after_unpin(ctx.pill_ref(), add_btn_ref, removed_index);
                }
            >
                <IconClose class="!w-2.5 !h-2.5 [stroke-width:2.4]" />
            </button>

            <span id=tooltip_id class=tip_cls role="tooltip">
                <strong class="font-semibold">{move || project_name.get()}</strong>
                <span class="text-text-muted text-[11px]">
                    {move || format!("{} · Alt+{}", remembered_stage.get(), digit.get())}
                </span>
            </span>
        </div>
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
