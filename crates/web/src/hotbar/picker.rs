// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ProjectRecord;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, KeyboardEvent};

use super::HotbarCtx;
use super::slots::{focus_add_or_last_slot, focus_button};
use crate::styles::POP_SHEET;
use crate::tiles::{TileSize, project_tile};

#[component]
pub(super) fn HotbarDropupPicker(
    ctx: HotbarCtx,
    add_btn_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Div>::new();

    let focus_on_open = Effect::new(move |_| {
        if dialog_ref.get().is_none() {
            return;
        }
        request_animation_frame(move || {
            let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
                return;
            };
            let first_button = dialog
                .query_selector("button")
                .ok()
                .flatten()
                .and_then(|el| el.dyn_into::<HtmlElement>().ok());
            let target: &HtmlElement = first_button.as_ref().map_or(&dialog, |btn| btn);
            if let Err(err) = target.focus() {
                leptos::logging::warn!("hotbar picker focus failed: {err:?}");
            }
        });
    });
    on_cleanup(move || focus_on_open.stop());

    let on_keydown = move |event: KeyboardEvent| {
        if event.key() == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            ctx.close_picker();
            focus_button(add_btn_ref);
        }
    };

    view! {
        <div
            node_ref=dialog_ref
            role="dialog"
            aria-label="Pin project to hotbar"
            tabindex="-1"
            on:keydown=on_keydown
            class=format!(
                "{POP_SHEET} absolute bottom-[calc(100%+10px)] left-0 w-[260px] max-h-[min(360px,calc(100vh-140px))] p-1.5 flex flex-col gap-0.5 z-50 focus:outline-none"
            )
        >
            <div class="px-[9px] pt-[5px] pb-1 text-[11px] font-semibold text-text-muted">
                "Pin project to hotbar"
            </div>
            <div class="overflow-y-auto overscroll-contain [scrollbar-width:thin] flex flex-col gap-0.5">
                {move || {
                    let all_projects = ctx.recent_projects();
                    let unpinned: Vec<ProjectRecord> = ctx.unpinned_projects(&all_projects);
                    if all_projects.is_empty() {
                        return view! {
                            <div class="px-2.5 py-2 text-xs text-text-muted">"No projects added yet."</div>
                        }
                        .into_any();
                    }
                    if unpinned.is_empty() {
                        return view! {
                            <div class="px-2.5 py-2 text-xs text-text-muted">"All projects are pinned."</div>
                        }
                        .into_any();
                    }
                    unpinned
                        .into_iter()
                        .map(|project| {
                            let pin_id = project.id.clone();
                            let stage_text = ctx.stage_for(&project.id).label();
                            view! {
                                <button
                                    type="button"
                                    class="w-full rounded-[9px] px-[9px] py-[7px] flex items-center gap-[9px] text-left text-text-strong text-[13px] font-medium hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer"
                                    on:click=move |_| {
                                        ctx.pin(&pin_id);
                                        ctx.close_picker();
                                        focus_add_or_last_slot(ctx.pill_ref(), add_btn_ref);
                                    }
                                >
                                    {project_tile(&project.id, &project.name, TileSize::Regular)}
                                    <span class="flex-1 min-w-0 truncate">{project.name}</span>
                                    <span class="flex-none text-[11px] text-text-muted">{stage_text}</span>
                                </button>
                            }
                        })
                        .collect_view()
                        .into_any()
                }}
            </div>
        </div>
    }
}
