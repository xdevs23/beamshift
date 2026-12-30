// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerToolKind;
use leptos::prelude::*;

use super::phase_clock::{
    SHIMMER_CALM_PERIOD_MS, SHIMMER_FAST_PERIOD_MS, SHIMMER_LIVE_PERIOD_MS, ShimmerPhaseClock,
    format_shimmer_delay_css, negative_delay_ms,
};
use super::{
    DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerDomSyncAction, ShimmerLineLayout,
    ShimmerLineState, ShimmerMode, ShimmerPace, ShimmerSegment, build_shimmer_line_layout,
    shimmer_container_class, shimmer_dom_sync_action, shimmer_segment_class,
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

fn assert_close(actual: f64, expected: f64) {
    let diff = (actual - expected).abs();
    assert!(
        diff < 1e-6,
        "expected {expected} (±1e-6), got {actual} (diff {diff})"
    );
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
            .as_mode()
            .text_class()
            .contains("motion-safe:animate-shimmer-fast")
    );
    assert!(
        ShimmerPace::Calm
            .as_mode()
            .text_class()
            .contains("motion-safe:animate-shimmer-calm")
    );
    assert!(
        ShimmerPace::Fast
            .as_mode()
            .text_class()
            .contains("motion-reduce:bg-none")
    );
    assert!(
        ShimmerPace::Calm
            .as_mode()
            .text_class()
            .contains("motion-reduce:text-text-muted")
    );
}

#[test]
fn shimmer_pace_uses_fixed_pixel_stride_independent_of_element_width() {
    for pace in [ShimmerPace::Fast, ShimmerPace::Calm] {
        let cls = pace.as_mode().text_class();
        assert!(
            cls.contains("bg-[length:720px_100%]"),
            "expected fixed pixel stride on {pace:?}, got: {cls}"
        );
        assert!(
            !cls.contains("bg-[length:200%_100%]"),
            "percentage width scaling must not remain on {pace:?}, got: {cls}"
        );
    }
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
    assert_eq!(ShimmerMode::None.period_ms(), None);
    assert_eq!(ShimmerMode::None.pace(), None);

    assert!(ShimmerMode::Calm.is_active());
    assert!(
        ShimmerMode::Calm
            .text_class()
            .contains("motion-safe:animate-shimmer-calm")
    );
    assert_eq!(ShimmerMode::Calm.period_ms(), Some(SHIMMER_CALM_PERIOD_MS));
    assert_eq!(ShimmerMode::Calm.pace(), Some(ShimmerPace::Calm));

    assert!(ShimmerMode::Fast.is_active());
    assert!(
        ShimmerMode::Fast
            .text_class()
            .contains("motion-safe:animate-shimmer-fast")
    );
    assert_eq!(ShimmerMode::Fast.period_ms(), Some(SHIMMER_FAST_PERIOD_MS));
    assert_eq!(ShimmerMode::Fast.pace(), Some(ShimmerPace::Fast));

    assert!(ShimmerMode::Live.is_active());
    assert_eq!(ShimmerMode::Live.text_class(), "bs-shimmer-live");
    assert_eq!(ShimmerMode::Live.period_ms(), Some(SHIMMER_LIVE_PERIOD_MS));
    assert_eq!(ShimmerMode::Live.pace(), None);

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

#[test]
fn phase_clock_preserves_continuous_phase_across_remounts_and_pace_switches() {
    let mut clock = ShimmerPhaseClock::new();

    let d0 = clock.transition(ShimmerMode::None, ShimmerMode::Calm, 800.0);
    assert_close(d0.unwrap_or(1.0), -800.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Calm, 800.0), 0.25);

    let d1 = clock.transition(ShimmerMode::Calm, ShimmerMode::None, 2_000.0);
    assert_eq!(d1, None);
    let d2 = clock.transition(ShimmerMode::None, ShimmerMode::Calm, 2_000.0);
    assert_close(d2.unwrap_or(1.0), -2_000.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Calm, 2_000.0), 0.625);

    let d_fast = clock.transition(ShimmerMode::Calm, ShimmerMode::Fast, 2_400.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Fast, 2_400.0), 0.75);
    assert_close(d_fast.unwrap_or(1.0), -900.0);

    assert_close(clock.phase_at_pace(ShimmerPace::Fast, 3_000.0), 0.25);
    let d_calm = clock.transition(ShimmerMode::Fast, ShimmerMode::Calm, 3_000.0);
    assert_close(d_calm.unwrap_or(1.0), -800.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Calm, 3_800.0), 0.5);
}

