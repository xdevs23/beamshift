// SPDX-License-Identifier: AGPL-3.0-only

pub(in super::super) const ROLE_SECTION_TITLE: &str =
    "font-display text-[14px] font-[620] text-text-strong m-0 pb-0.5";

pub(in super::super) const ROLE_SECTION_TITLE_NEXT: &str =
    "font-display text-[14px] font-[620] text-text-strong m-0 pt-[14px] pb-0.5";

pub(super) const ROLE_DEFAULTS: &str = "flex flex-col gap-1.5 max-w-[740px]";

pub(super) const ROLE_BLOCK_CLOSED: &str = "rounded-[10px] bg-card-bg shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border)] transition-[background-color,box-shadow] duration-[140ms] motion-reduce:transition-none hover:bg-card-bg-hover";

pub(super) const ROLE_BLOCK_OPEN: &str = "rounded-[10px] bg-[color-mix(in_oklch,var(--card-bg)_82%,var(--canvas-deep))] shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,box-shadow] duration-[140ms] motion-reduce:transition-none";

pub(super) const ROLE_BLOCK_RIM: &str =
    "bs-rim-row rounded-[10px] bg-transparent hover:bg-transparent";

pub(super) const ROLE_HEAD: &str = "group w-full min-h-[54px] max-[820px]:min-h-[58px] py-2.5 px-[14px] rounded-[10px] flex items-center gap-3 max-[820px]:flex-wrap max-[820px]:gap-y-1.5 cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";

pub(super) const ROLE_HEAD_ICON: &str = "text-text-muted inline-flex items-center flex-none";

pub(super) const ROLE_HEAD_COPY: &str =
    "flex flex-col gap-0.5 flex-1 min-w-0 text-left max-[820px]:basis-[72%]";

pub(super) const ROLE_HEAD_DESC: &str =
    "text-[11.8px] text-text-muted truncate max-[820px]:whitespace-normal";

pub(super) const ROLE_SAVED_OFF: &str = "text-[11.5px] font-[540] text-done opacity-0 transition-opacity duration-[180ms] motion-reduce:transition-none flex-none";

pub(super) const ROLE_SAVED_ON: &str = "text-[11.5px] font-[540] text-done opacity-100 transition-opacity duration-[180ms] motion-reduce:transition-none flex-none";

pub(super) const ROLE_SUMMARY: &str = "flex-none max-w-[280px] inline-flex items-center gap-2 text-[12.6px] text-text-strong max-[820px]:w-full max-[820px]:max-w-full max-[820px]:pl-7 max-[820px]:justify-between";

pub(super) const ROLE_EFFORT: &str = "text-text-muted font-normal flex-none";

pub(super) const ROLE_FALLBACK_MORE: &str =
    "font-mono text-[11.4px] text-text-muted tabular-nums flex-none";

pub(super) const ROLE_CARET: &str = "text-text-muted transition-[rotate] duration-150 motion-reduce:transition-none group-aria-expanded:rotate-180 !w-3 !h-3 flex-none";

pub(super) const ROLE_OPT_META: &str = "text-[11px] font-normal text-text-muted ml-auto flex-none";

pub(super) const ROLE_CHAIN_PANEL: &str = "[--role-handle-w:26px] max-[820px]:[--role-handle-w:44px] [--role-gap:8px] mx-[14px] pt-1.5 pb-2.5 border-t border-divider flex flex-col";

pub(super) const ROLE_CHAIN_ITEM: &str = "relative flex items-center gap-[var(--role-gap)] py-[7px] transition-opacity duration-[120ms] motion-reduce:transition-none max-[820px]:flex-wrap";

pub(super) const ROLE_CHAIN_DROP_BEFORE: &str = "before:content-[''] before:absolute before:inset-x-0 before:-top-px before:h-0.5 before:rounded-[2px] before:bg-info before:pointer-events-none before:z-[4]";

pub(super) const ROLE_CHAIN_DROP_AFTER: &str = "after:content-[''] after:absolute after:inset-x-0 after:-bottom-px after:h-0.5 after:rounded-[2px] after:bg-info after:pointer-events-none after:z-[4]";

pub(super) const ROLE_DRAG_HANDLE: &str = "w-[var(--role-handle-w)] h-[34px] max-[820px]:h-11 rounded-[7px] grid place-items-center flex-none text-text-muted cursor-grab active:cursor-grabbing select-none transition-colors duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong";

pub(super) const ROLE_DRAG_HANDLE_DISABLED: &str = "w-[var(--role-handle-w)] h-[34px] max-[820px]:h-11 rounded-[7px] grid place-items-center flex-none text-text-muted select-none opacity-35 cursor-default pointer-events-none";

