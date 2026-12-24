// SPDX-License-Identifier: AGPL-3.0-only

pub(super) const DEFAULT_PREFETCH_LIMIT: usize = 120;
pub(super) const MAX_PREFETCH_LIMIT: usize = 500;

const BASE_TRIGGER_VIEWPORTS: f64 = 1.25;
const LATENCY_SAFETY_FACTOR: f64 = 1.75;
const INITIAL_LATENCY_MS: f64 = 120.0;
const MIN_LATENCY_MS: f64 = 10.0;
const MAX_LATENCY_MS: f64 = 5000.0;
const LATENCY_EWMA_ALPHA: f64 = 0.3;

const VELOCITY_EWMA_ALPHA: f64 = 0.35;
const STALE_SCROLL_GAP_MS: f64 = 400.0;
const SCROLL_JITTER_PX: f64 = 2.0;
const MAX_VELOCITY_PX_PER_MS: f64 = 25.0;

const SLOW_SCROLL_VELOCITY_PX_PER_MS: f64 = 0.5;
const FAST_FLING_VELOCITY_PX_PER_MS: f64 = 6.0;
const LATENCY_CHUNK_BASE_MS: f64 = 100.0;
const LATENCY_CHUNK_SPAN_MS: f64 = 400.0;
const LATENCY_CHUNK_MAX_BOOST: f64 = 0.35;
const CHUNK_STEP_BLOCKS: usize = 10;
const CHUNK_STEP_COUNT: u16 = 38;

const INITIAL_ERROR_BACKOFF_MS: f64 = 1000.0;
const MAX_ERROR_BACKOFF_SHIFT: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ScrollViewport {
    pub(super) scroll_top: f64,
    pub(super) scroll_height: f64,
    pub(super) client_height: f64,
}

impl ScrollViewport {
    #[must_use]
    pub(super) fn from_dom(scroll_top: i32, scroll_height: i32, client_height: i32) -> Self {
        Self {
            scroll_top: f64::from(scroll_top),
            scroll_height: f64::from(scroll_height),
            client_height: f64::from(client_height),
        }
    }

    #[must_use]
    pub(super) fn remaining_to_top(self) -> f64 {
        if !self.scroll_top.is_finite()
            || !self.scroll_height.is_finite()
            || !self.client_height.is_finite()
        {
            return 0.0;
        }
        (self.scroll_height - self.client_height - self.scroll_top.abs()).max(0.0)
    }

