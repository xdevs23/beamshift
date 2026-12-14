// SPDX-License-Identifier: AGPL-3.0-only

const F64_EXPONENT_BIAS: u64 = 1023;
const F64_MANTISSA_BITS: u64 = 52;
const F64_EXPONENT_MASK: u64 = 0x7FF;
const F64_MANTISSA_MASK: u64 = (1_u64 << F64_MANTISSA_BITS) - 1;
const F64_IMPLICIT_BIT: u64 = 1_u64 << F64_MANTISSA_BITS;

#[must_use]
pub fn float_to_u64(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let bits = value.to_bits();
    let exp_bits = (bits >> F64_MANTISSA_BITS) & F64_EXPONENT_MASK;
    if exp_bits < F64_EXPONENT_BIAS {
        return 0;
    }
    let shift = exp_bits - F64_EXPONENT_BIAS;
    if shift >= u64::from(u64::BITS) {
        return u64::MAX;
    }
    let mantissa = F64_IMPLICIT_BIT | (bits & F64_MANTISSA_MASK);
    if shift >= F64_MANTISSA_BITS {
        mantissa << (shift - F64_MANTISSA_BITS)
    } else {
        mantissa >> (F64_MANTISSA_BITS - shift)
    }
}

#[must_use]
pub fn float_to_u32(value: f64) -> u32 {
    u32::try_from(float_to_u64(value)).unwrap_or(u32::MAX)
}

#[must_use]
pub fn float_to_u16(value: f64) -> u16 {
    u16::try_from(float_to_u32(value)).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::{float_to_u16, float_to_u32, float_to_u64};

    #[test]
    fn converts_floats_to_unsigned_integers_without_string_round_trip() {
        assert_eq!(float_to_u64(0.0), 0);
        assert_eq!(float_to_u64(-5.0), 0);
        assert_eq!(float_to_u64(f64::NAN), 0);
        assert_eq!(float_to_u64(f64::INFINITY), 0);
        assert_eq!(float_to_u64(f64::NEG_INFINITY), 0);
        assert_eq!(float_to_u64(0.9999), 0);
        assert_eq!(float_to_u64(1.0), 1);
        assert_eq!(float_to_u64(1.99), 1);
        assert_eq!(float_to_u64(1024.75), 1024);
        assert_eq!(float_to_u64(f64::from(u32::MAX)), u64::from(u32::MAX));
        assert_eq!(float_to_u64(9_007_199_254_740_992.0), 1_u64 << 53);
        assert_eq!(float_to_u64(18_446_744_073_709_551_616.0), u64::MAX);
        assert_eq!(float_to_u64(1e30), u64::MAX);

        assert_eq!(float_to_u32(42.9), 42);
        assert_eq!(float_to_u32(1e12), u32::MAX);
        assert_eq!(float_to_u16(70_000.0), u16::MAX);
    }
}
