// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::tiles::{TileSize, project_tile};

use super::SidepaneCtx;

#[component]
pub fn CrossProjectStrip(sidepane: SidepaneCtx) -> impl IntoView {
    let cross_info = Memo::new(move |_| {
        let tab = sidepane.active_tab()?;
        let is_cross = sidepane
            .active_project_id
            .with(|active| tab.is_cross_project(active.as_deref()));
        if !is_cross {
            return None;
        }
        let pid = tab.project_id().to_owned();
        let name = sidepane.project_name(&pid);
        Some((pid, name, tab.board_item()))
    });

    view! {
        <Show when=move || cross_info.with(Option::is_some)>
            {move || cross_info.get().map(|(pid, name, item)| {
                let jump_pid = pid.clone();
                view! {
                    <div class="flex items-center justify-between gap-2 py-[7px] px-3.5 bg-info-bg border-b border-info-ring text-[12px] text-text flex-none">
                        <span class="inline-flex items-center gap-1.5 min-w-0">
                            {project_tile(&pid, &name, TileSize::Small)}
                            <span class="truncate">
                                "Editing item in "
                                <strong class="font-semibold text-text-strong">{name}</strong>
                            </span>
                        </span>
                        <button
                            type="button"
                            class="text-[11.8px] font-[580] text-info py-0.5 px-[7px] rounded-[6px] flex-none cursor-pointer hover:bg-[color-mix(in_oklch,var(--info)_14%,transparent)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 motion-safe:transition-[background-color] motion-safe:duration-[120ms] motion-safe:ease-[ease]"
                            on:click=move |_| sidepane.switch_to_tab_project(&jump_pid, item)
                        >
                            "Switch project"
                        </button>
                    </div>
                }
            })}
        </Show>
    }
}
