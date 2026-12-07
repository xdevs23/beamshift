// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::icons::IconSquareDashed;
use crate::styles::TILE_BASE;

const TILE_SMALL: &str =
    "w-5 h-5 flex-none rounded-md grid place-items-center font-bold text-[10.5px] text-on-tile";

const SCRATCH_TILE: &str = "w-[26px] h-[26px] flex-none rounded-[7px] grid place-items-center bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]";

const SCRATCH_TILE_SMALL: &str = "w-5 h-5 flex-none rounded-md grid place-items-center bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileSize {
    Regular,
    Small,
}

pub fn project_tile(project_id: &str, name: &str, size: TileSize) -> impl IntoView + use<> {
    let base = match size {
        TileSize::Regular => TILE_BASE,
        TileSize::Small => TILE_SMALL,
    };
    view! {
        <span class=format!("{base} {}", tile_class(project_id)) aria-hidden="true">
            {project_initial(name)}
        </span>
    }
}

#[component]
pub fn ScratchTile(size: TileSize) -> impl IntoView {
    match size {
        TileSize::Regular => view! {
            <span class=SCRATCH_TILE aria-hidden="true">
                <IconSquareDashed class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        TileSize::Small => view! {
            <span class=SCRATCH_TILE_SMALL aria-hidden="true">
                <IconSquareDashed class="!w-3 !h-3 stroke-2" />
            </span>
        }
        .into_any(),
    }
}

#[component]
pub fn ScratchPill() -> impl IntoView {
    view! {
        <span class="h-[18px] px-[7px] flex-none rounded-full inline-flex items-center text-[10.5px] font-semibold tracking-[0.02em] text-text-muted bg-hover shadow-[inset_0_0_0_1px_var(--border-strong)] whitespace-nowrap">
            "Scratch"
        </span>
    }
}

fn tile_class(id: &str) -> &'static str {
    let hash = id.bytes().fold(0_u8, u8::wrapping_add);
    match hash % 4 {
        0 => "bg-tile-1",
        1 => "bg-tile-2",
        2 => "bg-tile-3",
        _ => "bg-tile-4",
    }
}

fn project_initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map_or_else(|| String::from("P"), |ch| ch.to_uppercase().to_string())
}
