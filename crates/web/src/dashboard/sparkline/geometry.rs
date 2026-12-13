// SPDX-License-Identifier: AGPL-3.0-only

use crate::float_convert::float_to_u32;

pub(super) const PAD_TOP: f64 = 8.0;
pub(super) const PAD_BOTTOM: f64 = 6.0;
pub(super) const PAD_X: f64 = 4.0;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct SnappedSample {
    pub index: usize,
    pub x_percent: f64,
}

#[derive(Clone, Copy)]
pub(super) struct CubicSegment {
    pub cp1: (f64, f64),
    pub cp2: (f64, f64),
    pub end: (f64, f64),
}

pub(super) fn plot_x_bounds(width: f64) -> (f64, f64) {
    let inset = PAD_X.min((width - 1.0).max(0.0) * 0.5);
    let left = inset;
    let right = (width - inset).max(left);
    (left, right)
}

pub(super) fn horizontal_step(width: f64, capacity: u32, sample_len: usize) -> f64 {
    let (left, right) = plot_x_bounds(width);
    let plot_width = (right - left).max(1.0);
    let sample_slots = u32::try_from(sample_len).unwrap_or(u32::MAX);
    let slots = capacity.max(sample_slots).max(2);
    plot_width / f64::from(slots - 1)
}

pub(super) fn sample_x(index: usize, len: usize, width: f64, capacity: u32) -> f64 {
    let (left, right) = plot_x_bounds(width);
    let step = horizontal_step(width, capacity, len);
    let last_index = len.saturating_sub(1);
    let from_right = u32::try_from(last_index.saturating_sub(index)).unwrap_or(u32::MAX);
    (right - f64::from(from_right) * step).clamp(left, right)
}

pub(super) fn build_points(
    values: &[f64],
    capacity: u32,
    max_value: f64,
    width: f64,
    baseline_y: f64,
) -> Vec<(f64, f64)> {
    if values.is_empty() {
        return Vec::new();
    }
    let usable_h = (baseline_y - PAD_TOP).max(1.0);
    let safe_max = if max_value.is_finite() && max_value > 0.0 {
        max_value
    } else {
        1.0
    };
    let len = values.len();
    values
        .iter()
        .enumerate()
        .map(|(index, &val)| {
            let x = sample_x(index, len, width, capacity);
            let ratio = clamped_ratio(val, safe_max);
            let y = PAD_TOP + usable_h * (1.0 - ratio);
            (x, y)
        })
        .collect()
}

pub(super) fn compute_monotone_cubic_segments(points: &[(f64, f64)]) -> Vec<CubicSegment> {
    let count = points.len();
    if count < 2 {
        return Vec::new();
    }
    let seg_count = count - 1;
    let mut dx = Vec::with_capacity(seg_count);
    let mut delta = Vec::with_capacity(seg_count);
    for pair in points.windows(2) {
        let h = pair[1].0 - pair[0].0;
        let slope = if h > f64::EPSILON {
            (pair[1].1 - pair[0].1) / h
        } else {
            0.0
        };
        dx.push(h);
        delta.push(slope);
    }

    let mut tangents = vec![0.0_f64; count];
    tangents[0] = delta[0];
    tangents[count - 1] = delta[seg_count - 1];
    for idx in 1..seg_count {
        let prev = delta[idx - 1];
        let next = delta[idx];
        if prev * next > 0.0 {
            tangents[idx] = f64::midpoint(prev, next);
        }
    }

    for idx in 0..seg_count {
        let slope = delta[idx];
        if slope.abs() <= f64::EPSILON {
            tangents[idx] = 0.0;
            tangents[idx + 1] = 0.0;
            continue;
        }
        let alpha = tangents[idx] / slope;
        let beta = tangents[idx + 1] / slope;
        let mag_sq = alpha * alpha + beta * beta;
        if mag_sq > 9.0 {
            let scale = 3.0 / mag_sq.sqrt();
            tangents[idx] = scale * alpha * slope;
            tangents[idx + 1] = scale * beta * slope;
        }
    }

    let mut segments = Vec::with_capacity(seg_count);
    for idx in 0..seg_count {
        let p0 = points[idx];
        let p1 = points[idx + 1];
        let third_h = dx[idx] / 3.0;
        let cp1 = (p0.0 + third_h, p0.1 + tangents[idx] * third_h);
        let cp2 = (p1.0 - third_h, p1.1 - tangents[idx + 1] * third_h);
        segments.push(CubicSegment { cp1, cp2, end: p1 });
    }
    segments
}

pub(super) fn snap_sample_index(
    index: usize,
    width: f64,
    len: usize,
    capacity: u32,
) -> Option<SnappedSample> {
    if len == 0 || index >= len || !width.is_finite() || width < 1.0 {
        return None;
    }
    let x = sample_x(index, len, width, capacity);
    let x_percent = (x / width * 100.0).clamp(0.0, 100.0);
    Some(SnappedSample { index, x_percent })
}

pub(super) fn snap_hover_sample(
    pointer_x: f64,
    width: f64,
    len: usize,
    capacity: u32,
) -> Option<SnappedSample> {
    if len == 0 || !pointer_x.is_finite() || !width.is_finite() || width < 1.0 {
        return None;
    }
    if pointer_x < 0.0 || pointer_x > width {
        return None;
    }
    let (_, right) = plot_x_bounds(width);
    let step = horizontal_step(width, capacity, len);
    let last_offset = u32::try_from(len.saturating_sub(1)).unwrap_or(u32::MAX);
    let first_x = right - f64::from(last_offset) * step;
    let left_margin = if len == 1 {
        (step * 0.5).max(10.0)
    } else {
        (step * 0.5).max(PAD_X)
    };
    if pointer_x < first_x - left_margin {
        return None;
    }
    let steps_from_right = ((right - pointer_x) / step).max(0.0).round();
    let from_right = float_to_u32(steps_from_right).min(last_offset);
    let from_right_usize = usize::try_from(from_right).unwrap_or(0);
    let index = len.saturating_sub(1).saturating_sub(from_right_usize);
    snap_sample_index(index, width, len, capacity)
}

pub(in crate::dashboard) fn normalize_u64_pair(
    a: &[u64],
    b: &[u64],
    floor: u64,
) -> (Vec<f64>, Vec<f64>) {
    let raw_peak = a
        .iter()
        .chain(b.iter())
        .copied()
        .fold(floor, u64::max)
        .max(1);
    let headroom = raw_peak.saturating_add(raw_peak / 8).max(1);
    let scale = |values: &[u64]| -> Vec<f64> {
        values
            .iter()
            .map(|&val| {
                let scaled = u128::from(val).saturating_mul(10_000) / u128::from(headroom);
                let clamped = u32::try_from(scaled).unwrap_or(10_000);
                f64::from(clamped) / 100.0
            })
            .collect()
    };
    (scale(a), scale(b))
}

fn clamped_ratio(value: f64, max_value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    (value / max_value).clamp(0.0, 1.0)
}
