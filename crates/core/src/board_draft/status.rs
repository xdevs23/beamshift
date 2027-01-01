// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use super::DraftId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoredDraftStatus {
    Waiting,
    Approved,
    Rejected,
    Dismissed,
}

impl StoredDraftStatus {
    pub const ALL: &'static [Self] = &[
        Self::Waiting,
        Self::Approved,
        Self::Rejected,
        Self::Dismissed,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Dismissed => "dismissed",
        }
    }
}

impl fmt::Display for StoredDraftStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredDraftStatusParseError {
    pub raw: String,
}

impl fmt::Display for StoredDraftStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown stored draft status: {}", self.raw)
    }
}

impl Error for StoredDraftStatusParseError {}

impl FromStr for StoredDraftStatus {
    type Err = StoredDraftStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "waiting" => Ok(Self::Waiting),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "dismissed" => Ok(Self::Dismissed),
            other => Err(StoredDraftStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftStatus {
    Waiting,
    Approved,
    Rejected,
    Dismissed,
    Superseded,
}

impl DraftStatus {
    pub const ALL: &'static [Self] = &[
        Self::Waiting,
        Self::Approved,
        Self::Rejected,
        Self::Dismissed,
        Self::Superseded,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Dismissed => "dismissed",
            Self::Superseded => "superseded",
        }
    }
}

impl fmt::Display for DraftStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftStatusParseError {
    pub raw: String,
}

impl fmt::Display for DraftStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft status: {}", self.raw)
    }
}

impl Error for DraftStatusParseError {}

impl FromStr for DraftStatus {
    type Err = DraftStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "waiting" => Ok(Self::Waiting),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "dismissed" => Ok(Self::Dismissed),
            "superseded" => Ok(Self::Superseded),
            other => Err(DraftStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[must_use]
pub const fn derive_effective_draft_status(
    stored: StoredDraftStatus,
    superseded_by: Option<DraftId>,
) -> DraftStatus {
    match (stored, superseded_by) {
        (StoredDraftStatus::Waiting, Some(_)) => DraftStatus::Superseded,
        (StoredDraftStatus::Waiting, None) => DraftStatus::Waiting,
        (StoredDraftStatus::Approved, _) => DraftStatus::Approved,
        (StoredDraftStatus::Rejected, _) => DraftStatus::Rejected,
        (StoredDraftStatus::Dismissed, _) => DraftStatus::Dismissed,
    }
}