#[test]
fn phase_clock_keeps_concurrent_fast_and_calm_lanes_independent_on_remount() {
    let mut clock = ShimmerPhaseClock::new();

    let d_calm = clock.transition(ShimmerMode::None, ShimmerMode::Calm, 1_600.0);
    assert_close(d_calm.unwrap_or(1.0), -1_600.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Calm, 1_600.0), 0.5);

    let d_fast_child = clock.transition(ShimmerMode::None, ShimmerMode::Fast, 1_600.0);
    assert_close(d_fast_child.unwrap_or(1.0), -600.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Fast, 1_600.0), 0.5);

    let expected_fast_phase_at_2400 = (0.5 + 800.0 / SHIMMER_FAST_PERIOD_MS).rem_euclid(1.0);
    assert_close(clock.phase_at_pace(ShimmerPace::Calm, 2_400.0), 0.75);
    assert_close(
        clock.phase_at_pace(ShimmerPace::Fast, 2_400.0),
        expected_fast_phase_at_2400,
    );

    clock.release(ShimmerMode::Fast, 2_400.0);
    let d_fast_remount = clock.transition(ShimmerMode::None, ShimmerMode::Fast, 2_400.0);
    assert_close(
        d_fast_remount.unwrap_or(1.0),
        -expected_fast_phase_at_2400 * SHIMMER_FAST_PERIOD_MS,
    );

    clock.release(ShimmerMode::Calm, 2_400.0);
    let expected_fast_phase_at_3000 =
        (expected_fast_phase_at_2400 + 600.0 / SHIMMER_FAST_PERIOD_MS).rem_euclid(1.0);
    assert_close(
        clock.phase_at_pace(ShimmerPace::Fast, 3_000.0),
        expected_fast_phase_at_3000,
    );

    clock.release(ShimmerMode::Fast, 3_000.0);
    let d_calm_handoff = clock.transition(ShimmerMode::None, ShimmerMode::Calm, 3_000.0);
    assert_close(
        d_calm_handoff.unwrap_or(1.0),
        -expected_fast_phase_at_3000 * SHIMMER_CALM_PERIOD_MS,
    );

    let live_delay = clock.transition(ShimmerMode::None, ShimmerMode::Live, 3_000.0);
    assert_close(live_delay.unwrap_or(1.0), -3_000.0);
}

#[test]
fn shimmer_dom_sync_preserves_delay_on_in_place_rebuild_and_applies_on_mount_or_mode_change() {
    assert_eq!(
        shimmer_dom_sync_action(None, ShimmerMode::Calm, Some(String::from("-800.0ms"))),
        ShimmerDomSyncAction::Apply {
            attr: "calm",
            delay_css: String::from("-800.0ms"),
        }
    );
    assert_eq!(
        shimmer_dom_sync_action(
            Some("calm"),
            ShimmerMode::Calm,
            Some(String::from("-1400.0ms"))
        ),
        ShimmerDomSyncAction::Preserve
    );
    assert_eq!(
        shimmer_dom_sync_action(
            Some("calm"),
            ShimmerMode::Fast,
            Some(String::from("-450.0ms"))
        ),
        ShimmerDomSyncAction::Apply {
            attr: "fast",
            delay_css: String::from("-450.0ms"),
        }
    );
    assert_eq!(
        shimmer_dom_sync_action(Some("fast"), ShimmerMode::None, None),
        ShimmerDomSyncAction::Clear
    );
    assert_eq!(
        shimmer_dom_sync_action(None, ShimmerMode::None, None),
        ShimmerDomSyncAction::Preserve
    );
}

