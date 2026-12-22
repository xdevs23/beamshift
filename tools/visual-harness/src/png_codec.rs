// SPDX-License-Identifier: AGPL-3.0-only

use std::io::Cursor;
use std::path::Path;

use crate::env::checked_usize_from_u32;
use crate::error::{HarnessError, HarnessResult};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    pub fn filled(width: u32, height: u32, rgba: [u8; 4]) -> HarnessResult<Self> {
        let w = checked_usize_from_u32(width, "image width")?;
        let h = checked_usize_from_u32(height, "image height")?;
        let count = w
            .checked_mul(h)
            .ok_or_else(|| HarnessError::overflow("image pixel count overflow"))?;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| HarnessError::overflow("image byte length overflow"))?;
        let mut pixels = Vec::with_capacity(byte_len);
        for _ in 0..count {
            pixels.extend_from_slice(&rgba);
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn set_pixel(&mut self, x: u32, y: u32, rgba: [u8; 4]) -> HarnessResult<()> {
        if x < self.width && y < self.height {
            let y_us = checked_usize_from_u32(y, "pixel y")?;
            let w_us = checked_usize_from_u32(self.width, "image width")?;
            let x_us = checked_usize_from_u32(x, "pixel x")?;
            let idx = y_us
                .checked_mul(w_us)
                .and_then(|row| row.checked_add(x_us))
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| HarnessError::overflow("pixel index overflow"))?;
            let end = idx
                .checked_add(4)
                .ok_or_else(|| HarnessError::overflow("pixel slice end overflow"))?;
            if end <= self.pixels.len() {
                self.pixels[idx..end].copy_from_slice(&rgba);
            }
        }
        Ok(())
    }

    pub fn fill_rect(
        &mut self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        rgba: [u8; 4],
    ) -> HarnessResult<()> {
        let x_end = x.saturating_add(w).min(self.width);
        let y_end = y.saturating_add(h).min(self.height);
        for py in y..y_end {
            for px in x..x_end {
                self.set_pixel(px, py, rgba)?;
            }
        }
        Ok(())
    }

    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> HarnessResult<Self> {
        if width == 0 || height == 0 {
            return Err(HarnessError::assertion(
                "cannot crop image to zero width or height",
            ));
        }
        let x_end = x
            .checked_add(width)
            .ok_or_else(|| HarnessError::overflow("crop x_end overflow"))?;
        let y_end = y
            .checked_add(height)
            .ok_or_else(|| HarnessError::overflow("crop y_end overflow"))?;
        if x_end > self.width || y_end > self.height {
            return Err(HarnessError::assertion(format!(
                "crop bounds ({x}, {y}, {width}x{height}) exceed image size ({}x{})",
                self.width, self.height
            )));
        }
        let dst_w = checked_usize_from_u32(width, "crop width")?;
        let dst_h = checked_usize_from_u32(height, "crop height")?;
        let cap = dst_w
            .checked_mul(dst_h)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| HarnessError::overflow("crop buffer capacity overflow"))?;
        let mut pixels = Vec::with_capacity(cap);
        let row_stride = checked_usize_from_u32(self.width, "source width")?
            .checked_mul(4)
            .ok_or_else(|| HarnessError::overflow("source row stride overflow"))?;
        let x_off = checked_usize_from_u32(x, "crop x")?
            .checked_mul(4)
            .ok_or_else(|| HarnessError::overflow("crop x offset overflow"))?;
        let copy_len = dst_w
            .checked_mul(4)
            .ok_or_else(|| HarnessError::overflow("crop copy length overflow"))?;
        for py in y..y_end {
            let py_us = checked_usize_from_u32(py, "crop y")?;
            let row_start = py_us
                .checked_mul(row_stride)
                .and_then(|r| r.checked_add(x_off))
                .ok_or_else(|| HarnessError::overflow("crop row start overflow"))?;
            let row_end = row_start
                .checked_add(copy_len)
                .ok_or_else(|| HarnessError::overflow("crop row end overflow"))?;
            pixels.extend_from_slice(&self.pixels[row_start..row_end]);
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }
}

pub fn decode_png(bytes: &[u8]) -> HarnessResult<RgbaImage> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| HarnessError::png_decode("read PNG header", err))?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or_else(|| HarnessError::assertion("PNG image dimensions overflow buffer size"))?;
    let mut raw = vec![0_u8; buf_size];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|err| HarnessError::png_decode("decode PNG frame", err))?;
    let data = &raw[..info.buffer_size()];
    let w_us = checked_usize_from_u32(info.width, "decoded PNG width")?;
    let h_us = checked_usize_from_u32(info.height, "decoded PNG height")?;
    let pixel_count = w_us
        .checked_mul(h_us)
        .ok_or_else(|| HarnessError::overflow("decoded PNG pixel count overflow"))?;
    let rgba_bytes = pixel_count
        .checked_mul(4)
        .ok_or_else(|| HarnessError::overflow("decoded PNG RGBA buffer overflow"))?;
    let mut pixels = Vec::with_capacity(rgba_bytes);
    match info.color_type {
        png::ColorType::Rgba => {
            if data.len() != rgba_bytes {
                return Err(HarnessError::assertion(format!(
                    "decoded RGBA PNG byte length {} != expected {rgba_bytes}",
                    data.len()
                )));
            }
            pixels.extend_from_slice(data);
        }
        png::ColorType::Rgb => {
            let (chunks, rem) = data.as_chunks::<3>();
            if !rem.is_empty() {
                return Err(HarnessError::assertion(format!(
                    "decoded RGB PNG had {} trailing byte(s)",
                    rem.len()
                )));
            }
            for chunk in chunks {
                pixels.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            let (chunks, rem) = data.as_chunks::<2>();
            if !rem.is_empty() {
                return Err(HarnessError::assertion(format!(
                    "decoded GrayscaleAlpha PNG had {} trailing byte(s)",
                    rem.len()
                )));
            }
            for chunk in chunks {
                pixels.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in data {
                pixels.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => {
            return Err(HarnessError::assertion(
                "indexed PNG was not expanded by decoder",
            ));
        }
    }
    Ok(RgbaImage {
        width: info.width,
        height: info.height,
        pixels,
    })
}

pub fn decode_png_file(path: &Path) -> HarnessResult<RgbaImage> {
    let bytes = std::fs::read(path)
        .map_err(|err| HarnessError::io(format!("read PNG {}", path.display()), err))?;
    decode_png(&bytes)
}

pub fn encode_png(image: &RgbaImage) -> HarnessResult<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|err| HarnessError::png_encode("write PNG header", err))?;
        writer
            .write_image_data(&image.pixels)
            .map_err(|err| HarnessError::png_encode("write PNG pixel data", err))?;
    }
    Ok(out)
}

pub fn synthetic_card_png(
    width: u32,
    height: u32,
    bg: [u8; 4],
    accent: [u8; 4],
) -> HarnessResult<Vec<u8>> {
    let mut img = RgbaImage::filled(width, height, bg)?;
    let border = 4_u32.min(width / 4).min(height / 4).max(1);
    img.fill_rect(0, 0, width, border, accent)?;
    img.fill_rect(0, height.saturating_sub(border), width, border, accent)?;
    img.fill_rect(0, 0, border, height, accent)?;
    img.fill_rect(width.saturating_sub(border), 0, border, height, accent)?;

    let bar_w = (width / 2).max(2);
    let bar_h = (height / 5).max(2);
    let bx = width.saturating_sub(bar_w) / 2;
    let by = height.saturating_sub(bar_h) / 2;
    img.fill_rect(bx, by, bar_w, bar_h, accent)?;

    encode_png(&img)
}
