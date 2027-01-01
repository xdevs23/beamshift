// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const PICOS_PER_UNIT: i128 = 1_000_000_000_000;
pub const PICOS_PER_MICRO: i128 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrencyParseError {
    pub raw: String,
}

impl fmt::Display for CurrencyParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown currency: {}", self.raw)
    }
}

impl Error for CurrencyParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    Usd,
    Eur,
    Gbp,
    Jpy,
    Credits,
}

impl Currency {
    pub const ALL: &'static [Self] = &[Self::Usd, Self::Eur, Self::Gbp, Self::Jpy, Self::Credits];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usd => "usd",
            Self::Eur => "eur",
            Self::Gbp => "gbp",
            Self::Jpy => "jpy",
            Self::Credits => "credits",
        }
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Currency {
    type Err = CurrencyParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.to_ascii_lowercase().as_str() {
            "usd" => Ok(Self::Usd),
            "eur" => Ok(Self::Eur),
            "gbp" => Ok(Self::Gbp),
            "jpy" => Ok(Self::Jpy),
            "credits" => Ok(Self::Credits),
            _ => Err(CurrencyParseError {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PricingMathError {
    Overflow,
    InvalidDecimal { raw: String },
    TooManyFractionalDigits { raw: String, max_digits: usize },
    NegativeRate { picos: i128 },
}

impl fmt::Display for PricingMathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overflow => formatter.write_str("pricing arithmetic overflow"),
            Self::InvalidDecimal { raw } => write!(formatter, "invalid decimal amount: {raw}"),
            Self::TooManyFractionalDigits { raw, max_digits } => write!(
                formatter,
                "decimal amount {raw} exceeds {max_digits} fractional digits"
            ),
            Self::NegativeRate { picos } => {
                write!(formatter, "pricing rate must be non-negative, got {picos}")
            }
        }
    }
}

impl Error for PricingMathError {}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct MoneyAmount {
    picos: i128,
}

impl MoneyAmount {
    pub const ZERO: Self = Self { picos: 0 };

    #[must_use]
    pub const fn from_picos(picos: i128) -> Self {
        Self { picos }
    }

    #[must_use]
    pub const fn from_per_million_micros(micros_per_million_tokens: u64) -> Self {
        Self {
            picos: micros_per_million_tokens as i128,
        }
    }

    pub fn from_decimal_str(raw: &str) -> Result<Self, PricingMathError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(PricingMathError::InvalidDecimal {
                raw: raw.to_owned(),
            });
        }
        let (negative, rest) = if let Some(stripped) = trimmed.strip_prefix('-') {
            (true, stripped)
        } else if let Some(stripped) = trimmed.strip_prefix('+') {
            (false, stripped)
        } else {
            (false, trimmed)
        };
        if rest.is_empty() {
            return Err(PricingMathError::InvalidDecimal {
                raw: raw.to_owned(),
            });
        }
        let mut parts = rest.split('.');
        let whole_str = parts.next().unwrap_or_default();
        let frac_str = parts.next();
        if parts.next().is_some() {
            return Err(PricingMathError::InvalidDecimal {
                raw: raw.to_owned(),
            });
        }
        if whole_str.is_empty() && frac_str.is_none_or(str::is_empty) {
            return Err(PricingMathError::InvalidDecimal {
                raw: raw.to_owned(),
            });
        }
        let whole = if whole_str.is_empty() {
            0_i128
        } else {
            if !whole_str.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PricingMathError::InvalidDecimal {
                    raw: raw.to_owned(),
                });
            }
            whole_str
                .parse::<i128>()
                .map_err(|_| PricingMathError::Overflow)?
        };
        let frac = if let Some(frac_digits) = frac_str {
            if !frac_digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PricingMathError::InvalidDecimal {
                    raw: raw.to_owned(),
                });
            }
            if frac_digits.len() > 12 {
                return Err(PricingMathError::TooManyFractionalDigits {
                    raw: raw.to_owned(),
                    max_digits: 12,
                });
            }
            let parsed = if frac_digits.is_empty() {
                0_i128
            } else {
                frac_digits
                    .parse::<i128>()
                    .map_err(|_| PricingMathError::Overflow)?
            };
            let scale_pow =
                u32::try_from(12 - frac_digits.len()).map_err(|_| PricingMathError::Overflow)?;
            let scale = 10_i128
                .checked_pow(scale_pow)
                .ok_or(PricingMathError::Overflow)?;
            parsed
                .checked_mul(scale)
                .ok_or(PricingMathError::Overflow)?
        } else {
            0_i128
        };
        let magnitude = whole
            .checked_mul(PICOS_PER_UNIT)
            .and_then(|value| value.checked_add(frac))
            .ok_or(PricingMathError::Overflow)?;
        let picos = if negative {
            magnitude.checked_neg().ok_or(PricingMathError::Overflow)?
        } else {
            magnitude
        };
        Ok(Self { picos })
    }

    #[must_use]
    pub const fn as_picos(self) -> i128 {
        self.picos
    }

    #[must_use]
    pub const fn is_negative(self) -> bool {
        self.picos < 0
    }

    pub fn checked_add(self, rhs: Self) -> Result<Self, PricingMathError> {
        self.picos
            .checked_add(rhs.picos)
            .map(Self::from_picos)
            .ok_or(PricingMathError::Overflow)
    }

    pub fn checked_mul_count(self, count: u64) -> Result<Self, PricingMathError> {
        self.picos
            .checked_mul(i128::from(count))
            .map(Self::from_picos)
            .ok_or(PricingMathError::Overflow)
    }

    #[must_use]
    pub fn to_decimal_string(self) -> String {
        let sign = if self.picos < 0 { "-" } else { "" };
        let abs = self.picos.unsigned_abs();
        let unit = PICOS_PER_UNIT.unsigned_abs();
        let whole = abs / unit;
        let frac = abs % unit;
        if frac == 0 {
            format!("{sign}{whole}")
        } else {
            let frac_padded = format!("{frac:012}");
            let trimmed = frac_padded.trim_end_matches('0');
            format!("{sign}{whole}.{trimmed}")
        }
    }
}

impl fmt::Display for MoneyAmount {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_decimal_string())
    }
}
