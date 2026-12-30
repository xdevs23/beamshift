// SPDX-License-Identifier: AGPL-3.0-only

mod phase_clock;
#[cfg(test)]
pub(crate) mod tests;

use beamshift_contracts::ManagerToolKind;
use leptos::html;
use leptos::prelude::*;

use phase_clock::{
    SHIMMER_CALM_PERIOD_MS, SHIMMER_FAST_PERIOD_MS, SHIMMER_LIVE_PERIOD_MS,
    delay_css_for_global_mode, release_global_shimmer_mode, transition_global_shimmer_mode,
};

const SHIMMER_MODE_ATTR: &str = "data-shimmer-mode";
const SHIMMER_DELAY_PROP: &str = "--shimmer-delay";

const SHIMMER_FAST_TEXT_CLASS: &str = "bg-[linear-gradient(110deg,var(--text-muted)_35%,var(--text-strong)_50%,var(--text-muted)_65%)] bg-[length:720px_100%] bg-clip-text text-transparent motion-safe:animate-shimmer-fast motion-reduce:bg-none motion-reduce:text-text-muted";
const SHIMMER_CALM_TEXT_CLASS: &str = "bg-[linear-gradient(110deg,var(--text-muted)_20%,var(--text-strong)_50%,var(--text-muted)_80%)] bg-[length:720px_100%] bg-clip-text text-transparent motion-safe:animate-shimmer-calm motion-reduce:bg-none motion-reduce:text-text-muted";
const SHIMMER_LIVE_TEXT_CLASS: &str = "bs-shimmer-live";

pub const DEFAULT_SHIMMER_LINE_CONTAINER_CLASS: &str = "block truncate flex-1 min-w-0";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShimmerPace {
    Fast,
    Calm,
}

impl ShimmerPace {
    #[must_use]
    pub const fn for_tool_kind(kind: ManagerToolKind) -> Self {
        match kind {
            ManagerToolKind::FileRead
            | ManagerToolKind::Search
            | ManagerToolKind::BoardRead
            | ManagerToolKind::BoardWrite
            | ManagerToolKind::Schema => Self::Fast,
            ManagerToolKind::Command
            | ManagerToolKind::Web
            | ManagerToolKind::Edit
            | ManagerToolKind::Think
            | ManagerToolKind::Other
            | ManagerToolKind::Unknown => Self::Calm,
        }
    }

    #[must_use]
    pub const fn as_mode(self) -> ShimmerMode {
        match self {
            Self::Fast => ShimmerMode::Fast,
            Self::Calm => ShimmerMode::Calm,
        }
    }

    #[must_use]
    pub const fn period_ms(self) -> f64 {
        match self {
            Self::Fast => SHIMMER_FAST_PERIOD_MS,
            Self::Calm => SHIMMER_CALM_PERIOD_MS,
        }
    }

    #[must_use]
    pub const fn combine(current: Option<Self>, next: Self) -> Self {
        match (current, next) {
            (Some(Self::Calm), _) | (_, Self::Calm) => Self::Calm,
            (_, Self::Fast) => Self::Fast,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShimmerMode {
    #[default]
    None,
    Calm,
    Fast,
    Live,
}

impl ShimmerMode {
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::None)
    }

    #[must_use]
    pub const fn pace(self) -> Option<ShimmerPace> {
        match self {
            Self::Fast => Some(ShimmerPace::Fast),
            Self::Calm => Some(ShimmerPace::Calm),
            Self::None | Self::Live => None,
        }
    }

    #[must_use]
    pub const fn period_ms(self) -> Option<f64> {
        match self {
            Self::Fast => Some(SHIMMER_FAST_PERIOD_MS),
            Self::Calm => Some(SHIMMER_CALM_PERIOD_MS),
            Self::Live => Some(SHIMMER_LIVE_PERIOD_MS),
            Self::None => None,
        }
    }

    #[must_use]
    pub const fn text_class(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Calm => SHIMMER_CALM_TEXT_CLASS,
            Self::Fast => SHIMMER_FAST_TEXT_CLASS,
            Self::Live => SHIMMER_LIVE_TEXT_CLASS,
        }
    }

