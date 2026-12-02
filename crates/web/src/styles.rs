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

pub const BTN_COMPACT: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap text-text bg-hover hover:bg-active transition-colors cursor-pointer disabled:cursor-default";

pub const BTN_COMPACT_PRIMARY: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap bg-brand text-on-brand hover:opacity-90 disabled:bg-hover disabled:text-text-faint transition-opacity cursor-pointer disabled:cursor-default";

pub const BTN_COMPACT_DANGER: &str = "inline-flex items-center justify-center gap-1.5 min-h-[30px] px-2.5 rounded-[7px] font-medium text-[12.5px] whitespace-nowrap bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:opacity-90 transition-opacity cursor-pointer disabled:cursor-default";

pub const ICON_BTN: &str = "w-9 h-9 grid place-items-center rounded-[9px] text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const SIDE_SHEET: &str = "fixed z-[55] top-[72px] right-4 bottom-4 w-[min(440px,calc(100vw-32px))] max-sm:inset-0 max-sm:z-[65] max-sm:w-auto max-sm:rounded-none max-sm:px-4 max-sm:pt-2.5 max-sm:pb-6 flex flex-col overflow-hidden px-4 pt-2.5 pb-3.5 gap-2.5 bg-glass-sheet backdrop-blur-2xl rounded-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_24px_60px_-16px_var(--shade)] motion-safe:animate-rise";

pub const SHEET_EMPTY: &str =
    "mt-4 p-4 rounded-xl bg-well text-text-muted text-[13.5px] leading-normal";

pub const CARD: &str = "flex flex-col gap-[7px] px-3 py-2.5 rounded-xl bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]";

pub const CARD_DONE: &str = "flex flex-col gap-[7px] px-3 py-2.5 rounded-xl bg-surface shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--done)_42%,transparent)]";

pub const CARD_CLEARED: &str = "flex flex-col gap-[7px] px-3 py-2.5 rounded-xl bg-surface shadow-[inset_0_0_0_1px_var(--border)] opacity-70";

pub const BADGE: &str = "inline-flex items-center gap-1 h-6 px-[7px] rounded-[5px] bg-hover text-text text-[12.5px] font-semibold font-mono [font-variant-ligatures:none]";

pub const SELECT_SM: &str = "h-[26px] px-1.5 rounded-[5px] border-0 bg-field text-text-muted hover:text-text text-[12.5px] font-mono shadow-[inset_0_0_0_1px_var(--border)] cursor-pointer";

pub const INPUT_INLINE: &str = "w-full min-w-0 h-8 px-[9px] rounded-md border-0 bg-field text-[13px] shadow-[inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus";

pub const GACT: &str = "h-[26px] px-2 rounded-[5px] text-xs font-medium text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer disabled:cursor-default";

pub const GACT_DANGER: &str = "h-[26px] px-2 rounded-[5px] text-xs font-medium ml-auto text-text-faint hover:bg-hover hover:text-danger-text transition-colors cursor-pointer disabled:cursor-default";

pub const ICON_SVG: &str = "w-4 h-4 flex-none fill-none stroke-current [stroke-width:1.75] [stroke-linecap:round] [stroke-linejoin:round] pointer-events-none";

pub const DOT_LIVE: &str = "w-[7px] h-[7px] rounded-full flex-none bg-live";

pub const DOT_WARN: &str = "w-[7px] h-[7px] rounded-full flex-none bg-warn";

pub const DOT_OFF: &str = "w-[7px] h-[7px] rounded-full flex-none bg-text-faint";

pub const TILE_BASE: &str = "w-[26px] h-[26px] flex-none rounded-[7px] grid place-items-center font-bold text-xs text-on-tile";

pub const ROW_BTN: &str = "w-full flex-1 min-w-0 min-h-[42px] flex items-center gap-2.5 px-2.5 py-1.5 rounded-[9px] text-left hover:bg-hover focus-visible:bg-hover aria-[current=true]:bg-active transition-colors cursor-pointer";
