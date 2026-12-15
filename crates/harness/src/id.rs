// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Borrow;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};

pub const MAX_HARNESS_ID_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidHarnessId {
    Empty,
    TooLong { len: usize, max: usize },
    InvalidCharacter { raw: String, ch: char },
}

impl fmt::Display for InvalidHarnessId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("harness id cannot be empty"),
            Self::TooLong { len, max } => {
                write!(formatter, "harness id length {len} exceeds maximum {max}")
            }
            Self::InvalidCharacter { raw, ch } => {
                write!(
                    formatter,
                    "harness id '{raw}' contains invalid character '{ch}'"
                )
            }
        }
    }
}

impl Error for InvalidHarnessId {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct HarnessId(String);

impl HarnessId {
    pub fn parse(raw: &str) -> Result<Self, InvalidHarnessId> {
        if raw.is_empty() {
            return Err(InvalidHarnessId::Empty);
        }
        if raw.len() > MAX_HARNESS_ID_LEN {
            return Err(InvalidHarnessId::TooLong {
                len: raw.len(),
                max: MAX_HARNESS_ID_LEN,
            });
        }
        for ch in raw.chars() {
            if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_') {
                return Err(InvalidHarnessId::InvalidCharacter {
                    raw: raw.to_owned(),
                    ch,
                });
            }
        }
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HarnessId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for HarnessId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for HarnessId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for HarnessId {
    type Err = InvalidHarnessId;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for HarnessId {
    type Error = InvalidHarnessId;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl TryFrom<&str> for HarnessId {
    type Error = InvalidHarnessId;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl<'de> Deserialize<'de> for HarnessId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;

    use super::{HarnessId, InvalidHarnessId, MAX_HARNESS_ID_LEN};

    #[derive(Debug)]
    enum IdTestError {
        InvalidId(InvalidHarnessId),
        Json(serde_json::Error),
    }

    impl fmt::Display for IdTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for IdTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::InvalidId(err) => Some(err),
                Self::Json(err) => Some(err),
            }
        }
    }

    impl From<InvalidHarnessId> for IdTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<serde_json::Error> for IdTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    #[test]
    fn parses_valid_harness_ids_and_rejects_invalid_ones() -> Result<(), IdTestError> {
        let valid = HarnessId::parse("custom_harness-2")?;
        assert_eq!(valid.as_str(), "custom_harness-2");
        assert_eq!(valid.to_string(), "custom_harness-2");

        assert_eq!(HarnessId::parse(""), Err(InvalidHarnessId::Empty));
        assert_eq!(
            HarnessId::parse("Upper"),
            Err(InvalidHarnessId::InvalidCharacter {
                raw: String::from("Upper"),
                ch: 'U',
            })
        );
        assert_eq!(
            HarnessId::parse("bad/id"),
            Err(InvalidHarnessId::InvalidCharacter {
                raw: String::from("bad/id"),
                ch: '/',
            })
        );
        let too_long = "a".repeat(MAX_HARNESS_ID_LEN + 1);
        assert_eq!(
            HarnessId::parse(&too_long),
            Err(InvalidHarnessId::TooLong {
                len: MAX_HARNESS_ID_LEN + 1,
                max: MAX_HARNESS_ID_LEN,
            })
        );

        let roundtrip_json = serde_json::to_string(&valid)?;
        assert_eq!(roundtrip_json, r#""custom_harness-2""#);
        let decoded: HarnessId = serde_json::from_str(&roundtrip_json)?;
        assert_eq!(decoded, valid);
        assert!(serde_json::from_str::<HarnessId>(r#""BadId""#).is_err());
        assert!(serde_json::from_str::<HarnessId>(r#""""#).is_err());
        Ok(())
    }
}
