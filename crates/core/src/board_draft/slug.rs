// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::str::FromStr;

use super::BoardDraftRejection;

pub const MAX_DRAFT_SLUG_CHARS: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DraftSlug(String);

impl DraftSlug {
    pub fn parse(raw: &str) -> Result<Self, BoardDraftRejection> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(BoardDraftRejection::SlugBlank);
        }
        let normalized = trimmed.to_ascii_lowercase();
        if normalized.chars().count() > MAX_DRAFT_SLUG_CHARS {
            return Err(BoardDraftRejection::SlugTooLong);
        }
        let valid = normalized.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        });
        if !valid {
            return Err(BoardDraftRejection::SlugInvalid);
        }
        Ok(Self(normalized))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl AsRef<str> for DraftSlug {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for DraftSlug {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DraftSlug {
    type Err = BoardDraftRejection;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}