pub(super) const ROLE_SLOT_ANCHOR: &str = "relative flex-1 min-w-0 max-w-[340px] max-[820px]:max-w-none max-[820px]:basis-[calc(100%-var(--role-handle-w)-var(--role-gap))]";

pub(super) const ROLE_TRIGGER: &str = "group w-full h-[34px] max-[820px]:min-h-11 max-[820px]:h-auto pl-[11px] pr-2.5 rounded-lg flex items-center gap-2 text-[12.6px] text-text-strong bg-field shadow-[inset_0_0_0_1px_var(--border)] cursor-pointer transition-shadow duration-[140ms] motion-reduce:transition-none enabled:hover:shadow-[inset_0_0_0_1px_var(--border-strong)] aria-expanded:shadow-[inset_0_0_0_1px_var(--focus)] disabled:opacity-50 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(super) const ROLE_SLOT_ACTIONS: &str = "inline-flex items-center gap-0.5 flex-none ml-auto max-[820px]:w-full max-[820px]:justify-end max-[820px]:pl-[calc(var(--role-handle-w)+var(--role-gap))]";

pub(super) const ROLE_SLOT_BTN: &str = "w-7 h-7 max-[820px]:w-11 max-[820px]:h-11 rounded-[7px] grid place-items-center flex-none text-text-muted cursor-pointer transition-[background-color,color,opacity] duration-[120ms] motion-reduce:transition-none enabled:hover:bg-dock-hover enabled:hover:text-text-strong disabled:opacity-35 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(super) const ROLE_ADD_ANCHOR: &str = "relative self-start pl-[calc(var(--role-handle-w)+var(--role-gap))] max-[820px]:pl-0 pt-1.5 border-t border-divider w-full";

pub(super) const ROLE_ADD_ANCHOR_OPEN: &str = "relative self-start pl-[calc(var(--role-handle-w)+var(--role-gap))] max-[820px]:pl-0 pt-1.5 border-t border-divider w-full z-20";

pub(super) const ROLE_ADD_BTN: &str = "h-[30px] max-[820px]:min-h-11 max-[820px]:h-auto px-2.5 max-[820px]:px-3 rounded-lg inline-flex items-center gap-1.5 text-[12.2px] font-[540] text-text-muted cursor-pointer transition-[background-color,color,opacity] duration-[130ms] motion-reduce:transition-none enabled:hover:bg-dock-hover enabled:hover:text-text-strong disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(super) const ROLE_POPOVER_MOBILE_INLINE: &str = "max-[820px]:!static max-[820px]:!w-full max-[820px]:!min-w-0 max-[820px]:!max-w-none max-[820px]:!max-h-none max-[820px]:mt-1.5 max-[820px]:pt-0.5 max-[820px]:px-0 max-[820px]:pb-0 max-[820px]:rounded-none max-[820px]:bg-transparent max-[820px]:shadow-none max-[820px]:backdrop-blur-none max-[820px]:backdrop-saturate-100";

pub(super) const ROLE_PICKER: &str = "pt-0.5 px-0.5 pb-1 flex flex-col";

pub(super) const ROLE_PICKER_LABEL: &str =
    "pt-[7px] px-2 pb-1 text-[11px] font-semibold text-text-muted";

pub(super) const ROLE_PICKER_SEP: &str = "h-px mt-[5px] mx-1 mb-0.5 bg-divider flex-none";

pub(super) const ROLE_OPT: &str = "w-full min-h-[30px] max-[820px]:min-h-11 py-[5px] px-2 max-[820px]:py-2 max-[820px]:px-2.5 rounded-[7px] flex items-center justify-between gap-2.5 text-[12.4px] text-text text-left cursor-pointer transition-[background-color,color,opacity] duration-[120ms] motion-reduce:transition-none enabled:hover:bg-dock-hover enabled:hover:text-text-strong aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[580] disabled:opacity-50 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";

pub(super) const ROLE_EFFORT_ROW: &str = "m-0.5 grid grid-flow-col auto-cols-[minmax(max-content,1fr)] gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";

pub(super) const ROLE_EFFORT_BTN: &str = "inline-flex items-center justify-center gap-1.5 h-7 max-[820px]:h-11 px-2 max-[820px]:px-3 rounded-[7.5px] text-[12px] max-[820px]:text-[12.5px] font-medium whitespace-nowrap text-text-muted cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-checked:bg-dock-active aria-checked:text-text-strong aria-checked:font-[580] aria-checked:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)]";