    #[must_use]
    pub(super) fn is_scrollable(self) -> bool {
        self.scroll_height.is_finite()
            && self.client_height.is_finite()
            && self.client_height > 0.0
            && self.scroll_height > self.client_height
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrefetchDecision {
    Idle,
    Fetch { limit: usize },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ScrollSample {
    scroll_top: f64,
    remaining_px: f64,
    scroll_height: f64,
    client_height: f64,
    timestamp_ms: f64,
}

impl ScrollSample {
    const fn from_viewport(viewport: ScrollViewport, remaining_px: f64, timestamp_ms: f64) -> Self {
        Self {
            scroll_top: viewport.scroll_top,
            remaining_px,
            scroll_height: viewport.scroll_height,
            client_height: viewport.client_height,
            timestamp_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchPhase {
    Idle,
    InFlight,
    Stalled,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ScrollPrefetchEstimator {
    last_sample: Option<ScrollSample>,
    velocity_px_per_ms: f64,
    pending_upward_px: f64,
    has_upward_intent: bool,
    latency_ms: Option<f64>,
    phase: FetchPhase,
    consecutive_errors: u32,
    backoff_until_ms: Option<f64>,
}

impl Default for ScrollPrefetchEstimator {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollPrefetchEstimator {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            last_sample: None,
            velocity_px_per_ms: 0.0,
            pending_upward_px: 0.0,
            has_upward_intent: false,
            latency_ms: None,
            phase: FetchPhase::Idle,
            consecutive_errors: 0,
            backoff_until_ms: None,
        }
    }

    pub(super) fn reset_for_thread(&mut self) {
        self.last_sample = None;
        self.velocity_px_per_ms = 0.0;
        self.pending_upward_px = 0.0;
        self.has_upward_intent = false;
        self.phase = FetchPhase::Idle;
        self.consecutive_errors = 0;
        self.backoff_until_ms = None;
    }

    pub(super) fn reset_motion(&mut self) {
        self.last_sample = None;
        self.velocity_px_per_ms = 0.0;
        self.pending_upward_px = 0.0;
        self.has_upward_intent = false;
    }

    pub(super) fn seed_viewport_without_intent(
        &mut self,
        viewport: ScrollViewport,
        timestamp_ms: f64,
    ) {
        if !timestamp_ms.is_finite() || !viewport.is_scrollable() {
            return;
        }
        self.velocity_px_per_ms = 0.0;
        self.pending_upward_px = 0.0;
        self.has_upward_intent = false;
        self.last_sample = Some(ScrollSample {
            scroll_top: viewport.scroll_top,
            remaining_px: viewport.remaining_to_top(),
            scroll_height: viewport.scroll_height,
            client_height: viewport.client_height,
            timestamp_ms,
        });
    }

    pub(super) fn cancel_in_flight(&mut self) {
        if self.phase == FetchPhase::InFlight {
            self.phase = FetchPhase::Idle;
        }
    }

    pub(super) fn notify_prepend_height(&mut self, added_height_px: f64) {
        if !added_height_px.is_finite() || added_height_px <= 0.0 {
            return;
        }
        if let Some(sample) = self.last_sample.as_mut() {
            sample.remaining_px += added_height_px;
            sample.scroll_height += added_height_px;
        }
    }

    fn apply_upward_velocity(&mut self, upward_px: f64, dt_ms: f64) {
        let inst_velocity = (upward_px / dt_ms).min(MAX_VELOCITY_PX_PER_MS);
        self.velocity_px_per_ms = if self.velocity_px_per_ms <= 0.0 {
            inst_velocity
        } else {
            VELOCITY_EWMA_ALPHA.mul_add(
                inst_velocity,
                (1.0 - VELOCITY_EWMA_ALPHA) * self.velocity_px_per_ms,
            )
        };
    }

    fn record_scroll_delta(
        &mut self,
        prev: ScrollSample,
        viewport: ScrollViewport,
        remaining_px: f64,
        timestamp_ms: f64,
    ) -> bool {
        let dt_ms = timestamp_ms - prev.timestamp_ms;
        if dt_ms < 0.0 {
            return false;
        }
        let scroll_up_px = viewport.scroll_top.abs() - prev.scroll_top.abs();
        let remaining_decrease_px = prev.remaining_px - remaining_px;
        let upward_delta_px = if remaining_decrease_px > 0.0 && scroll_up_px > 0.0 {
            remaining_decrease_px.min(scroll_up_px)
        } else if remaining_decrease_px < 0.0 && scroll_up_px < 0.0 {
            remaining_decrease_px.max(scroll_up_px)
        } else {
            0.0
        };
        let geometry_changed = (viewport.scroll_height - prev.scroll_height).abs() > 0.0
            || (viewport.client_height - prev.client_height).abs() > 0.0;

        if upward_delta_px.abs() <= SCROLL_JITTER_PX {
            if dt_ms > STALE_SCROLL_GAP_MS {
                self.velocity_px_per_ms = 0.0;
                self.pending_upward_px = 0.0;
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    timestamp_ms,
                ));
            } else if dt_ms > 0.0 && self.pending_upward_px > SCROLL_JITTER_PX {
                let pending = self.pending_upward_px;
                self.pending_upward_px = 0.0;
                self.apply_upward_velocity(pending, dt_ms);
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    timestamp_ms,
                ));
            } else if geometry_changed {
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    prev.timestamp_ms,
                ));
            }
        } else if dt_ms > STALE_SCROLL_GAP_MS {
            self.velocity_px_per_ms = 0.0;
            self.pending_upward_px = 0.0;
            self.has_upward_intent = upward_delta_px > SCROLL_JITTER_PX;
            if self.has_upward_intent && self.phase == FetchPhase::Stalled {
                self.phase = FetchPhase::Idle;
            }
            self.last_sample = Some(ScrollSample::from_viewport(
                viewport,
                remaining_px,
                timestamp_ms,
            ));
        } else if upward_delta_px < -SCROLL_JITTER_PX {
            self.velocity_px_per_ms = 0.0;
            self.pending_upward_px = 0.0;
            self.has_upward_intent = false;
            self.last_sample = Some(ScrollSample::from_viewport(
                viewport,
                remaining_px,
                timestamp_ms,
            ));
        } else {
            self.has_upward_intent = true;
            if self.phase == FetchPhase::Stalled {
                self.phase = FetchPhase::Idle;
            }
            if dt_ms == 0.0 {
                self.pending_upward_px += upward_delta_px;
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    prev.timestamp_ms,
                ));
            } else {
                let total_upward_px = self.pending_upward_px + upward_delta_px;
                self.pending_upward_px = 0.0;
                self.apply_upward_velocity(total_upward_px, dt_ms);
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    timestamp_ms,
                ));
            }
        }
        true
    }

    #[must_use]
    pub(super) fn record_scroll(
        &mut self,
        viewport: ScrollViewport,
        timestamp_ms: f64,
        has_more_before: bool,
    ) -> PrefetchDecision {
        if !timestamp_ms.is_finite() || !viewport.is_scrollable() {
            return PrefetchDecision::Idle;
        }
        let remaining_px = viewport.remaining_to_top();
        match self.last_sample {
            None => {
                self.velocity_px_per_ms = 0.0;
                self.pending_upward_px = 0.0;
                self.has_upward_intent = false;
                self.last_sample = Some(ScrollSample::from_viewport(
                    viewport,
                    remaining_px,
                    timestamp_ms,
                ));
            }
            Some(prev) => {
                if !self.record_scroll_delta(prev, viewport, remaining_px, timestamp_ms) {
                    return PrefetchDecision::Idle;
                }
            }
        }
        self.evaluate_prefetch(viewport, timestamp_ms, has_more_before)
    }

    #[must_use]
    pub(super) fn record_upward_wheel_short_thread(
        &mut self,
        viewport: ScrollViewport,
        wheel_delta_y: f64,
        timestamp_ms: f64,
        has_more_before: bool,
    ) -> PrefetchDecision {
        if !has_more_before
            || !timestamp_ms.is_finite()
            || !wheel_delta_y.is_finite()
            || wheel_delta_y >= 0.0
            || viewport.is_scrollable()
            || viewport.client_height <= 0.0
            || self.phase != FetchPhase::Idle
            || self.is_in_backoff(timestamp_ms)
        {
            return PrefetchDecision::Idle;
        }
        self.has_upward_intent = true;
        self.phase = FetchPhase::InFlight;
        PrefetchDecision::Fetch {
            limit: DEFAULT_PREFETCH_LIMIT,
        }
    }

    #[must_use]
    pub(super) fn begin_manual_fetch(&mut self, now_ms: f64) -> Option<usize> {
        if self.phase == FetchPhase::InFlight {
            return None;
        }
        self.backoff_until_ms = None;
        self.phase = FetchPhase::InFlight;
        Some(self.recommended_limit(now_ms))
    }

    #[must_use]
    pub(super) fn record_fetch_success(
        &mut self,
        rtt_ms: f64,
        added_blocks: usize,
        has_more_before: bool,
        post_viewport: Option<ScrollViewport>,
        now_ms: f64,
    ) -> PrefetchDecision {
        self.phase = FetchPhase::Idle;
        self.consecutive_errors = 0;
        self.backoff_until_ms = None;
        self.record_latency_sample(rtt_ms);

        if added_blocks == 0 {
            self.phase = FetchPhase::Stalled;
            return PrefetchDecision::Idle;
        }
        if !has_more_before {
            return PrefetchDecision::Idle;
        }
        let Some(viewport) = post_viewport else {
            return PrefetchDecision::Idle;
        };
        self.evaluate_prefetch(viewport, now_ms, has_more_before)
    }

    pub(super) fn record_fetch_error(&mut self, now_ms: f64) {
        self.phase = FetchPhase::Idle;
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        let shift = self
            .consecutive_errors
            .saturating_sub(1)
            .min(MAX_ERROR_BACKOFF_SHIFT);
        let multiplier = f64::from(1_u32 << shift);
        if now_ms.is_finite() {
            self.backoff_until_ms = Some(now_ms + INITIAL_ERROR_BACKOFF_MS * multiplier);
        }
    }

    #[must_use]
    pub(super) fn effective_velocity_px_per_ms(&self, now_ms: f64) -> f64 {
        if !now_ms.is_finite() {
            return 0.0;
        }
        match self.last_sample {
            Some(prev) => {
                let elapsed_ms = (now_ms - prev.timestamp_ms).max(0.0);
                if elapsed_ms <= STALE_SCROLL_GAP_MS {
                    self.velocity_px_per_ms
                } else {
                    0.0
                }
            }
            None => 0.0,
        }
    }

    #[must_use]
    pub(super) fn dynamic_trigger_px(&self, client_height: f64, now_ms: f64) -> f64 {
        let safe_client_height = if client_height.is_finite() {
            client_height.max(0.0)
        } else {
            0.0
        };
        let base_px = safe_client_height * BASE_TRIGGER_VIEWPORTS;
        let velocity = self.effective_velocity_px_per_ms(now_ms);
        let lookahead_px = velocity * self.effective_latency_ms() * LATENCY_SAFETY_FACTOR;
        base_px + lookahead_px
    }

    #[must_use]
    pub(super) fn recommended_limit(&self, now_ms: f64) -> usize {
        let velocity = self.effective_velocity_px_per_ms(now_ms);
        let velocity_ratio = ((velocity - SLOW_SCROLL_VELOCITY_PX_PER_MS)
            / (FAST_FLING_VELOCITY_PX_PER_MS - SLOW_SCROLL_VELOCITY_PX_PER_MS))
            .clamp(0.0, 1.0);
        let latency_boost = if velocity > SLOW_SCROLL_VELOCITY_PX_PER_MS {
            ((self.effective_latency_ms() - LATENCY_CHUNK_BASE_MS) / LATENCY_CHUNK_SPAN_MS)
                .clamp(0.0, 1.0)
                * LATENCY_CHUNK_MAX_BOOST
        } else {
            0.0
        };
        let scale = (velocity_ratio + latency_boost).clamp(0.0, 1.0);
        let mut chosen_step = 0_usize;
        let total_steps = f64::from(CHUNK_STEP_COUNT);
        for step in 1..=CHUNK_STEP_COUNT {
            let threshold = (f64::from(step) - 0.5) / total_steps;
            if scale >= threshold {
                chosen_step = usize::from(step);
            }
        }
        (DEFAULT_PREFETCH_LIMIT + chosen_step * CHUNK_STEP_BLOCKS)
            .clamp(DEFAULT_PREFETCH_LIMIT, MAX_PREFETCH_LIMIT)
    }

    fn effective_latency_ms(&self) -> f64 {
        self.latency_ms.unwrap_or(INITIAL_LATENCY_MS)
    }

    fn record_latency_sample(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() {
            return;
        }
        let clamped = rtt_ms.clamp(MIN_LATENCY_MS, MAX_LATENCY_MS);
        self.latency_ms = Some(match self.latency_ms {
            Some(previous) => {
                LATENCY_EWMA_ALPHA.mul_add(clamped, (1.0 - LATENCY_EWMA_ALPHA) * previous)
            }
            None => clamped,
        });
    }

    fn is_in_backoff(&self, now_ms: f64) -> bool {
        self.backoff_until_ms
            .is_some_and(|until| now_ms.is_finite() && now_ms < until)
    }

    fn evaluate_prefetch(
        &mut self,
        viewport: ScrollViewport,
        now_ms: f64,
        has_more_before: bool,
    ) -> PrefetchDecision {
        if !has_more_before
            || self.phase != FetchPhase::Idle
            || !self.has_upward_intent
            || !viewport.is_scrollable()
            || self.is_in_backoff(now_ms)
        {
            return PrefetchDecision::Idle;
        }
        let trigger_px = self.dynamic_trigger_px(viewport.client_height, now_ms);
        if viewport.remaining_to_top() <= trigger_px {
            let limit = self.recommended_limit(now_ms);
            self.phase = FetchPhase::InFlight;
            PrefetchDecision::Fetch { limit }
        } else {
            PrefetchDecision::Idle
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_PREFETCH_LIMIT, MAX_PREFETCH_LIMIT, PrefetchDecision, ScrollPrefetchEstimator,
        ScrollViewport,
    };

    fn vp(scroll_top: f64, scroll_height: f64, client_height: f64) -> ScrollViewport {
        ScrollViewport {
            scroll_top,
            scroll_height,
            client_height,
        }
    }

    #[test]
    fn flex_col_reverse_remaining_to_top_covers_bottom_middle_ceiling_and_short_thread() {
        assert!((vp(0.0, 5000.0, 1000.0).remaining_to_top() - 4000.0).abs() < f64::EPSILON);
        assert!((vp(-1500.0, 5000.0, 1000.0).remaining_to_top() - 2500.0).abs() < f64::EPSILON);
        assert!((vp(-4000.0, 5000.0, 1000.0).remaining_to_top() - 0.0).abs() < f64::EPSILON);
        assert!((vp(-4080.0, 5000.0, 1000.0).remaining_to_top() - 0.0).abs() < f64::EPSILON);

        let short = vp(0.0, 600.0, 1000.0);
        assert!((short.remaining_to_top() - 0.0).abs() < f64::EPSILON);
        assert!(!short.is_scrollable());
    }

    #[test]
    fn upward_velocity_ewma_distinguishes_slow_reading_fast_fling_downward_and_stale_gaps() {
        let mut slow = ScrollPrefetchEstimator::new();
        assert_eq!(
            slow.record_scroll(vp(-100.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            slow.record_scroll(vp(-120.0, 20_000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            slow.record_scroll(vp(-140.0, 20_000.0, 1000.0), 200.0, true),
            PrefetchDecision::Idle
        );
        let slow_v = slow.effective_velocity_px_per_ms(200.0);
        assert!((slow_v - 0.2).abs() < 0.01);

        let mut fast = ScrollPrefetchEstimator::new();
        assert_eq!(
            fast.record_scroll(vp(-100.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            fast.record_scroll(vp(-260.0, 20_000.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            fast.record_scroll(vp(-420.0, 20_000.0, 1000.0), 40.0, true),
            PrefetchDecision::Idle
        );
        let fast_v = fast.effective_velocity_px_per_ms(40.0);
        assert!(fast_v > 7.5);
        assert!(fast_v > slow_v * 20.0);

        assert_eq!(
            fast.record_scroll(vp(-350.0, 20_000.0, 1000.0), 60.0, true),
            PrefetchDecision::Idle
        );
        assert!((fast.effective_velocity_px_per_ms(60.0) - 0.0).abs() < f64::EPSILON);

        assert_eq!(
            fast.record_scroll(vp(-500.0, 20_000.0, 1000.0), 80.0, true),
            PrefetchDecision::Idle
        );
        assert!(fast.effective_velocity_px_per_ms(80.0) > 7.0);
        assert_eq!(
            fast.record_scroll(vp(-520.0, 20_000.0, 1000.0), 600.0, true),
            PrefetchDecision::Idle
        );
        assert!((fast.effective_velocity_px_per_ms(600.0) - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn prepend_height_adjustment_prevents_false_velocity_spike_and_false_reset() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-2000.0, 10_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-2080.0, 10_000.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        let before_v = estimator.effective_velocity_px_per_ms(20.0);
        assert!((before_v - 4.0).abs() < 0.01);

        estimator.notify_prepend_height(3500.0);
        assert_eq!(
            estimator.record_scroll(vp(-2160.0, 13_500.0, 1000.0), 40.0, true),
            PrefetchDecision::Idle
        );
        let after_explicit_v = estimator.effective_velocity_px_per_ms(40.0);
        assert!((after_explicit_v - 4.0).abs() < 0.05);

        estimator.notify_prepend_height(4000.0);
        assert_eq!(
            estimator.record_scroll(vp(-2240.0, 17_500.0, 1000.0), 60.0, true),
            PrefetchDecision::Idle
        );
        let after_second_prepend_v = estimator.effective_velocity_px_per_ms(60.0);
        assert!((after_second_prepend_v - 4.0).abs() < 0.05);
    }

    #[test]
    fn growth_below_viewport_with_scroll_anchoring_does_not_create_upward_velocity_or_intent() {
        let mut estimator = ScrollPrefetchEstimator::new();
        estimator.seed_viewport_without_intent(vp(-2000.0, 10_000.0, 1000.0), 0.0);
        assert!(!estimator.has_upward_intent);

        assert_eq!(
            estimator.record_scroll(vp(-2300.0, 10_300.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        assert!((estimator.effective_velocity_px_per_ms(20.0) - 0.0).abs() < f64::EPSILON);
        assert!(!estimator.has_upward_intent);

        assert_eq!(
            estimator.record_scroll(vp(-2300.0, 10_600.0, 1000.0), 40.0, true),
            PrefetchDecision::Idle
        );
        assert!((estimator.effective_velocity_px_per_ms(40.0) - 0.0).abs() < f64::EPSILON);
        assert!(!estimator.has_upward_intent);
    }

    #[test]
    fn zero_dt_scroll_events_accumulate_distance_without_dropping_velocity() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-100.0, 20_000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-180.0, 20_000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert!(estimator.has_upward_intent);
        assert_eq!(
            estimator.record_scroll(vp(-260.0, 20_000.0, 1000.0), 120.0, true),
            PrefetchDecision::Idle
        );
        let velocity = estimator.effective_velocity_px_per_ms(120.0);
        assert!((velocity - 8.0).abs() < 0.01);
    }

    #[test]
    fn latency_ewma_expands_trigger_threshold_on_high_latency_links() {
        let mut lan = ScrollPrefetchEstimator::new();
        assert_eq!(lan.begin_manual_fetch(0.0), Some(DEFAULT_PREFETCH_LIMIT));
        assert_eq!(
            lan.record_fetch_success(25.0, 120, true, None, 25.0),
            PrefetchDecision::Idle
        );
        assert_eq!(
            lan.record_scroll(vp(-1000.0, 20_000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            lan.record_scroll(vp(-1160.0, 20_000.0, 1000.0), 120.0, true),
            PrefetchDecision::Idle
        );

        let mut tailscale = ScrollPrefetchEstimator::new();
        assert_eq!(
            tailscale.begin_manual_fetch(0.0),
            Some(DEFAULT_PREFETCH_LIMIT)
        );
        assert_eq!(
            tailscale.record_fetch_success(450.0, 120, true, None, 450.0),
            PrefetchDecision::Idle
        );
        assert_eq!(
            tailscale.record_scroll(vp(-1000.0, 20_000.0, 1000.0), 500.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            tailscale.record_scroll(vp(-1160.0, 20_000.0, 1000.0), 520.0, true),
            PrefetchDecision::Idle
        );

        let lan_trigger = lan.dynamic_trigger_px(1000.0, 120.0);
        let tailscale_trigger = tailscale.dynamic_trigger_px(1000.0, 520.0);
        assert!(lan_trigger > 1500.0 && lan_trigger < 1800.0);
        assert!(tailscale_trigger > 7000.0);
        assert!(tailscale_trigger > lan_trigger * 4.0);

        tailscale.reset_for_thread();
        assert!((tailscale.effective_velocity_px_per_ms(600.0) - 0.0).abs() < f64::EPSILON);
        assert_eq!(
            tailscale.record_scroll(vp(-1000.0, 20_000.0, 1000.0), 600.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            tailscale.record_scroll(vp(-1160.0, 20_000.0, 1000.0), 620.0, true),
            PrefetchDecision::Idle
        );
        assert!(tailscale.dynamic_trigger_px(1000.0, 620.0) > 7000.0);
    }

    #[test]
    fn dynamic_chunk_limit_scales_from_lightweight_reading_up_to_server_cap() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-100.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-130.0, 20_000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(estimator.recommended_limit(100.0), DEFAULT_PREFETCH_LIMIT);

        let mut medium = ScrollPrefetchEstimator::new();
        assert_eq!(
            medium.record_scroll(vp(-100.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            medium.record_scroll(vp(-160.0, 20_000.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        let medium_limit = medium.recommended_limit(20.0);
        assert!(medium_limit > DEFAULT_PREFETCH_LIMIT);
        assert!(medium_limit < MAX_PREFETCH_LIMIT);

        let mut fling = ScrollPrefetchEstimator::new();
        assert_eq!(
            fling.record_scroll(vp(-100.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            fling.record_scroll(vp(-260.0, 20_000.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(fling.recommended_limit(20.0), MAX_PREFETCH_LIMIT);
    }

    #[test]
    fn post_response_pipelining_refills_in_zone_and_stops_on_exhaustion_empty_or_error_backoff() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-2000.0, 5000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        let first = estimator.record_scroll(vp(-3500.0, 5000.0, 1000.0), 100.0, true);
        assert!(matches!(first, PrefetchDecision::Fetch { .. }));

        assert_eq!(
            estimator.record_scroll(vp(-3900.0, 5000.0, 1000.0), 140.0, true),
            PrefetchDecision::Idle
        );

        let pipeline_next = estimator.record_fetch_success(
            80.0,
            60,
            true,
            Some(vp(-3900.0, 5400.0, 1000.0)),
            180.0,
        );
        assert!(matches!(pipeline_next, PrefetchDecision::Fetch { .. }));

        assert_eq!(
            estimator.record_fetch_success(
                80.0,
                60,
                false,
                Some(vp(-3900.0, 5800.0, 1000.0)),
                260.0,
            ),
            PrefetchDecision::Idle
        );

        estimator.reset_for_thread();
        estimator.seed_viewport_without_intent(vp(-3460.0, 5000.0, 1000.0), 100.0);
        assert_eq!(
            estimator.record_scroll(vp(-3500.0, 5000.0, 1000.0), 300.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );
        assert_eq!(
            estimator
                .record_fetch_success(50.0, 0, true, Some(vp(-3500.0, 5000.0, 1000.0)), 350.0,),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-3501.0, 5000.0, 1000.0), 370.0, true),
            PrefetchDecision::Idle
        );

        estimator.reset_for_thread();
        estimator.seed_viewport_without_intent(vp(-3460.0, 5000.0, 1000.0), 200.0);
        assert_eq!(
            estimator.record_scroll(vp(-3500.0, 5000.0, 1000.0), 400.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );
        estimator.record_fetch_error(450.0);
        assert_eq!(
            estimator.record_scroll(vp(-3700.0, 5000.0, 1000.0), 500.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-3720.0, 5000.0, 1000.0), 1500.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );
        estimator.record_fetch_error(1550.0);
        assert_eq!(
            estimator.record_scroll(vp(-3740.0, 5000.0, 1000.0), 3000.0, true),
            PrefetchDecision::Idle
        );
        assert!(estimator.begin_manual_fetch(3010.0).is_some());
        assert_eq!(
            estimator.record_fetch_success(
                60.0,
                120,
                true,
                Some(vp(-3740.0, 12_000.0, 1000.0)),
                3070.0,
            ),
            PrefetchDecision::Idle
        );
    }

    #[test]
    fn initial_bottom_does_not_auto_prefetch_and_short_thread_wheel_triggers_once() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(0.0, 1200.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-40.0, 1200.0, 1000.0), 200.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );

        let mut short_est = ScrollPrefetchEstimator::new();
        let short_vp = vp(0.0, 800.0, 800.0);
        assert_eq!(
            short_est.record_upward_wheel_short_thread(short_vp, 40.0, 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            short_est.record_upward_wheel_short_thread(short_vp, -40.0, 10.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );
        assert_eq!(
            short_est.record_upward_wheel_short_thread(short_vp, -40.0, 20.0, true),
            PrefetchDecision::Idle
        );
    }

    #[test]
    fn first_unseeded_nonzero_scroll_sample_does_not_assume_upward_intent() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-3500.0, 5000.0, 1000.0), 100.0, true),
            PrefetchDecision::Idle
        );
        assert!(!estimator.has_upward_intent);
        assert_eq!(
            estimator.record_scroll(vp(-3540.0, 5000.0, 1000.0), 300.0, true),
            PrefetchDecision::Fetch {
                limit: DEFAULT_PREFETCH_LIMIT
            }
        );
    }

    #[test]
    fn micro_jitter_is_ignored_while_steady_trackpad_steps_accumulate() {
        let mut estimator = ScrollPrefetchEstimator::new();
        assert_eq!(
            estimator.record_scroll(vp(-500.0, 20_000.0, 1000.0), 0.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-500.5, 20_000.0, 1000.0), 10.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-500.0, 20_000.0, 1000.0), 20.0, true),
            PrefetchDecision::Idle
        );
        assert!((estimator.effective_velocity_px_per_ms(20.0) - 0.0).abs() < f64::EPSILON);

        assert_eq!(
            estimator.record_scroll(vp(-501.0, 20_000.0, 1000.0), 28.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-502.0, 20_000.0, 1000.0), 36.0, true),
            PrefetchDecision::Idle
        );
        assert_eq!(
            estimator.record_scroll(vp(-503.0, 20_000.0, 1000.0), 44.0, true),
            PrefetchDecision::Idle
        );
        assert!(estimator.effective_velocity_px_per_ms(44.0) > 0.05);
    }
}
