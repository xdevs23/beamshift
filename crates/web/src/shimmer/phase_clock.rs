// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;

use super::{ShimmerMode, ShimmerPace};

pub const SHIMMER_FAST_PERIOD_MS: f64 = 1_200.0;
pub const SHIMMER_CALM_PERIOD_MS: f64 = 3_200.0;
pub const SHIMMER_LIVE_PERIOD_MS: f64 = 4_000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShimmerPhaseClock {
    anchor_ms: Option<f64>,
    anchor_phase: f64,
    pace: ShimmerPace,
    active_calm: usize,
    active_fast: usize,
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
            anchor_ms: None,
            anchor_phase: 0.0,
            pace: ShimmerPace::Calm,
            active_calm: 0,
            active_fast: 0,
        }
    }

    const fn desired_pace(&self) -> Option<ShimmerPace> {
        if self.active_calm > 0 {
            Some(ShimmerPace::Calm)
        } else if self.active_fast > 0 {
            Some(ShimmerPace::Fast)
        } else {
            None
        }
    }

    fn sanitize_now_ms(now_ms: f64, floor: f64) -> f64 {
        if now_ms.is_finite() {
            now_ms.max(floor)
        } else {
            floor
        }
    }

    #[must_use]
    pub fn phase_at(&self, now_ms: f64) -> f64 {
        let Some(anchor_ms) = self.anchor_ms else {
            let safe_now = Self::sanitize_now_ms(now_ms, 0.0);
            return (safe_now / self.pace.period_ms()).rem_euclid(1.0);
        };
        let safe_now = Self::sanitize_now_ms(now_ms, anchor_ms);
        let elapsed_ms = safe_now - anchor_ms;
        (self.anchor_phase + elapsed_ms / self.pace.period_ms()).rem_euclid(1.0)
    }

    #[must_use]
    pub fn delay_ms_for_mode(&self, mode: ShimmerMode, now_ms: f64) -> Option<f64> {
        match mode {
            ShimmerMode::None => None,
            ShimmerMode::Calm | ShimmerMode::Fast => {
                let period_ms = mode.period_ms()?;
                Some(negative_delay_ms(self.phase_at(now_ms), period_ms))
            }
            ShimmerMode::Live => {
                let safe_now = Self::sanitize_now_ms(now_ms, 0.0);
                let phase = (safe_now / SHIMMER_LIVE_PERIOD_MS).rem_euclid(1.0);
                Some(negative_delay_ms(phase, SHIMMER_LIVE_PERIOD_MS))
            }
        }
    }

    fn clamp_now(&self, now_ms: f64) -> f64 {
        match self.anchor_ms {
            Some(anchor) => Self::sanitize_now_ms(now_ms, anchor),
            None => Self::sanitize_now_ms(now_ms, 0.0),
        }
    }

    fn apply_mode_change(&mut self, prev: ShimmerMode, next: ShimmerMode, safe_now: f64) {
        let phase_before = self.phase_at(safe_now);

        match prev {
            ShimmerMode::Calm => self.active_calm = self.active_calm.saturating_sub(1),
            ShimmerMode::Fast => self.active_fast = self.active_fast.saturating_sub(1),
            ShimmerMode::None | ShimmerMode::Live => {}
        }
        match next {
            ShimmerMode::Calm => self.active_calm = self.active_calm.saturating_add(1),
            ShimmerMode::Fast => self.active_fast = self.active_fast.saturating_add(1),
            ShimmerMode::None | ShimmerMode::Live => {}
        }

        if prev.pace().is_some() || next.pace().is_some() {
            if let Some(target_pace) = self.desired_pace() {
                if self.anchor_ms.is_none() || self.pace != target_pace {
                    self.anchor_ms = Some(safe_now);
                    self.anchor_phase = phase_before;
                    self.pace = target_pace;
                }
            } else if self.anchor_ms.is_none() {
                self.anchor_ms = Some(safe_now);
                self.anchor_phase = phase_before;
            }
        }
    }

    pub fn transition(&mut self, prev: ShimmerMode, next: ShimmerMode, now_ms: f64) -> Option<f64> {
        let safe_now = self.clamp_now(now_ms);
        self.apply_mode_change(prev, next, safe_now);
        self.delay_ms_for_mode(next, safe_now)
    }

    pub fn release(&mut self, prev: ShimmerMode, now_ms: f64) {
        let safe_now = self.clamp_now(now_ms);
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
