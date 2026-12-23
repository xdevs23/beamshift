// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

pub use beamshift_contracts::DictationInsert;

use crate::access::AccessLinkId;
use crate::project::ProjectId;

pub const MAX_DRAFT_TARGET_ID_LEN: usize = 128;
pub const MAX_DRAFT_BODY_BYTES: usize = 512 * 1024;
pub const MAX_DRAFT_TITLE_BYTES: usize = 4 * 1024;
pub const MAX_DRAFT_ATTACHMENTS: usize = 64;
pub const MAX_DRAFT_QUOTES: usize = 64;
pub const MAX_DRAFT_QUOTE_ID_BYTES: usize = 128;
pub const MAX_DRAFT_QUOTE_LABEL_BYTES: usize = 512;
pub const MAX_DRAFT_QUOTE_TEXT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftScopeKind {
    ManagerChat,
    CodingChat,
    BoardTask,
    BoardComment,
}

impl DraftScopeKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManagerChat => "manager_chat",
            Self::CodingChat => "coding_chat",
            Self::BoardTask => "board_task",
            Self::BoardComment => "board_comment",
        }
    }
}

impl fmt::Display for DraftScopeKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownDraftScopeKind {
    pub raw: String,
}

impl fmt::Display for UnknownDraftScopeKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft scope kind: {}", self.raw)
    }
}

impl Error for UnknownDraftScopeKind {}

impl FromStr for DraftScopeKind {
    type Err = UnknownDraftScopeKind;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "manager_chat" => Ok(Self::ManagerChat),
            "coding_chat" => Ok(Self::CodingChat),
            "board_task" => Ok(Self::BoardTask),
            "board_comment" => Ok(Self::BoardComment),
            _ => Err(UnknownDraftScopeKind {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[must_use]
pub fn is_valid_draft_target_id(target_id: &str) -> bool {
    !target_id.is_empty()
        && target_id.len() <= MAX_DRAFT_TARGET_ID_LEN
        && target_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':' | b'.'))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DraftKey {
    pub project_id: ProjectId,
    pub scope_kind: DraftScopeKind,
    pub target_id: String,
}

impl DraftKey {
    #[must_use]
    pub fn new(
        project_id: ProjectId,
        scope_kind: DraftScopeKind,
        target_id: impl Into<String>,
    ) -> Self {
        Self {
            project_id,
            scope_kind,
            target_id: target_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDraftQuote {
    pub quote_id: String,
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerDraft {
    pub key: DraftKey,
    pub body: String,
    pub title: Option<String>,
    pub attachment_ids: Vec<String>,
    pub quotes: Vec<ServerDraftQuote>,
    pub revision: i64,
    pub updated_at: i64,
    pub updated_by_link_id: Option<AccessLinkId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpsertServerDraft {
    pub body: String,
    pub title: Option<String>,
    pub attachment_ids: Vec<String>,
    pub quotes: Vec<ServerDraftQuote>,
}

impl UpsertServerDraft {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
            && self.title.as_deref().is_none_or(str::is_empty)
            && self.attachment_ids.is_empty()
            && self.quotes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDictationOutcome {
    pub body: String,
    pub revision: i64,
    pub caret_utf16: usize,
    pub insert: DictationInsert,
}

pub trait ServerDraftStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_draft(&self, key: &DraftKey) -> Result<Option<ServerDraft>, Self::Error>;

    fn upsert_draft(
        &self,
        key: &DraftKey,
        payload: &UpsertServerDraft,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<Option<ServerDraft>, Self::Error>;

    fn splice_draft_dictation(
        &self,
        key: &DraftKey,
        insert: Option<DictationInsert>,
        base_revision: Option<i64>,
        delta: &str,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<Option<DraftDictationOutcome>, Self::Error>;

    fn delete_draft(&self, key: &DraftKey) -> Result<bool, Self::Error>;
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{DraftScopeKind, UpsertServerDraft, is_valid_draft_target_id};

    #[test]
    fn scope_kind_round_trips() {
        for kind in [
            DraftScopeKind::ManagerChat,
            DraftScopeKind::CodingChat,
            DraftScopeKind::BoardTask,
            DraftScopeKind::BoardComment,
        ] {
            assert_eq!(DraftScopeKind::from_str(kind.as_str()).ok(), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert!(DraftScopeKind::from_str("invalid").is_err());
    }

    #[test]
    fn target_id_validation_accepts_expected_shapes_and_rejects_bad_input() {
        assert!(is_valid_draft_target_id("new"));
        assert!(is_valid_draft_target_id("42"));
        assert!(is_valid_draft_target_id("task:12:reply:99"));
        assert!(is_valid_draft_target_id("milestone:new"));
        assert!(!is_valid_draft_target_id(""));
        assert!(!is_valid_draft_target_id("has space"));
        assert!(!is_valid_draft_target_id("bad/slash"));
        assert!(!is_valid_draft_target_id(&"a".repeat(129)));
    }

    #[test]
    fn upsert_empty_check_treats_blank_title_as_empty() {
        assert!(UpsertServerDraft::default().is_empty());
        assert!(
            UpsertServerDraft {
                title: Some(String::new()),
                ..UpsertServerDraft::default()
            }
            .is_empty()
        );
        assert!(
            !UpsertServerDraft {
                body: String::from(" "),
                ..UpsertServerDraft::default()
            }
            .is_empty()
        );
    }
}
