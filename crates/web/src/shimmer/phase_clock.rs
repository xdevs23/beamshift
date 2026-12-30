// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;

use super::{ShimmerMode, ShimmerPace};

pub const SHIMMER_FAST_PERIOD_MS: f64 = 1_200.0;
pub const SHIMMER_CALM_PERIOD_MS: f64 = 3_200.0;
pub const SHIMMER_LIVE_PERIOD_MS: f64 = 4_000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct PaceLane {
    anchor_ms: Option<f64>,
    anchor_phase: f64,
    active: usize,
}

impl PaceLane {
    const fn new() -> Self {
        Self {
            anchor_ms: None,
            anchor_phase: 0.0,
            active: 0,
        }
    }

    fn phase_at(&self, pace: ShimmerPace, now_ms: f64) -> f64 {
        let period_ms = pace.period_ms();
        let Some(anchor_ms) = self.anchor_ms else {
            let safe_now = sanitize_now_ms(now_ms, 0.0);
            return (safe_now / period_ms).rem_euclid(1.0);
        };
        let safe_now = sanitize_now_ms(now_ms, anchor_ms);
        let elapsed_ms = safe_now - anchor_ms;
        (self.anchor_phase + elapsed_ms / period_ms).rem_euclid(1.0)
    }

    fn seed(&mut self, now_ms: f64, phase: f64) {
        self.anchor_ms = Some(now_ms);
        self.anchor_phase = phase.rem_euclid(1.0);
    }
}

const fn other_pace(pace: ShimmerPace) -> ShimmerPace {
    match pace {
        ShimmerPace::Calm => ShimmerPace::Fast,
        ShimmerPace::Fast => ShimmerPace::Calm,
    }
}

fn sanitize_now_ms(now_ms: f64, floor: f64) -> f64 {
    if now_ms.is_finite() {
        now_ms.max(floor)
    } else {
        floor
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShimmerPhaseClock {
    calm: PaceLane,
    fast: PaceLane,
    last_now_ms: f64,
    last_released_pace: Option<ShimmerPace>,
}

impl Default for ShimmerPhaseClock {
    fn default() -> Self {
        Self::new()
    }
}

impl ShimmerPhaseClock {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            calm: PaceLane::new(),
            fast: PaceLane::new(),
            last_now_ms: 0.0,
            last_released_pace: None,
        }
    }

    const fn lane(&self, pace: ShimmerPace) -> &PaceLane {
        match pace {
            ShimmerPace::Calm => &self.calm,
            ShimmerPace::Fast => &self.fast,
        }
    }

    const fn lane_mut(&mut self, pace: ShimmerPace) -> &mut PaceLane {
        match pace {
            ShimmerPace::Calm => &mut self.calm,
            ShimmerPace::Fast => &mut self.fast,
        }
    }

    #[must_use]
    pub fn phase_at_pace(&self, pace: ShimmerPace, now_ms: f64) -> f64 {
        let safe_now = sanitize_now_ms(now_ms, self.last_now_ms);
        self.lane(pace).phase_at(pace, safe_now)
    }

    #[must_use]
    pub fn delay_ms_for_mode(&self, mode: ShimmerMode, now_ms: f64) -> Option<f64> {
        let safe_now = sanitize_now_ms(now_ms, self.last_now_ms);
        let period_ms = mode.period_ms()?;
        let phase = match mode.pace() {
            Some(pace) => self.phase_at_pace(pace, safe_now),
            None => (safe_now / period_ms).rem_euclid(1.0),
        };
        Some(negative_delay_ms(phase, period_ms))
    }

    fn apply_mode_change(&mut self, prev: ShimmerMode, next: ShimmerMode, safe_now: f64) {
        let prev_pace = prev.pace();
        let next_pace = next.pace();

        if let Some(pace) = prev_pace {
            let lane = self.lane_mut(pace);
            lane.active = lane.active.saturating_sub(1);
        }

        if let Some(target_pace) = next_pace {
            let peer_pace = other_pace(target_pace);
            let target_active = self.lane(target_pace).active;
            let target_unanchored = self.lane(target_pace).anchor_ms.is_none();
            let peer_lane = *self.lane(peer_pace);

            let should_seed_from_peer = target_active == 0
                && peer_lane.anchor_ms.is_some()
                && (prev_pace == Some(peer_pace)
                    || self.last_released_pace == Some(peer_pace)
                    || (peer_lane.active > 0 && self.last_released_pace != Some(target_pace)));

            if should_seed_from_peer {
                let peer_phase = peer_lane.phase_at(peer_pace, safe_now);
                self.lane_mut(target_pace).seed(safe_now, peer_phase);
            } else if target_unanchored {
                let initial_phase = (safe_now / target_pace.period_ms()).rem_euclid(1.0);
                self.lane_mut(target_pace).seed(safe_now, initial_phase);
            }

            let target = self.lane_mut(target_pace);
            target.active = target.active.saturating_add(1);
            self.last_released_pace = None;
        } else if let Some(released_pace) = prev_pace {
            self.last_released_pace = Some(released_pace);
        }
    }

    pub fn transition(&mut self, prev: ShimmerMode, next: ShimmerMode, now_ms: f64) -> Option<f64> {
        let safe_now = sanitize_now_ms(now_ms, self.last_now_ms);
        self.last_now_ms = safe_now;
        self.apply_mode_change(prev, next, safe_now);
        self.delay_ms_for_mode(next, safe_now)
    }

    pub fn release(&mut self, prev: ShimmerMode, now_ms: f64) {
        let safe_now = sanitize_now_ms(now_ms, self.last_now_ms);
        self.last_now_ms = safe_now;
        self.apply_mode_change(prev, ShimmerMode::None, safe_now);
    }
}

