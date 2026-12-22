// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::env::{checked_usize_from_u32, checked_usize_from_u64};
use crate::error::{HarnessError, HarnessResult};
use crate::png_codec::RgbaImage;
use crate::receipt::ComparisonOptions;

pub const DIFF_WINDOW_RADIUS: u32 = 2;
pub const DIFF_CONTRAST_MARGIN: f64 = 10.0;
pub const DIFF_REGION_MARGIN: u32 = 24;

pub const COLOR_ADDED: [u8; 4] = [0, 150, 0, 255];
pub const COLOR_REMOVED: [u8; 4] = [220, 0, 0, 255];
pub const COLOR_NEUTRAL: [u8; 4] = [40, 90, 255, 255];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffColoringParams {
    pub window_radius: u32,
    pub contrast_margin: f64,
    pub added_rgb: [u8; 3],
    pub removed_rgb: [u8; 3],
    pub neutral_rgb: [u8; 3],
    pub unchanged_blend_white: f64,
}

impl Default for DiffColoringParams {
    fn default() -> Self {
        Self {
            window_radius: DIFF_WINDOW_RADIUS,
            contrast_margin: DIFF_CONTRAST_MARGIN,
            added_rgb: [COLOR_ADDED[0], COLOR_ADDED[1], COLOR_ADDED[2]],
            removed_rgb: [COLOR_REMOVED[0], COLOR_REMOVED[1], COLOR_REMOVED[2]],
            neutral_rgb: [COLOR_NEUTRAL[0], COLOR_NEUTRAL[1], COLOR_NEUTRAL[2]],
            unchanged_blend_white: 0.5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelBBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelBBox {
    pub fn expand_clamped(self, margin: u32, img_width: u32, img_height: u32) -> Self {
        let x0 = self.x.saturating_sub(margin);
        let y0 = self.y.saturating_sub(margin);
        let x1 = self
            .x
            .saturating_add(self.width)
            .saturating_add(margin)
            .min(img_width);
        let y1 = self
            .y
            .saturating_add(self.height)
            .saturating_add(margin)
            .min(img_height);
        Self {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0),
            height: y1.saturating_sub(y0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PixelDiffOutput {
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub added_pixels: u64,
    pub removed_pixels: u64,
    pub neutral_pixels: u64,
    pub changed_ratio: f64,
    pub changed_bbox: Option<PixelBBox>,
    pub raw_mask_image: RgbaImage,
    pub colored_diff_image: RgbaImage,
}

pub fn pixel_luma(rgba: [u8; 4]) -> f64 {
    let opacity = f64::from(rgba[3]) / 255.0;
    let rgb_luma = 0.298_895_31 * f64::from(rgba[0])
        + 0.586_622_47 * f64::from(rgba[1])
        + 0.114_482_23 * f64::from(rgba[2]);
    rgb_luma * opacity + 255.0 * (1.0 - opacity)
}

fn f64_to_u8_round(value: f64) -> u8 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= 255.0 {
        return 255;
    }
    let target = value.round();
    let mut lo = 0_u8;
    let mut hi = 255_u8;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if f64::from(mid) < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn u64_to_f64_exactish(value: u64) -> HarnessResult<f64> {
    let hi = u32::try_from(value >> 32)
        .map_err(|_| HarnessError::overflow("u64 high 32 bits overflow"))?;
    let lo = u32::try_from(value & 0xffff_ffff)
        .map_err(|_| HarnessError::overflow("u64 low 32 bits overflow"))?;
    Ok(f64::from(hi) * 4_294_967_296.0 + f64::from(lo))
}

fn unchanged_grayscale_pixel(rgba: [u8; 4], blend_white: f64) -> [u8; 4] {
    let blend = blend_white.clamp(0.0, 1.0);
    let luma = pixel_luma(rgba);
    let v = f64_to_u8_round(luma * (1.0 - blend) + 255.0 * blend);
    [v, v, v, 255]
}

fn local_contrast(
    lumas: &[f64],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    radius: u32,
) -> HarnessResult<f64> {
    let x0 = x.saturating_sub(radius);
    let y0 = y.saturating_sub(radius);
    let x1 = x.saturating_add(radius).min(width.saturating_sub(1));
    let y1 = y.saturating_add(radius).min(height.saturating_sub(1));

    let w_usize = checked_usize_from_u32(width, "contrast width")?;
    let x_usize = checked_usize_from_u32(x, "contrast x")?;
    let y_usize = checked_usize_from_u32(y, "contrast y")?;
    let center_idx = y_usize
        .checked_mul(w_usize)
        .and_then(|r| r.checked_add(x_usize))
        .ok_or_else(|| HarnessError::overflow("contrast center index overflow"))?;
    let center = lumas[center_idx];

    let mut sum = 0.0;
    let mut count = 0_u32;
    for ny in y0..=y1 {
        let row_y = checked_usize_from_u32(ny, "contrast ny")?;
        let row_off = row_y
            .checked_mul(w_usize)
            .ok_or_else(|| HarnessError::overflow("contrast row offset overflow"))?;
        for nx in x0..=x1 {
            if nx == x && ny == y {
                continue;
            }
            let col_x = checked_usize_from_u32(nx, "contrast nx")?;
            sum += lumas[row_off + col_x];
            count += 1;
        }
    }
    if count == 0 {
        Ok(0.0)
    } else {
        let mean = sum / f64::from(count);
        Ok((center - mean).abs())
    }
}

fn precompute_luma(image: &RgbaImage) -> HarnessResult<Vec<f64>> {
    let (chunks, rem) = image.pixels.as_chunks::<4>();
    if !rem.is_empty() {
        return Err(HarnessError::assertion(format!(
            "RGBA image pixel buffer has {} trailing byte(s)",
            rem.len()
        )));
    }
    Ok(chunks.iter().map(|px| pixel_luma(*px)).collect())
}

fn pixels_differ(before: [u8; 4], after: [u8; 4], threshold: f64) -> bool {
    if before == after {
        return false;
    }
    if threshold <= 0.0 {
        return true;
    }
    let max_delta = before
        .iter()
        .zip(after.iter())
        .map(|(&a, &b)| f64::from(a.abs_diff(b)) / 255.0)
        .fold(0.0_f64, f64::max);
    max_delta > threshold
}

struct DiffAccum {
    raw_pixels: Vec<u8>,
    colored_pixels: Vec<u8>,
    changed: u64,
    added: u64,
    removed: u64,
    neutral: u64,
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
}

struct LumaContext<'a> {
    before: &'a [f64],
    after: &'a [f64],
    width: u32,
    height: u32,
    coloring: &'a DiffColoringParams,
}

fn classify_changed_pixel(
    luma: &LumaContext<'_>,
    x: u32,
    y: u32,
    acc: &mut DiffAccum,
) -> HarnessResult<[u8; 4]> {
    let gain = local_contrast(
        luma.after,
        luma.width,
        luma.height,
        x,
        y,
        luma.coloring.window_radius,
    )? - local_contrast(
        luma.before,
        luma.width,
        luma.height,
        x,
        y,
        luma.coloring.window_radius,
    )?;
    if gain > luma.coloring.contrast_margin {
        acc.added += 1;
        Ok([
            luma.coloring.added_rgb[0],
            luma.coloring.added_rgb[1],
            luma.coloring.added_rgb[2],
            255,
        ])
    } else if gain < -luma.coloring.contrast_margin {
        acc.removed += 1;
        Ok([
            luma.coloring.removed_rgb[0],
            luma.coloring.removed_rgb[1],
            luma.coloring.removed_rgb[2],
            255,
        ])
    } else {
        acc.neutral += 1;
        Ok([
            luma.coloring.neutral_rgb[0],
            luma.coloring.neutral_rgb[1],
            luma.coloring.neutral_rgb[2],
            255,
        ])
    }
}

impl DiffAccum {
    fn new(byte_len: usize) -> Self {
        Self {
            raw_pixels: vec![0_u8; byte_len],
            colored_pixels: vec![0_u8; byte_len],
            changed: 0,
            added: 0,
            removed: 0,
            neutral: 0,
            min_x: u32::MAX,
            min_y: u32::MAX,
            max_x: 0,
            max_y: 0,
        }
    }

    fn finish(self, width: u32, height: u32, total_pixels: u64) -> HarnessResult<PixelDiffOutput> {
        let changed_bbox = (self.changed > 0).then(|| PixelBBox {
            x: self.min_x,
            y: self.min_y,
            width: self.max_x - self.min_x + 1,
            height: self.max_y - self.min_y + 1,
        });
        let changed_ratio = if total_pixels == 0 {
            0.0
        } else {
            u64_to_f64_exactish(self.changed)? / u64_to_f64_exactish(total_pixels)?
        };
        Ok(PixelDiffOutput {
            total_pixels,
            changed_pixels: self.changed,
            added_pixels: self.added,
            removed_pixels: self.removed,
            neutral_pixels: self.neutral,
            changed_ratio,
            changed_bbox,
            raw_mask_image: RgbaImage {
                width,
                height,
                pixels: self.raw_pixels,
            },
            colored_diff_image: RgbaImage {
                width,
                height,
                pixels: self.colored_pixels,
            },
        })
    }
}

pub fn compare_images(
    checkpoint: &str,
    before: &RgbaImage,
    after: &RgbaImage,
    options: &ComparisonOptions,
    coloring: &DiffColoringParams,
) -> HarnessResult<PixelDiffOutput> {
    if before.width != after.width || before.height != after.height {
        return Err(HarnessError::DifferentDimensions {
            checkpoint: checkpoint.to_owned(),
            before: (before.width, before.height),
            after: (after.width, after.height),
        });
    }

    let width = before.width;
    let height = before.height;
    let total_pixels = u64::from(width) * u64::from(height);
    let pixel_count = checked_usize_from_u64(total_pixels, "total pixels")?;
    let byte_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| HarnessError::overflow("diff image byte length overflow"))?;
    let before_luma = precompute_luma(before)?;
    let after_luma = precompute_luma(after)?;
    let luma_ctx = LumaContext {
        before: &before_luma,
        after: &after_luma,
        width,
        height,
        coloring,
    };

    let mut acc = DiffAccum::new(byte_len);
    let w_usize = checked_usize_from_u32(width, "image width")?;

    for y in 0..height {
        let row_px = checked_usize_from_u32(y, "pixel y")?
            .checked_mul(w_usize)
            .ok_or_else(|| HarnessError::overflow("pixel row offset overflow"))?;
        for x in 0..width {
            let off = row_px
                .checked_add(checked_usize_from_u32(x, "pixel x")?)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| HarnessError::overflow("pixel byte offset overflow"))?;
            let b_px = [
                before.pixels[off],
                before.pixels[off + 1],
                before.pixels[off + 2],
                before.pixels[off + 3],
            ];
            let a_px = [
                after.pixels[off],
                after.pixels[off + 1],
                after.pixels[off + 2],
                after.pixels[off + 3],
            ];

            if pixels_differ(b_px, a_px, options.threshold) {
                acc.changed += 1;
                acc.min_x = acc.min_x.min(x);
                acc.min_y = acc.min_y.min(y);
                acc.max_x = acc.max_x.max(x);
                acc.max_y = acc.max_y.max(y);
                acc.raw_pixels[off..off + 4].copy_from_slice(&[255, 0, 0, 255]);
                let color = classify_changed_pixel(&luma_ctx, x, y, &mut acc)?;
                acc.colored_pixels[off..off + 4].copy_from_slice(&color);
            } else {
                let gray = unchanged_grayscale_pixel(b_px, coloring.unchanged_blend_white);
                acc.raw_pixels[off..off + 4].copy_from_slice(&gray);
                acc.colored_pixels[off..off + 4].copy_from_slice(&gray);
            }
        }
    }

    acc.finish(width, height, total_pixels)
}
