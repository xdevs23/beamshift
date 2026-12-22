// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerToolKind;
use leptos::prelude::*;

const SHIMMER_FAST_TEXT_CLASS: &str = "bg-[linear-gradient(110deg,var(--text-muted)_35%,var(--text-strong)_50%,var(--text-muted)_65%)] bg-[length:200%_100%] bg-clip-text text-transparent motion-safe:animate-shimmer-fast motion-reduce:bg-none motion-reduce:text-text-muted";
const SHIMMER_CALM_TEXT_CLASS: &str = "bg-[linear-gradient(110deg,var(--text-muted)_20%,var(--text-strong)_50%,var(--text-muted)_80%)] bg-[length:200%_100%] bg-clip-text text-transparent motion-safe:animate-shimmer-calm motion-reduce:bg-none motion-reduce:text-text-muted";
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
    pub const fn text_class(self) -> &'static str {
        self.as_mode().text_class()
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
    pub const fn text_class(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Calm => SHIMMER_CALM_TEXT_CLASS,
            Self::Fast => SHIMMER_FAST_TEXT_CLASS,
            Self::Live => SHIMMER_LIVE_TEXT_CLASS,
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

#[component]
pub fn ShimmerLine(
    segments: Vec<ShimmerSegment>,
    mode: ShimmerMode,
    #[prop(default = DEFAULT_SHIMMER_LINE_CONTAINER_CLASS)] container_class: &'static str,
    #[prop(optional_no_strip, into)] title: Option<String>,
) -> impl IntoView {
    let layout = build_shimmer_line_layout(segments, mode, container_class);
    let count = layout.segments.len();

    view! {
        <span class=layout.container_class title=title>
            {layout
                .segments
                .into_iter()
                .enumerate()
                .map(|(idx, segment)| {
                    let has_next = idx + 1 < count;
                    view! {
                        <span class=segment.class title=segment.title>{segment.text}</span>
                        {has_next.then(|| view! { <span class="mr-1">" "</span> })}
                    }
                })
                .collect_view()}
        </span>
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use beamshift_contracts::ManagerToolKind;

    use super::{
        DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerLineLayout, ShimmerMode, ShimmerPace,
        ShimmerSegment, build_shimmer_line_layout, shimmer_container_class, shimmer_segment_class,
    };

    pub(crate) fn assert_single_active_shimmer_sweep(
        layout: &ShimmerLineLayout,
        expected_mode: ShimmerMode,
    ) {
        assert!(expected_mode.is_active());
        let expected_class = expected_mode.text_class();
        assert!(
            layout.container_class.contains(expected_class),
            "outer container must carry active shimmer class `{expected_class}`, got: {}",
            layout.container_class
        );
        if matches!(expected_mode, ShimmerMode::Calm | ShimmerMode::Fast) {
            assert!(layout.container_class.contains("bg-clip-text"));
            assert!(layout.container_class.contains("text-transparent"));
        }

        for segment in &layout.segments {
            for forbidden in [
                "animate-shimmer",
                "bs-shimmer-live",
                "bg-clip-text",
                "text-transparent",
                "text-text",
                "text-danger-text",
                "flex",
                "block",
                "inline-block",
                "overflow-hidden",
                "truncate",
            ] {
                assert!(
                    !segment
                        .class
                        .split_whitespace()
                        .any(|tok| { tok == forbidden || tok.starts_with(forbidden) }),
                    "active inner segment `{}` must not contain `{forbidden}`, got: {}",
                    segment.text,
                    segment.class
                );
            }
        }
    }

    pub(crate) fn assert_idle_shimmer_layout(layout: &ShimmerLineLayout) {
        for forbidden in [
            "animate-shimmer",
            "bs-shimmer-live",
            "bg-clip-text",
            "text-transparent",
        ] {
            assert!(
                !layout.container_class.contains(forbidden),
                "idle container must not carry `{forbidden}`, got: {}",
                layout.container_class
            );
        }
        for segment in &layout.segments {
            for forbidden in [
                "animate-shimmer",
                "bs-shimmer-live",
                "bg-clip-text",
                "text-transparent",
                "flex",
                "block",
                "inline-block",
                "overflow-hidden",
                "truncate",
            ] {
                assert!(
                    !segment
                        .class
                        .split_whitespace()
                        .any(|tok| { tok == forbidden || tok.starts_with(forbidden) }),
                    "idle inner segment `{}` must not contain `{forbidden}`, got: {}",
                    segment.text,
                    segment.class
                );
            }
        }
    }

    #[test]
    fn shimmer_pace_uses_fast_only_for_known_fast_tool_kinds() {
        for fast_kind in [
            ManagerToolKind::FileRead,
            ManagerToolKind::Search,
            ManagerToolKind::BoardRead,
            ManagerToolKind::BoardWrite,
            ManagerToolKind::Schema,
        ] {
            assert_eq!(ShimmerPace::for_tool_kind(fast_kind), ShimmerPace::Fast);
        }

        for calm_kind in [
            ManagerToolKind::Command,
            ManagerToolKind::Web,
            ManagerToolKind::Edit,
            ManagerToolKind::Think,
            ManagerToolKind::Other,
            ManagerToolKind::Unknown,
        ] {
            assert_eq!(ShimmerPace::for_tool_kind(calm_kind), ShimmerPace::Calm);
        }

        assert!(
            ShimmerPace::Fast
                .text_class()
                .contains("motion-safe:animate-shimmer-fast")
        );
        assert!(
            ShimmerPace::Calm
                .text_class()
                .contains("motion-safe:animate-shimmer-calm")
        );
    }

    #[test]
    fn shimmer_pace_combine_prefers_calm_when_any_activity_is_long_running() {
        assert_eq!(
            ShimmerPace::combine(None, ShimmerPace::Fast),
            ShimmerPace::Fast
        );
        assert_eq!(
            ShimmerPace::combine(Some(ShimmerPace::Fast), ShimmerPace::Fast),
            ShimmerPace::Fast
        );
        assert_eq!(
            ShimmerPace::combine(Some(ShimmerPace::Fast), ShimmerPace::Calm),
            ShimmerPace::Calm
        );
        assert_eq!(
            ShimmerPace::combine(Some(ShimmerPace::Calm), ShimmerPace::Fast),
            ShimmerPace::Calm
        );
    }

    #[test]
    fn shimmer_mode_maps_all_variants_and_pace_conversions() {
        assert!(!ShimmerMode::None.is_active());
        assert_eq!(ShimmerMode::None.text_class(), "");
        assert!(ShimmerMode::Calm.is_active());
        assert!(
            ShimmerMode::Calm
                .text_class()
                .contains("motion-safe:animate-shimmer-calm")
        );
        assert!(ShimmerMode::Fast.is_active());
        assert!(
            ShimmerMode::Fast
                .text_class()
                .contains("motion-safe:animate-shimmer-fast")
        );
        assert!(ShimmerMode::Live.is_active());
        assert_eq!(ShimmerMode::Live.text_class(), "bs-shimmer-live");

        assert_eq!(ShimmerMode::from(ShimmerPace::Fast), ShimmerMode::Fast);
        assert_eq!(ShimmerMode::from(ShimmerPace::Calm), ShimmerMode::Calm);
        assert_eq!(
            ShimmerMode::from(Some(ShimmerPace::Fast)),
            ShimmerMode::Fast
        );
        assert_eq!(ShimmerMode::from(None), ShimmerMode::None);
    }

    #[test]
    fn active_shimmer_line_applies_gradient_only_to_outer_box_and_omits_idle_colors() {
        for mode in [ShimmerMode::Calm, ShimmerMode::Fast, ShimmerMode::Live] {
            let layout = build_shimmer_line_layout(
                vec![
                    ShimmerSegment::new("Thinking", "text-[12px] font-semibold", "text-text-muted"),
                    ShimmerSegment::new(
                        "Checking concurrency invariants",
                        "text-[12.5px] font-medium",
                        "text-text",
                    )
                    .with_title("Checking concurrency invariants"),
                ],
                mode,
                DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
            );
            assert_single_active_shimmer_sweep(&layout, mode);
            assert!(
                layout
                    .container_class
                    .starts_with("block truncate flex-1 min-w-0")
            );
            assert_eq!(layout.segments.len(), 2);
            assert_eq!(layout.segments[0].class, "text-[12px] font-semibold");
            assert_eq!(layout.segments[1].class, "text-[12.5px] font-medium");
            assert_eq!(
                layout.segments[1].title.as_deref(),
                Some("Checking concurrency invariants")
            );
        }
    }

    #[test]
    fn idle_shimmer_line_applies_semantic_colors_to_segments_without_outer_shimmer() {
        let layout = build_shimmer_line_layout(
            vec![
                ShimmerSegment::new("Read", "text-[12px] font-semibold", "text-text-muted"),
                ShimmerSegment::new(
                    "src/shimmer.rs",
                    "font-mono text-[12px]",
                    "text-text-strong",
                ),
            ],
            ShimmerMode::None,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&layout);
        assert_eq!(layout.container_class, DEFAULT_SHIMMER_LINE_CONTAINER_CLASS);
        assert_eq!(layout.segments.len(), 2);
        assert_eq!(
            layout.segments[0].class,
            "text-[12px] font-semibold text-text-muted"
        );
        assert_eq!(
            layout.segments[1].class,
            "font-mono text-[12px] text-text-strong"
        );
    }

    #[test]
    fn shimmer_line_drops_empty_segments_and_trims_class_joins() {
        let layout = build_shimmer_line_layout(
            vec![
                ShimmerSegment::new("", "text-[12px]", "text-text-muted"),
                ShimmerSegment::new("Schemas", "text-[12px] font-semibold", "text-text-muted"),
                ShimmerSegment::new("", "text-[12px]", "text-text"),
            ],
            ShimmerMode::Fast,
            "block truncate flex-1 min-w-0 leading-[20px]",
        );
        assert_single_active_shimmer_sweep(&layout, ShimmerMode::Fast);
        assert_eq!(layout.segments.len(), 1);
        assert_eq!(layout.segments[0].text, "Schemas");
        assert_eq!(
            shimmer_container_class("  block truncate  ", ShimmerMode::None),
            "block truncate"
        );
        assert_eq!(
            shimmer_segment_class("font-mono", "", ShimmerMode::None),
            "font-mono"
        );
    }
}