#[must_use]
pub fn negative_delay_ms(phase: f64, period_ms: f64) -> f64 {
    if !phase.is_finite() || !period_ms.is_finite() || period_ms <= 0.0 {
        return 0.0;
    }
    let offset = phase.rem_euclid(1.0) * period_ms;
    if offset <= 0.0 { 0.0 } else { -offset }
}

#[must_use]
pub fn format_shimmer_delay_css(delay_ms: f64) -> String {
    if !delay_ms.is_finite() || delay_ms.abs() < 0.05 {
        return String::from("0ms");
    }
    let clamped = delay_ms.min(0.0);
    format!("{clamped:.1}ms")
}

#[cfg(target_arch = "wasm32")]
fn monotonic_now_ms() -> f64 {
    thread_local! {
        static LAST_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }
    let raw = web_sys::window()
        .and_then(|window| window.performance())
        .map_or_else(js_sys::Date::now, |perf| perf.now());
    LAST_MS.with(|cell| {
        let prev = cell.get();
        let next = if raw.is_finite() && raw >= prev {
            raw
        } else {
            prev
        };
        cell.set(next);
        next
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn monotonic_now_ms() -> f64 {
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1_000.0
}

thread_local! {
    static GLOBAL_SHIMMER_CLOCK: RefCell<ShimmerPhaseClock> = const { RefCell::new(ShimmerPhaseClock::new()) };
}

pub(super) fn transition_global_shimmer_mode(
    prev: ShimmerMode,
    next: ShimmerMode,
) -> Option<String> {
    let now_ms = monotonic_now_ms();
    GLOBAL_SHIMMER_CLOCK.with(|slot| {
        slot.borrow_mut()
            .transition(prev, next, now_ms)
            .map(format_shimmer_delay_css)
    })
}

pub(super) fn delay_css_for_global_mode(mode: ShimmerMode) -> Option<String> {
    let now_ms = monotonic_now_ms();
    GLOBAL_SHIMMER_CLOCK.with(|slot| {
        slot.borrow()
            .delay_ms_for_mode(mode, now_ms)
            .map(format_shimmer_delay_css)
    })
}

pub(super) fn release_global_shimmer_mode(prev: ShimmerMode) {
    let now_ms = monotonic_now_ms();
    GLOBAL_SHIMMER_CLOCK.with(|slot| {
        slot.borrow_mut().release(prev, now_ms);
    });
}
