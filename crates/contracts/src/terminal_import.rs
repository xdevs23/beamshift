// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTerminalSessionResponse {
    pub conversation_id: i64,
    pub harness: HarnessId,
    pub mode: TerminalSessionImportModeWire,
    pub source_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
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
