// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::ManagerAttachmentUploadResponse;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftScopeKindWire {
    ManagerChat,
    CodingChat,
    ScratchChat,
    BoardTask,
    BoardComment,
    #[serde(other)]
    Unknown,
}

impl DraftScopeKindWire {
    #[must_use]
    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Self::ManagerChat => Some("manager_chat"),
            Self::CodingChat => Some("coding_chat"),
            Self::ScratchChat => Some("scratch_chat"),
            Self::BoardTask => Some("board_task"),
            Self::BoardComment => Some("board_comment"),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDraftQuoteDto {
    pub quote_id: String,
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDraftDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ManagerAttachmentUploadResponse>,
    #[serde(default)]
    pub quotes: Vec<ServerDraftQuoteDto>,
    pub revision: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by_link_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetServerDraftResponse {
    pub draft: Option<ServerDraftDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutServerDraftRequest {
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default)]
    pub quotes: Vec<ServerDraftQuoteDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutServerDraftResponse {
    pub draft: Option<ServerDraftDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDraftConflictResponse {
    pub code: String,
    pub message: String,
    pub draft: Option<ServerDraftDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::{
        DraftScopeKindWire, GetServerDraftResponse, PutServerDraftRequest, PutServerDraftResponse,
        ServerDraftConflictResponse, ServerDraftDto, ServerDraftQuoteDto,
    };
    use crate::ChangeTopic;

    #[test]
    fn drafts_contracts_round_trip() -> Result<(), serde_json::Error> {
        let req = PutServerDraftRequest {
            scope_kind: DraftScopeKindWire::ManagerChat,
            target_id: String::from("42"),
            body: String::from("hello world"),
            title: None,
            attachment_ids: vec![String::from("att-1")],
            quotes: vec![ServerDraftQuoteDto {
                quote_id: String::from("q0"),
                label: String::from("Quote"),
                text: String::from("quoted text"),
            }],
            expected_revision: Some(2),
        };
        let raw = serde_json::to_string(&req)?;
        let decoded: PutServerDraftRequest = serde_json::from_str(&raw)?;
        assert_eq!(decoded, req);

        let dto = ServerDraftDto {
            project_id: Some(String::from("p1")),
            scope_kind: DraftScopeKindWire::BoardTask,
            target_id: String::from("new"),
            body: String::from("details"),
            title: Some(String::from("Task title")),
            attachment_ids: Vec::new(),
            attachments: Vec::new(),
            quotes: Vec::new(),
            revision: 3,
            updated_at: 1_700_000_000_000,
            updated_by_link_id: Some(7),
        };
        let get_resp = GetServerDraftResponse {
            draft: Some(dto.clone()),
            revision: Some(3),
        };
        let put_resp = PutServerDraftResponse {
            draft: Some(dto.clone()),
            revision: Some(3),
        };
        let conflict_resp = ServerDraftConflictResponse {
            code: String::from("draft_revision_conflict"),
            message: String::from("Draft revision conflict."),
            draft: Some(dto),
            revision: Some(3),
        };
        assert_eq!(
            serde_json::from_str::<GetServerDraftResponse>(&serde_json::to_string(&get_resp)?)?,
            get_resp
        );
        assert_eq!(
            serde_json::from_str::<PutServerDraftResponse>(&serde_json::to_string(&put_resp)?)?,
            put_resp
        );
        assert_eq!(
            serde_json::from_str::<ServerDraftConflictResponse>(&serde_json::to_string(
                &conflict_resp
            )?)?,
            conflict_resp
        );

        for (topic, expected) in [
            (ChangeTopic::ManagerDrafts, "\"manager-drafts\""),
            (ChangeTopic::CodingDrafts, "\"coding-drafts\""),
            (ChangeTopic::BoardDrafts, "\"board-drafts\""),
        ] {
            let topic_raw = serde_json::to_string(&topic)?;
            assert_eq!(topic_raw, expected);
            assert_eq!(serde_json::from_str::<ChangeTopic>(&topic_raw)?, topic);
        }
        assert_eq!(
            serde_json::from_str::<DraftScopeKindWire>("\"future_scope\"")?,
            DraftScopeKindWire::Unknown
        );
        Ok(())
    }
}