    #[must_use]
    pub const fn attr_value(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Calm => Some("calm"),
            Self::Fast => Some("fast"),
            Self::Live => Some("live"),
        }
    }
}

impl From<ShimmerPace> for ShimmerMode {
    fn from(pace: ShimmerPace) -> Self {
        pace.as_mode()
    }
}

impl From<Option<ShimmerPace>> for ShimmerMode {
    fn from(pace: Option<ShimmerPace>) -> Self {
        match pace {
            Some(active) => active.as_mode(),
            None => Self::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimmerSegment {
    pub text: String,
    pub typography_class: &'static str,
    pub idle_color_class: &'static str,
    pub title: Option<String>,
}

impl ShimmerSegment {
    #[must_use]
    pub fn new(
        text: impl Into<String>,
        typography_class: &'static str,
        idle_color_class: &'static str,
    ) -> Self {
        Self {
            text: text.into(),
            typography_class,
            idle_color_class,
            title: None,
        }
    }

    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedShimmerSegment {
    pub text: String,
    pub class: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimmerLineLayout {
    pub container_class: String,
    pub segments: Vec<ResolvedShimmerSegment>,
}

fn join_non_empty_classes(parts: &[&str]) -> String {
    let mut out = String::new();
    for part in parts {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(trimmed);
    }
    out
}

#[must_use]
pub fn shimmer_container_class(base_container_class: &str, mode: ShimmerMode) -> String {
    join_non_empty_classes(&[base_container_class, mode.text_class()])
}

#[must_use]
pub fn shimmer_segment_class(
    typography_class: &str,
    idle_color_class: &str,
    mode: ShimmerMode,
) -> String {
    if mode.is_active() {
        join_non_empty_classes(&[typography_class])
    } else {
        join_non_empty_classes(&[typography_class, idle_color_class])
    }
}

#[must_use]
pub fn build_shimmer_line_layout(
    segments: Vec<ShimmerSegment>,
    mode: ShimmerMode,
    base_container_class: &str,
) -> ShimmerLineLayout {
    let resolved_segments = segments
        .into_iter()
        .filter(|segment| !segment.text.is_empty())
        .map(|segment| ResolvedShimmerSegment {
            text: segment.text,
            class: shimmer_segment_class(segment.typography_class, segment.idle_color_class, mode),
            title: segment.title,
        })
        .collect();
    ShimmerLineLayout {
        container_class: shimmer_container_class(base_container_class, mode),
        segments: resolved_segments,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShimmerDomSyncAction {
    Preserve,
    Apply {
        attr: &'static str,
        delay_css: String,
    },
    Clear,
}

#[must_use]
pub(crate) fn shimmer_dom_sync_action(
    current_dom_mode: Option<&str>,
    next_mode: ShimmerMode,
    delay_css: Option<String>,
) -> ShimmerDomSyncAction {
    match next_mode.attr_value() {
        Some(attr) => {
            if current_dom_mode == Some(attr) {
                ShimmerDomSyncAction::Preserve
            } else {
                ShimmerDomSyncAction::Apply {
                    attr,
                    delay_css: delay_css.unwrap_or_else(|| String::from("0ms")),
                }
            }
        }
        None => {
            if current_dom_mode.is_some() {
                ShimmerDomSyncAction::Clear
            } else {
                ShimmerDomSyncAction::Preserve
            }
        }
    }
}

pub(crate) struct ShimmerLineState {
    pub(crate) active_mode: Memo<ShimmerMode>,
    pub(crate) container_class: Memo<String>,
    pub(crate) segments: Memo<Vec<ResolvedShimmerSegment>>,
    pub(crate) delay_css: Memo<Option<String>>,
}

impl ShimmerLineState {
    pub(crate) fn new(
        segments: Signal<Vec<ShimmerSegment>>,
        mode: Signal<ShimmerMode>,
        base_container_class: &'static str,
    ) -> Self {
        let active_mode = Memo::new(move |_| mode.get());
        let container_class =
            Memo::new(move |_| shimmer_container_class(base_container_class, active_mode.get()));
        let resolved_segments = Memo::new(move |_| {
            let current_mode = active_mode.get();
            build_shimmer_line_layout(segments.get(), current_mode, base_container_class).segments
        });
        let registered_mode = StoredValue::new(ShimmerMode::None);
        let delay_css = Memo::new(move |_| {
            let next_mode = active_mode.get();
            let prev_mode = registered_mode.get_value();
            if prev_mode == next_mode {
                return delay_css_for_global_mode(next_mode);
            }
            registered_mode.set_value(next_mode);
            transition_global_shimmer_mode(prev_mode, next_mode)
        });
        on_cleanup(move || {
            let prev_mode = registered_mode.get_value();
            if prev_mode.is_active() {
                registered_mode.set_value(ShimmerMode::None);
                release_global_shimmer_mode(prev_mode);
            }
        });
        Self {
            active_mode,
            container_class,
            segments: resolved_segments,
            delay_css,
        }
    }
}

fn sync_shimmer_dom_delay(
    el: &web_sys::HtmlSpanElement,
    next_mode: ShimmerMode,
    delay_css: Option<String>,
) {
    let html_el: &web_sys::HtmlElement = el.as_ref();
    let style = html_el.style();
    let current_dom_mode = el.get_attribute(SHIMMER_MODE_ATTR);
    match shimmer_dom_sync_action(current_dom_mode.as_deref(), next_mode, delay_css) {
        ShimmerDomSyncAction::Preserve => {}
        ShimmerDomSyncAction::Apply { attr, delay_css } => {
            if let Err(err) = style.set_property(SHIMMER_DELAY_PROP, &delay_css) {
                web_sys::console::warn_2(&"shimmer delay update failed".into(), &err);
            }
            if let Err(err) = el.set_attribute(SHIMMER_MODE_ATTR, attr) {
                web_sys::console::warn_2(&"shimmer mode attribute update failed".into(), &err);
            }
        }
        ShimmerDomSyncAction::Clear => {
            if let Err(err) = style.remove_property(SHIMMER_DELAY_PROP) {
                web_sys::console::warn_2(&"shimmer delay clear failed".into(), &err);
            }
            if let Err(err) = el.remove_attribute(SHIMMER_MODE_ATTR) {
                web_sys::console::warn_2(&"shimmer mode attribute clear failed".into(), &err);
            }
        }
    }
}

#[component]
pub fn ShimmerLine(
    #[prop(into)] segments: Signal<Vec<ShimmerSegment>>,
    #[prop(into)] mode: Signal<ShimmerMode>,
    #[prop(default = DEFAULT_SHIMMER_LINE_CONTAINER_CLASS)] container_class: &'static str,
    #[prop(optional, into)] title: MaybeProp<String>,
) -> impl IntoView {
    let state = ShimmerLineState::new(segments, mode, container_class);
    let span_ref = NodeRef::<html::Span>::new();

    let sync_dom = Effect::new(move |_| {
        let next_mode = state.active_mode.get();
        let next_delay = state.delay_css.get();
        if let Some(el) = span_ref.get() {
            sync_shimmer_dom_delay(&el, next_mode, next_delay);
        }
    });
    on_cleanup(move || {
        sync_dom.stop();
    });

    view! {
        <span
            node_ref=span_ref
            class=move || state.container_class.get()
            title=move || title.get()
        >
            {move || {
                let resolved = state.segments.get();
                let count = resolved.len();
                resolved
                    .into_iter()
                    .enumerate()
                    .map(|(idx, segment)| {
                        let has_next = idx + 1 < count;
                        view! {
                            <span class=segment.class title=segment.title>{segment.text}</span>
                            {has_next.then(|| view! { <span class="mr-1">" "</span> })}
                        }
                    })
                    .collect_view()
            }}
        </span>
    }
}
