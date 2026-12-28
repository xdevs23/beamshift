// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RimTone {
    Neutral,
    Info,
    Running,
    Done,
    Warn,
    Failed,
    Bg,
}

impl RimTone {
    #[must_use]
    pub const fn as_data_tone(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Info => "info",
            Self::Running => "running",
            Self::Done => "done",
            Self::Warn => "warn",
            Self::Failed => "failed",
            Self::Bg => "bg",
        }
    }
}

pub const ISLAND: &str = "rounded-[14px] bg-glass-fill backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_20px_50px_-18px_var(--shade)]";

pub const GLASS_CHASSIS: &str = "rounded-[14px] overflow-hidden [--scroll-fade-bg:var(--dock-fill-solid)] bg-[linear-gradient(180deg,var(--dock-top)_0%,var(--dock-fill)_100%)] backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border),0_18px_44px_-22px_var(--shade)]";

pub const GLASS_SHEET: &str = "rounded-[14px] bg-glass-sheet backdrop-blur-2xl [--scroll-fade-bg:var(--glass-sheet-solid)] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_22px_54px_-18px_var(--shade)]";

pub const POP_SHEET: &str = "rounded-[14px] bg-glass-sheet backdrop-blur-2xl [--scroll-fade-bg:var(--glass-sheet-solid)] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_22px_54px_-18px_var(--shade)] motion-safe:animate-rise";

pub const HSCROLL_ROW: &str = "relative flex items-center flex-nowrap overflow-x-auto overflow-y-hidden [-webkit-overflow-scrolling:touch] [scrollbar-width:none] [&::-webkit-scrollbar]:hidden flex-none cursor-grab";

pub const SCROLL_WELL: &str = "group/scroll relative flex flex-col min-h-0";

pub const SCROLL_INNER: &str = "overflow-y-auto overscroll-contain min-h-0 [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent]";

pub const SCROLL_FADE: &str = "pointer-events-none absolute inset-x-0 bottom-0 h-6 opacity-[0.94] motion-safe:transition-opacity motion-safe:duration-150 bg-[linear-gradient(to_bottom,transparent,var(--scroll-fade-bg,var(--dock-fill-solid)))] data-[scroll-fade=false]:opacity-0 group-data-[scroll-fade=false]/scroll:opacity-0";

pub const PROGRESS_RAIL: &str =
    "relative w-full h-[1.5px] bg-divider overflow-hidden [--rail-tone:var(--info)]";

pub const PROGRESS_RAIL_STRIP: &str = "absolute left-2.5 right-2.5 bottom-[1.5px] h-[1px] w-auto rounded-full pointer-events-none overflow-hidden [--rail-tone:var(--info)] bg-[color-mix(in_oklch,var(--rail-tone)_16%,transparent)]";

pub const PROGRESS_BAR_DETERMINATE: &str = "after:content-[''] after:block after:h-full after:w-[var(--progress,0%)] after:bg-[linear-gradient(90deg,color-mix(in_oklch,var(--rail-tone)_45%,transparent),var(--rail-tone))] motion-safe:after:transition-[width] motion-safe:after:duration-[260ms] motion-safe:after:ease-[cubic-bezier(0.2,0.8,0.2,1)]";

pub const PROGRESS_BAR_INDETERMINATE: &str = "after:content-[''] after:block after:h-full after:w-[58%] after:bg-[linear-gradient(90deg,transparent_0%,color-mix(in_oklch,var(--rail-tone)_32%,transparent)_24%,color-mix(in_oklch,var(--rail-tone)_82%,transparent)_50%,color-mix(in_oklch,var(--rail-tone)_32%,transparent)_76%,transparent_100%)] motion-safe:after:animate-rail-sweep motion-reduce:after:w-full motion-reduce:after:opacity-40";

pub const STAGE_CARD: &str = "w-[min(460px,100%)] p-7 max-md:p-5 rounded-2xl bg-surface/80 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_12px_36px_-20px_var(--shade)] flex flex-col items-center text-center gap-2.5";

pub const STAGE_ICON_BOX: &str = "w-10 h-10 rounded-[10px] bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text mb-0.5";

pub const NAV_PILL_ACTIVE: &str = "h-9 px-3 @max-top-islands:px-2 @max-compact-bar:px-1 rounded-[9px] inline-flex items-center gap-1.5 @max-top-islands:gap-1 @max-compact-bar:gap-[3px] text-[13px] @max-top-islands:text-[12px] @max-compact-bar:text-[11.5px] whitespace-nowrap transition-colors cursor-pointer flex-none bg-active text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const NAV_PILL_IDLE: &str = "h-9 px-3 @max-top-islands:px-2 @max-compact-bar:px-1 rounded-[9px] inline-flex items-center gap-1.5 @max-top-islands:gap-1 @max-compact-bar:gap-[3px] text-[13px] @max-top-islands:text-[12px] @max-compact-bar:text-[11.5px] whitespace-nowrap transition-colors cursor-pointer flex-none text-text-muted hover:bg-hover hover:text-text-strong font-medium disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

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

