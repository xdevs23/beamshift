// SPDX-License-Identifier: AGPL-3.0-only

pub(in crate::settings) const SETTINGS_CORNER_BTN: &str = "bs-rim-hover fixed top-[14px] right-[14px] z-[48] isolate overflow-hidden w-[42px] h-[42px] rounded-[13px] grid place-items-center text-text-muted cursor-pointer [--card-tint:var(--text-strong)] bg-[linear-gradient(180deg,var(--dock-top)_0%,var(--dock-fill)_100%)] backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border),0_18px_44px_-20px_var(--shade)] transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_20px_48px_-18px_var(--shade)] aria-expanded:[--card-tint:var(--info)] aria-expanded:text-text-strong aria-expanded:bg-[linear-gradient(180deg,color-mix(in_oklch,var(--info-bg)_62%,var(--dock-top))_0%,color-mix(in_oklch,var(--info-bg)_38%,var(--dock-fill))_100%)] aria-expanded:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--info-ring)_80%,var(--border-strong)),0_18px_44px_-20px_var(--shade)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 max-[1023px]:top-[calc(4px+env(safe-area-inset-top,0px))] max-[1023px]:right-1.5 max-[1023px]:w-10 max-[1023px]:h-10 max-[1023px]:rounded-[11px] max-[639px]:top-[calc(7px+env(safe-area-inset-top,0px))] max-[639px]:right-1 max-[639px]:w-[34px] max-[639px]:h-[34px] max-[639px]:rounded-[9px]";

pub(in crate::settings) const SETTINGS_SCRIM: &str = "fixed inset-0 z-[38] flex items-center justify-center pt-[72px] px-5 pb-16 bg-dock-scrim backdrop-blur-[6px] max-[820px]:z-[70] max-[820px]:p-0 max-[820px]:items-stretch max-[820px]:bg-dock-fill-solid max-[820px]:backdrop-blur-none";

pub(in crate::settings) const SETTINGS_SHEET: &str = "relative w-[min(1140px,100%)] h-[min(740px,100%)] !rounded-2xl flex flex-col overflow-hidden max-[820px]:w-full max-[820px]:h-full max-[820px]:!rounded-none max-[820px]:border-0 max-[820px]:shadow-none max-[820px]:bg-dock-fill-solid max-[820px]:[--scroll-fade-bg:var(--dock-fill-solid)] max-[820px]:backdrop-blur-none";

pub(in crate::settings) const SETTINGS_HEAD: &str = "flex-none h-[52px] pr-[14px] pl-[18px] flex items-center justify-between gap-3 border-b border-divider bg-[color-mix(in_oklch,var(--dock-fill-solid)_65%,transparent)] max-[820px]:h-auto max-[820px]:min-h-[52px] max-[820px]:pt-[max(8px,env(safe-area-inset-top,0px))] max-[820px]:pb-2 max-[820px]:pl-[max(14px,env(safe-area-inset-left,0px))] max-[820px]:pr-[max(14px,env(safe-area-inset-right,0px))] max-[820px]:bg-dock-fill-solid";

pub(in crate::settings) const SETTINGS_SHEET_BACK: &str = "hidden max-[820px]:grid w-11 h-11 -ml-2.5 rounded-[10px] place-items-center text-text-strong cursor-pointer flex-none transition-colors duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_HEAD_ICON_DESK: &str =
    "inline-flex items-center text-text-muted max-[820px]:hidden";

pub(in crate::settings) const SETTINGS_MOBILE_STRIP: &str = "hidden max-[820px]:flex flex-none py-2 px-3 border-b border-divider bg-[var(--rail-bg)] overflow-x-auto gap-1.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden";

pub(in crate::settings) const SETTINGS_BODY: &str = "flex-1 min-h-0 flex overflow-hidden";

pub(in crate::settings) const SETTINGS_NAV_RAIL: &str = "flex-none w-[196px] py-3 px-2.5 border-r border-divider bg-[var(--rail-bg)] flex flex-col gap-0.5 overflow-y-auto max-[820px]:hidden";

pub(in crate::settings) const SETTINGS_RAIL_BTN: &str = "bs-rim-row w-full h-9 px-2.5 rounded-[9px] flex items-center justify-between gap-[9px] text-[13px] font-medium text-text-muted cursor-pointer text-left transition-[background-color,color,box-shadow] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong aria-[current=page]:bg-dock-active aria-[current=page]:text-text-strong aria-[current=page]:font-[580] aria-[current=page]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2";

pub(in crate::settings) const SETTINGS_RAIL_SEP: &str = "h-px my-[7px] mx-1.5 bg-divider";

pub(in crate::settings) const SETTINGS_STAGE: &str =
    "flex-1 min-w-0 min-h-0 flex flex-col overflow-hidden";

pub(in crate::settings) const SETTINGS_INSPECTOR: &str =
    "flex-1 min-w-0 min-h-0 flex flex-col overflow-hidden";

pub(in crate::settings) const SETTINGS_INSPECTOR_HEAD: &str = "flex-none py-3 px-4 border-b border-divider flex items-center justify-between gap-2.5 flex-wrap";

pub(in crate::settings) const SETTINGS_INSPECTOR_BODY: &str = "flex-1 min-h-0 overflow-y-auto overscroll-contain pt-[14px] px-[18px] pb-5 max-[820px]:pb-[calc(20px+env(safe-area-inset-bottom,0px))] flex flex-col gap-3 [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent] [&>*]:shrink-0";