#[test]
fn negative_delay_and_css_formatting_handle_boundaries_and_non_finite_values() {
    assert_close(negative_delay_ms(0.0, SHIMMER_CALM_PERIOD_MS), 0.0);
    assert_close(negative_delay_ms(1.0, SHIMMER_CALM_PERIOD_MS), 0.0);
    assert_close(negative_delay_ms(0.5, SHIMMER_FAST_PERIOD_MS), -600.0);
    assert_close(negative_delay_ms(f64::NAN, SHIMMER_FAST_PERIOD_MS), 0.0);
    assert_close(negative_delay_ms(0.5, 0.0), 0.0);

    assert_eq!(format_shimmer_delay_css(0.0), "0ms");
    assert_eq!(format_shimmer_delay_css(-0.01), "0ms");
    assert_eq!(format_shimmer_delay_css(f64::NAN), "0ms");
    assert_eq!(format_shimmer_delay_css(-1_420.25), "-1420.2ms");

    let mut clock = ShimmerPhaseClock::new();
    assert_close(
        clock
            .transition(ShimmerMode::None, ShimmerMode::Calm, 1_000.0)
            .unwrap_or(1.0),
        -1_000.0,
    );
    assert_close(
        clock.phase_at_pace(ShimmerPace::Calm, 500.0),
        1_000.0 / SHIMMER_CALM_PERIOD_MS,
    );
    assert_close(
        clock.phase_at_pace(ShimmerPace::Calm, f64::NAN),
        1_000.0 / SHIMMER_CALM_PERIOD_MS,
    );
}

#[test]
fn reactive_shimmer_state_keeps_outer_class_and_delay_stable_across_text_updates() {
    let owner = Owner::new();
    owner.with(|| {
        let segments = RwSignal::new(vec![ShimmerSegment::new(
            "Working\u{2026}",
            "text-[13.5px] font-medium",
            "text-text",
        )]);
        let mode = RwSignal::new(ShimmerMode::Calm);

        let state = ShimmerLineState::new(
            segments.into(),
            mode.into(),
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );

        let initial_class = state.container_class.get_untracked();
        let initial_delay = state.delay_css.get_untracked();
        assert!(initial_delay.is_some());
        assert_single_active_shimmer_sweep(
            &ShimmerLineLayout {
                container_class: initial_class.clone(),
                segments: state.segments.get_untracked(),
            },
            ShimmerMode::Calm,
        );

        segments.set(vec![
            ShimmerSegment::new(
                "Explored 2 files \u{00b7} Working\u{2026}",
                "text-[13px] font-medium tabular-nums",
                "text-text",
            ),
            ShimmerSegment::new(
                "crates/web/src/shimmer.rs",
                "font-mono text-[12px]",
                "text-text-muted",
            ),
        ]);

        assert_eq!(state.container_class.get_untracked(), initial_class);
        assert_eq!(state.delay_css.get_untracked(), initial_delay);
        let updated_segments = state.segments.get_untracked();
        assert_eq!(updated_segments.len(), 2);
        assert_eq!(
            updated_segments[0].text,
            "Explored 2 files \u{00b7} Working\u{2026}"
        );
        assert_eq!(updated_segments[1].text, "crates/web/src/shimmer.rs");
        assert_single_active_shimmer_sweep(
            &ShimmerLineLayout {
                container_class: state.container_class.get_untracked(),
                segments: updated_segments,
            },
            ShimmerMode::Calm,
        );

        mode.set(ShimmerMode::Fast);
        let fast_class = state.container_class.get_untracked();
        assert_ne!(fast_class, initial_class);
        assert!(state.delay_css.get_untracked().is_some());
        assert_single_active_shimmer_sweep(
            &ShimmerLineLayout {
                container_class: fast_class,
                segments: state.segments.get_untracked(),
            },
            ShimmerMode::Fast,
        );

        mode.set(ShimmerMode::None);
        assert_eq!(state.delay_css.get_untracked(), None);
        assert_idle_shimmer_layout(&ShimmerLineLayout {
            container_class: state.container_class.get_untracked(),
            segments: state.segments.get_untracked(),
        });
    });
    owner.cleanup();
}
