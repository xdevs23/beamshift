// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathConflictActionWire {
    Reuse,
    Convert,
    MoveAside,
    Delete,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathConflictKindWire {
    ManagedWorktree,
    ExistingGitRepo,
    NonEmptyDirectory,
    EmptyDirectory,
    ManagedRepo,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathConflictDetails {
    pub existing_path: String,
    pub kind: PathConflictKindWire,
    pub allowed_actions: Vec<PathConflictActionWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default)]
    pub is_dirty: bool,
}

#[cfg(test)]
mod tests {
    use super::{PathConflictActionWire, PathConflictDetails, PathConflictKindWire};
    use crate::{ApiErrorDetails, ApiErrorResponse};

    #[test]
    fn path_conflict_details_round_trip_and_handle_unknown_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let details = PathConflictDetails {
            existing_path: String::from("/var/lib/beamshift/worktrees/proj-1/wt-feat"),
            kind: PathConflictKindWire::ManagedWorktree,
            allowed_actions: vec![
                PathConflictActionWire::Reuse,
                PathConflictActionWire::MoveAside,
                PathConflictActionWire::Delete,
            ],
            hint: Some(String::from("Existing worktree folder found on disk.")),
            is_dirty: true,
        };
        let err = ApiErrorResponse {
            code: String::from("path_already_exists"),
            message: String::from("A folder already exists at the target worktree path."),
            details: Some(ApiErrorDetails::PathConflict(details.clone())),
        };
        let encoded = serde_json::to_string(&err)?;
        let decoded: ApiErrorResponse = serde_json::from_str(&encoded)?;
        assert_eq!(
            decoded.details,
            Some(ApiErrorDetails::PathConflict(details))
        );

        let future_action: PathConflictActionWire = serde_json::from_str(r#""future_action""#)?;
        assert_eq!(future_action, PathConflictActionWire::Unknown);

        let future_kind: PathConflictKindWire = serde_json::from_str(r#""future_kind""#)?;
        assert_eq!(future_kind, PathConflictKindWire::Unknown);
        Ok(())
    }
}