pub(in crate::settings) const SETTINGS_ROW: &str = "bs-rim-row flex-none flex items-center justify-between gap-[14px] py-3 px-[14px] rounded-[10px] bg-card-bg shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border)]";

pub(in crate::settings) const SETTINGS_ROW_COL: &str = "bs-rim-row flex-none flex flex-col items-stretch py-3 px-[14px] rounded-[10px] bg-card-bg shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border)]";

pub(in crate::settings) const SETTINGS_ROW_COPY: &str = "flex flex-col gap-0.5 min-w-0";

pub(in crate::settings) const SETTINGS_CLOSE_DESK: &str = "w-[30px] h-[30px] rounded-lg grid place-items-center text-text-muted cursor-pointer flex-none transition-colors duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 max-[820px]:hidden";

pub(in crate::settings) const SETTINGS_ICON_BTN_XS: &str = "w-6 h-6 rounded-lg grid place-items-center text-text-muted cursor-pointer flex-none transition-colors duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_ICON_BTN_SM: &str = "w-7 h-7 max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-lg grid place-items-center text-text-muted cursor-pointer flex-none transition-colors duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_ICON_BTN_MD: &str = "w-8 h-8 max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-lg grid place-items-center text-text-muted cursor-pointer flex-none transition-colors duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_BTN: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-[11px] rounded-lg text-[12.4px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,opacity] duration-[140ms] motion-reduce:transition-none enabled:hover:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_BTN_PRIMARY: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-3 rounded-lg text-[12.4px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_BTN_PRIMARY_SM: &str = "inline-flex items-center justify-center gap-1.5 h-8 max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-3 rounded-lg text-[12.4px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_FIELD: &str = "w-full h-[34px] max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-lg border-0 bg-field text-text-strong text-[13px] max-[820px]:text-[16px] [@media(pointer:coarse)]:text-[16px] placeholder:text-text-faint shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-[140ms] motion-reduce:transition-none focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]";

pub(in crate::settings) const SETTINGS_FIELD_MONO: &str = "w-full h-[34px] max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-lg border-0 bg-field text-text-strong font-mono text-[12.2px] max-[820px]:text-[16px] [@media(pointer:coarse)]:text-[16px] placeholder:text-text-faint shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-[140ms] motion-reduce:transition-none focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]";

pub(in crate::settings) const SETTINGS_FIELD_INLINE_RENAME: &str = "flex-1 min-w-[160px] h-8 px-2.5 rounded-lg border-0 bg-field text-text-strong text-[12.4px] placeholder:text-text-faint shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-[140ms] motion-reduce:transition-none focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]";

pub(in crate::settings) const SETTINGS_PICKER_TRIGGER: &str = "w-full h-[34px] px-2.5 rounded-lg bg-field text-text-strong text-[13px] flex items-center justify-between gap-2 cursor-pointer shadow-[inset_0_0_0_1px_var(--border)] transition-[box-shadow,background-color] duration-[140ms] motion-reduce:transition-none hover:shadow-[inset_0_0_0_1px_var(--border-strong)] aria-expanded:shadow-[inset_0_0_0_1px_var(--focus)] disabled:opacity-50 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub(in crate::settings) const SETTINGS_MENU_OPT: &str = "w-full min-h-[30px] py-[5px] px-2 rounded-[7px] flex items-center gap-2 text-[12.4px] text-text text-left cursor-pointer transition-colors duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[560]";

pub(in crate::settings) const SEG_WELL: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";

pub(in crate::settings) const SEG_BTN: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] font-medium whitespace-nowrap text-text-muted cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-pressed:bg-dock-active aria-pressed:text-text-strong aria-pressed:font-[580] aria-pressed:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[580] aria-selected:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] aria-checked:bg-dock-active aria-checked:text-text-strong aria-checked:font-[580] aria-checked:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] [@media(max-width:820px),(pointer:coarse)]:min-h-11 [@media(max-width:820px),(pointer:coarse)]:h-auto [@media(max-width:820px),(pointer:coarse)]:px-3 [@media(max-width:820px),(pointer:coarse)]:text-[12.5px]";

pub(in crate::settings) const SEARCH_FIELD: &str = "inline-flex items-center gap-1.5 h-[26px] px-2 rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-150 motion-reduce:transition-none focus-within:shadow-[inset_0_0_0_1px_var(--focus)] [@media(max-width:820px),(pointer:coarse)]:min-h-11 [@media(max-width:820px),(pointer:coarse)]:h-auto [@media(max-width:820px),(pointer:coarse)]:px-2.5";

pub(in crate::settings) const SEARCH_FIELD_INPUT: &str = "min-w-0 flex-1 bg-transparent border-0 text-[12px] text-text-strong placeholder:text-text-faint outline-none [@media(max-width:767px),(pointer:coarse)]:text-[16px]";

pub(in crate::settings) const GAUGE_PILL: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";

pub(in crate::settings) const GAUGE_PILL_INFO: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)]";

pub(in crate::settings) const GAUGE_PILL_DONE: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-done bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)]";

pub(in crate::settings) const GAUGE_PILL_WARN: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-warn bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)]";

pub(in crate::settings) const GAUGE_PILL_REVIEW: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-review bg-review-bg shadow-[inset_0_0_0_1px_var(--review-ring)]";

pub(in crate::settings) const GAUGE_PILL_DANGER: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)]";