pub const ROW_BTN: &str = "w-full flex-1 min-w-0 min-h-[43px] max-md:min-h-[46px] flex items-center gap-2.5 px-2.5 py-[5px] rounded-[9px] text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none aria-[current=true]:bg-active transition-colors cursor-pointer";

pub const PICKER: &str = "inline-flex items-center gap-2 min-h-9 max-md:min-h-11 max-w-full min-w-0 pl-3 pr-2.5 rounded-[9px] bg-surface-hi hover:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] text-[13px] font-medium text-text whitespace-nowrap cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const MENU_OPTION: &str = "w-full min-h-[38px] max-md:min-h-11 px-2.5 py-1.5 rounded-[9px] flex items-center gap-2.5 text-left text-[13px] text-text hover:bg-hover hover:text-text-strong focus-visible:bg-hover focus-visible:outline-none aria-selected:bg-active aria-selected:text-text-strong aria-selected:font-semibold cursor-pointer";

pub const ROW_ACTION: &str = "w-7 h-7 max-md:w-11 max-md:h-11 grid place-items-center rounded-[7px] flex-none text-text-muted hover:bg-active hover:text-text-strong opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100 max-md:opacity-100 transition-opacity cursor-pointer focus-visible:outline-2 focus-visible:outline-focus";

pub const SEGMENT_GROUP: &str =
    "flex w-full p-[3px] gap-0.5 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)]";

pub const SEGMENT_OPTION: &str = "flex-1 min-w-0 h-[30px] max-md:h-11 px-1 rounded-lg text-[12.5px] max-md:text-[12px] font-medium whitespace-nowrap text-text-muted hover:text-text-strong cursor-pointer aria-checked:bg-surface-hi aria-checked:text-text-strong aria-checked:font-semibold aria-checked:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus";

pub const TEXT_LINK: &str = "rounded font-medium text-text-strong underline decoration-border-strong underline-offset-[3px] hover:decoration-text-muted cursor-pointer focus-visible:outline-2 focus-visible:outline-focus";

pub const MENU_HEADING: &str = "px-2.5 pt-2 pb-1 text-[12px] font-semibold text-text-muted";

pub const FIELD: &str = "bg-field text-[13.5px] max-md:text-[15px] leading-[1.5] text-text-strong placeholder:text-text-muted shadow-[inset_0_0_0_1px_var(--border)] hover:shadow-[inset_0_0_0_1px_var(--border-strong)] focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)] transition-shadow";

pub const MENU_SEPARATOR: &str = "h-px mx-1.5 my-1 bg-border";

pub const FILTER_TOGGLE: &str = "inline-flex items-center gap-[7px] min-h-9 pl-3 pr-2.5 rounded-[9px] text-[13px] font-medium whitespace-nowrap text-text-muted shadow-[inset_0_0_0_1px_var(--border)] hover:bg-hover hover:text-text-strong aria-pressed:bg-active aria-pressed:text-text-strong aria-pressed:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const COMPANION_MOTION: &str = "[interpolate-size:allow-keywords] motion-safe:transition-[width,padding,background-color,color,box-shadow] motion-safe:duration-300 motion-safe:ease-out";

pub const COMPANION_FOCUS: &str =
    "focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

pub const COMPANION_DESKTOP_BASE: &str = "h-9 rounded-[9px] inline-flex items-center justify-center gap-2 overflow-hidden whitespace-nowrap text-[13px] font-medium select-none";

pub const COMPANION_DESKTOP_IDLE: &str =
    "w-9 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer";

pub const COMPANION_DESKTOP_BUSY: &str =
    "w-auto px-2.5 bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)]";

pub const COMPANION_MOBILE_BASE: &str = "h-11 min-w-[44px] rounded-[11px] inline-flex items-center justify-center gap-2 overflow-hidden whitespace-nowrap text-[13px] font-medium backdrop-blur-2xl select-none cursor-pointer";

pub const COMPANION_MOBILE_GLASS: &str = "bg-glass-fill text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)]";

#[cfg(test)]
mod tests {
    use super::RimTone;

    #[test]
    fn rim_tone_as_data_tone_matches_css_selectors() {
        assert_eq!(RimTone::Neutral.as_data_tone(), "neutral");
        assert_eq!(RimTone::Info.as_data_tone(), "info");
        assert_eq!(RimTone::Running.as_data_tone(), "running");
        assert_eq!(RimTone::Done.as_data_tone(), "done");
        assert_eq!(RimTone::Warn.as_data_tone(), "warn");
        assert_eq!(RimTone::Failed.as_data_tone(), "failed");
        assert_eq!(RimTone::Bg.as_data_tone(), "bg");
    }
}
