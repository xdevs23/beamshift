// SPDX-License-Identifier: AGPL-3.0-only

pub fn float_to_u32(value: f64) -> u32 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let clamped = value.min(f64::from(u32::MAX)).trunc();
    format!("{clamped:.0}").parse::<u32>().unwrap_or(u32::MAX)
}

pub fn float_to_u16(value: f64) -> u16 {
    u16::try_from(float_to_u32(value)).unwrap_or(u16::MAX)
}
