// SPDX-License-Identifier: AGPL-3.0-only

pub const ISLAND: &str = "rounded-[14px] bg-glass-fill backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_20px_50px_-18px_var(--shade)]";

pub const POP_SHEET: &str = "rounded-[14px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_22px_54px_-18px_var(--shade)] motion-safe:animate-rise";

pub const GLASS_SHEET: &str = "bg-glass-sheet backdrop-blur-2xl rounded-[14px] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_22px_54px_-18px_var(--shade)]";

pub const STAGE_CARD: &str = "w-[min(460px,100%)] p-7 max-md:p-5 rounded-2xl bg-surface/80 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_12px_36px_-20px_var(--shade)] flex flex-col items-center text-center gap-2.5";

pub const STAGE_ICON_BOX: &str = "w-10 h-10 rounded-[10px] bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text mb-0.5";

pub const NAV_PILL_ACTIVE: &str = "h-9 px-3 max-md:px-2.5 rounded-[9px] inline-flex items-center gap-1.5 max-md:gap-1 text-[13px] max-md:text-[12.5px] whitespace-nowrap transition-colors cursor-pointer flex-none bg-active text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const NAV_PILL_IDLE: &str = "h-9 px-3 max-md:px-2.5 rounded-[9px] inline-flex items-center gap-1.5 max-md:gap-1 text-[13px] max-md:text-[12.5px] whitespace-nowrap transition-colors cursor-pointer flex-none text-text-muted hover:bg-hover hover:text-text-strong font-medium disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const RISE: &str = "motion-safe:animate-rise";

pub const BTN: &str = "inline-flex items-center justify-center gap-2 min-h-9 px-3.5 rounded-[9px] font-medium text-[13px] whitespace-nowrap text-text bg-surface-hi hover:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer disabled:cursor-default disabled:opacity-45 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_PRIMARY: &str = "inline-flex items-center justify-center gap-2 min-h-9 px-3.5 rounded-[9px] font-medium text-[13.5px] whitespace-nowrap bg-brand text-on-brand hover:opacity-90 disabled:bg-hover disabled:text-text-faint transition-opacity cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_DANGER: &str = "inline-flex items-center justify-center gap-2 min-h-9 px-3.5 rounded-[9px] font-medium text-[13px] whitespace-nowrap bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:opacity-90 transition-opacity cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const BTN_DANGER_GHOST: &str = "inline-flex items-center justify-center gap-2 min-h-9 px-3.5 rounded-[9px] font-medium text-[13px] whitespace-nowrap text-danger-text bg-transparent hover:bg-danger-bg transition-colors cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const ICON_BTN: &str = "w-9 h-9 grid place-items-center rounded-[9px] text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const ICON_SVG: &str = "w-4 h-4 flex-none fill-none stroke-current [stroke-width:1.75] [stroke-linecap:round] [stroke-linejoin:round] pointer-events-none";

pub const DOT_LIVE: &str = "w-[7px] h-[7px] rounded-full flex-none bg-live";

pub const DOT_WARN: &str = "w-[7px] h-[7px] rounded-full flex-none bg-warn";

pub const DOT_OFF: &str = "w-[7px] h-[7px] rounded-full flex-none bg-text-faint";

pub const TILE_BASE: &str = "w-[26px] h-[26px] flex-none rounded-[7px] grid place-items-center font-bold text-xs text-on-tile";

pub const ROW_BTN: &str = "w-full flex-1 min-w-0 min-h-[42px] flex items-center gap-2.5 px-2.5 py-1.5 rounded-[9px] text-left hover:bg-hover focus-visible:bg-hover aria-[current=true]:bg-active transition-colors cursor-pointer";
