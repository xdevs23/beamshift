// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::dashboard::ConversationKindWire;
use crate::harness::HarnessId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSessionImportModeWire {
    Resume,
    Fork,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSessionOriginWire {
    AgenticVmProjectState,
    HostStore,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSessionPreviewRoleWire {
    User,
    Assistant,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSessionPreviewTurnDto {
    pub role: TerminalSessionPreviewRoleWire,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSessionSummaryDto {
    pub harness: HarnessId,
    pub harness_label: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
    pub turn_count: u32,
    pub origin: TerminalSessionOriginWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_conversation_id: Option<i64>,
    #[serde(default)]
    pub resumed_in_other_kind: bool,
    #[serde(default)]
    pub supports_fork: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSessionListResponse {
    pub sessions: Vec<TerminalSessionSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSessionPreviewResponse {
    pub session: TerminalSessionSummaryDto,
    pub turns: Vec<TerminalSessionPreviewTurnDto>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTerminalSessionRequest {
    pub harness: HarnessId,
    pub session_id: String,
    pub mode: TerminalSessionImportModeWire,
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ConversationKindWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTerminalSessionResponse {
    pub conversation_id: i64,
    pub harness: HarnessId,
    pub mode: TerminalSessionImportModeWire,
    pub source_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ConversationKindWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedSessionOriginDto {
    pub harness: HarnessId,
    pub harness_label: String,
    pub source_session_id: String,
    pub mode: TerminalSessionImportModeWire,
    #[serde(default)]
    pub history_truncated: bool,
    #[serde(default)]
    pub imported_turn_count: u32,
}

#[cfg(test)]
mod tests {
    use super::{
        ConversationKindWire, HarnessId, ImportTerminalSessionRequest,
        ImportTerminalSessionResponse, TerminalSessionImportModeWire, TerminalSessionOriginWire,
        TerminalSessionSummaryDto,
    };

    #[test]
    fn import_request_kind_defaults_to_none_and_round_trips_manager_and_coding()
    -> Result<(), Box<dyn std::error::Error>> {
        let omitted: ImportTerminalSessionRequest =
            serde_json::from_str(r#"{"harness":"cc","session_id":"cc-1","mode":"resume"}"#)?;
        assert_eq!(omitted.kind, None);
        assert_eq!(omitted.worktree_id, None);

        let manager_req = ImportTerminalSessionRequest {
            harness: HarnessId::parse("cc")?,
            session_id: String::from("cc-1"),
            mode: TerminalSessionImportModeWire::Fork,
            worktree_id: None,
            kind: Some(ConversationKindWire::Manager),
        };
        let encoded = serde_json::to_string(&manager_req)?;
        assert!(encoded.contains(r#""kind":"manager""#));
        let decoded: ImportTerminalSessionRequest = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, manager_req);

        let unknown_kind: ImportTerminalSessionRequest = serde_json::from_str(
            r#"{"harness":"cc","session_id":"cc-1","mode":"resume","kind":"future_kind"}"#,
        )?;
        assert_eq!(unknown_kind.kind, Some(ConversationKindWire::Unknown));
        Ok(())
    }

    #[test]
    fn summary_and_response_optional_fields_default_cleanly_for_older_payloads()
    -> Result<(), Box<dyn std::error::Error>> {
        let summary: TerminalSessionSummaryDto = serde_json::from_str(
            r#"{"harness":"cc","harness_label":"CC","session_id":"cc-1","turn_count":2,"origin":"host_store"}"#,
        )?;
        assert_eq!(summary.origin, TerminalSessionOriginWire::HostStore);
        assert!(!summary.resumed_in_other_kind);
        assert!(!summary.supports_fork);
        assert_eq!(summary.imported_conversation_id, None);

        let response: ImportTerminalSessionResponse = serde_json::from_str(
            r#"{"conversation_id":7,"harness":"cc","mode":"resume","source_session_id":"cc-1"}"#,
        )?;
        assert_eq!(response.kind, None);
        Ok(())
    }
}
