// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::icons::{IconSquareDashed, IconTerminal};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileColor {
    One,
    Two,
    Three,
    Four,
}

impl TileColor {
    #[must_use]
    pub fn for_project(id: &str) -> Self {
        let sum = id.bytes().fold(0_u8, u8::wrapping_add);
        match (sum & 2 != 0, sum & 1 != 0) {
            (false, false) => Self::One,
            (false, true) => Self::Two,
            (true, false) => Self::Three,
            (true, true) => Self::Four,
        }
    }

    #[must_use]
    pub const fn bg_class(self) -> &'static str {
        match self {
            Self::One => "bg-tile-1",
            Self::Two => "bg-tile-2",
            Self::Three => "bg-tile-3",
            Self::Four => "bg-tile-4",
        }
    }

    #[must_use]
    pub const fn css_var(self) -> &'static str {
        match self {
            Self::One => "--tile-1",
            Self::Two => "--tile-2",
            Self::Three => "--tile-3",
            Self::Four => "--tile-4",
        }
    }
}

pub fn project_tile(project_id: &str, name: &str, size: TileSize) -> impl IntoView + use<> {
    let base = match size {
        TileSize::Regular => TILE_BASE,
        TileSize::Small => TILE_SMALL,
    };
    let color = TileColor::for_project(project_id);
    view! {
        <span class=format!("{base} {}", color.bg_class()) aria-hidden="true">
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
pub fn HomeTerminalTile(size: TileSize) -> impl IntoView {
    match size {
        TileSize::Regular => view! {
            <span class=SCRATCH_TILE aria-hidden="true">
                <IconTerminal class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        TileSize::Small => view! {
            <span class=SCRATCH_TILE_SMALL aria-hidden="true">
                <IconTerminal class="!w-3 !h-3 stroke-2" />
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

#[must_use]
pub fn project_initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map_or_else(|| String::from("P"), |ch| ch.to_uppercase().to_string())
}

#[cfg(test)]
mod tests {
    use super::TileColor;

    #[test]
    fn tile_color_maps_all_four_buckets_consistently() {
        assert_eq!(TileColor::for_project("\x00"), TileColor::One);
        assert_eq!(TileColor::for_project("\x01"), TileColor::Two);
        assert_eq!(TileColor::for_project("\x02"), TileColor::Three);
        assert_eq!(TileColor::for_project("\x03"), TileColor::Four);
        assert_eq!(TileColor::One.bg_class(), "bg-tile-1");
        assert_eq!(TileColor::One.css_var(), "--tile-1");
        assert_eq!(TileColor::Two.bg_class(), "bg-tile-2");
        assert_eq!(TileColor::Two.css_var(), "--tile-2");
        assert_eq!(TileColor::Three.bg_class(), "bg-tile-3");
        assert_eq!(TileColor::Three.css_var(), "--tile-3");
        assert_eq!(TileColor::Four.bg_class(), "bg-tile-4");
        assert_eq!(TileColor::Four.css_var(), "--tile-4");
    }
}
