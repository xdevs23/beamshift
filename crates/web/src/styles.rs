// SPDX-License-Identifier: AGPL-3.0-only

pub const GLASS: &str = "bg-glass-fill backdrop-blur-[26px] backdrop-saturate-150 rounded-[10px] shadow-[inset_0_1px_0_0_var(--rim),inset_0_0_0_1px_var(--edge),0_28px_70px_-18px_var(--shade)]";

pub const GLASS_SHEET: &str = "bg-glass-sheet backdrop-blur-[26px] backdrop-saturate-150 rounded-[10px] shadow-[inset_0_1px_0_0_var(--rim),inset_0_0_0_1px_var(--edge),0_28px_70px_-18px_var(--shade)]";

pub const RISE: &str = "motion-safe:animate-rise";

pub const BTN: &str = "inline-flex items-center justify-center gap-2 min-h-[38px] px-3.5 rounded-[7px] font-medium text-[13.5px] whitespace-nowrap text-text bg-glass-hover hover:bg-glass-raised transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_PRIMARY: &str = "inline-flex items-center justify-center gap-2 min-h-[38px] px-3.5 rounded-[7px] font-medium text-[13.5px] whitespace-nowrap bg-accent text-on-accent hover:opacity-90 disabled:bg-glass-hover disabled:text-text-faint transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_DANGER: &str = "inline-flex items-center justify-center gap-2 min-h-[38px] px-3.5 rounded-[7px] font-medium text-[13.5px] whitespace-nowrap bg-danger text-on-danger hover:opacity-90 transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_DANGER_GHOST: &str = "inline-flex items-center justify-center gap-2 min-h-[38px] px-3.5 rounded-[7px] font-medium text-[13.5px] whitespace-nowrap text-danger-text bg-transparent hover:bg-glass-hover transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_COMPACT: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap text-text bg-glass-hover hover:bg-glass-raised transition-colors cursor-pointer disabled:cursor-default";

pub const BTN_COMPACT_PRIMARY: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap bg-accent text-on-accent hover:opacity-90 disabled:bg-glass-hover disabled:text-text-faint transition-colors cursor-pointer disabled:cursor-default";

pub const BTN_COMPACT_DANGER: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap bg-danger text-on-danger hover:opacity-90 transition-colors cursor-pointer disabled:cursor-default";

pub const ICON_BTN: &str = "w-10 h-10 grid place-items-center rounded-[7px] text-text-muted hover:bg-glass-hover hover:text-text transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const SIDE_SHEET: &str = "fixed z-[25] top-[84px] right-4 bottom-[92px] w-[min(440px,calc(100vw-32px))] max-sm:inset-0 max-sm:z-[35] max-sm:w-auto max-sm:rounded-none max-sm:px-4 max-sm:pt-2.5 max-sm:pb-6 flex flex-col overflow-hidden px-4 pt-2.5 pb-3.5 gap-2.5 bg-glass-sheet backdrop-blur-[26px] backdrop-saturate-150 rounded-[10px] shadow-[inset_0_1px_0_0_var(--rim),inset_0_0_0_1px_var(--edge),0_28px_70px_-18px_var(--shade)] motion-safe:animate-rise";

pub const SHEET_EMPTY: &str =
    "mt-4 p-4 rounded-[7px] bg-well text-text-muted text-[13.5px] leading-normal";

pub const CARD: &str =
    "flex flex-col gap-[7px] px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--edge)]";

pub const CARD_DONE: &str = "flex flex-col gap-[7px] px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--done)_42%,transparent)]";

pub const CARD_CLEARED: &str = "flex flex-col gap-[7px] px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--edge)] opacity-70";

pub const BADGE: &str = "inline-flex items-center gap-1 h-6 px-[7px] rounded-[5px] bg-glass-hover text-text text-[12.5px] font-semibold font-mono [font-variant-ligatures:none]";

pub const SELECT_SM: &str = "h-[26px] px-1.5 rounded-[5px] border-0 bg-field text-text-muted hover:text-text text-[12.5px] font-mono shadow-[inset_0_0_0_1px_var(--edge)] cursor-pointer";

pub const INPUT_INLINE: &str = "w-full min-w-0 h-8 px-[9px] rounded-md border-0 bg-field text-[13px] shadow-[inset_0_0_0_1px_var(--edge)] focus-visible:outline-2 focus-visible:outline-focus";

pub const GACT: &str = "h-[26px] px-2 rounded-[5px] text-xs font-medium text-text-muted hover:bg-glass-hover hover:text-text transition-colors cursor-pointer disabled:cursor-default";

pub const GACT_DANGER: &str = "h-[26px] px-2 rounded-[5px] text-xs font-medium ml-auto text-text-faint hover:bg-glass-hover hover:text-danger-text transition-colors cursor-pointer disabled:cursor-default";

pub const ICON_SVG: &str = "w-[18px] h-[18px] flex-none fill-none stroke-current [stroke-width:1.6] [stroke-linecap:round] [stroke-linejoin:round] pointer-events-none";

pub const DOT_LIVE: &str = "w-[7px] h-[7px] rounded-full flex-none bg-live";

pub const DOT_WARN: &str = "w-[7px] h-[7px] rounded-full flex-none bg-warn";

pub const DOT_OFF: &str = "w-[7px] h-[7px] rounded-full flex-none bg-text-faint";

pub const TILE_BASE: &str = "w-7 h-7 flex-none rounded-[5px] grid place-items-center font-bold text-[13px] text-on-tile shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--on-tile)_24%,transparent)]";

pub const ROW_BTN: &str = "w-full flex-1 min-w-0 min-h-[44px] flex items-center gap-2.5 px-2.5 py-1.5 rounded-md text-left hover:bg-glass-hover focus-visible:bg-glass-hover aria-[current=true]:bg-glass-raised transition-colors cursor-pointer";
