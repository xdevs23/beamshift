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
                    <div class="cross-project-strip">
                        <span class="inline-flex items-center gap-1.5 min-w-0">
                            {project_tile(&pid, &name, TileSize::Small)}
                            <span class="truncate">
                                "Editing item in "
                                <strong class="font-semibold text-text-strong">{name}</strong>
                            </span>
                        </span>
                        <button
                            type="button"
                            class="cross-project-jump"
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
