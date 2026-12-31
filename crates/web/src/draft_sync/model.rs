// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    DraftScopeKindWire, ManagerAttachmentUploadResponse, PutServerDraftRequest,
    PutServerDraftResponse, ServerDraftDto, ServerDraftQuoteDto,
};
use leptos::prelude::{Callback, ReadSignal};

use crate::chat_role::ChatSurfaceRole;

#[derive(Clone, Copy)]
pub struct DraftsRevs {
    pub manager: ReadSignal<u64>,
    pub coding: ReadSignal<u64>,
    pub board: ReadSignal<u64>,
}

impl DraftsRevs {
    #[must_use]
    pub const fn signal_for_scope(self, scope: DraftScopeKindWire) -> Option<ReadSignal<u64>> {
        match scope {
            DraftScopeKindWire::ManagerChat => Some(self.manager),
            DraftScopeKindWire::CodingChat | DraftScopeKindWire::ScratchChat => Some(self.coding),
            DraftScopeKindWire::BoardTask | DraftScopeKindWire::BoardComment => Some(self.board),
            DraftScopeKindWire::Unknown => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct DraftToastCtx(pub Callback<(String, bool)>);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftSnapshot {
    pub body: String,
    pub title: Option<String>,
    pub attachment_ids: Vec<String>,
    pub quotes: Vec<ServerDraftQuoteDto>,
}

impl DraftSnapshot {
    #[must_use]
    pub fn from_dto(dto: &ServerDraftDto) -> Self {
        Self {
            body: dto.body.clone(),
            title: dto
                .title
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            attachment_ids: dto.attachment_ids.clone(),
            quotes: dto.quotes.clone(),
        }
    }

    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.title.as_deref().is_some_and(str::is_empty) {
            self.title = None;
        }
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
            && self.title.as_deref().is_none_or(str::is_empty)
            && self.attachment_ids.is_empty()
            && self.quotes.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardTaskDraftField {
    Title,
    Description,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DraftSyncTarget {
    pub project_id: Option<String>,
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
}

impl DraftSyncTarget {
    #[must_use]
    pub fn new(
        project_id: impl Into<String>,
        scope_kind: DraftScopeKindWire,
        target_id: impl Into<String>,
    ) -> Self {
        Self {
            project_id: Some(project_id.into()),
            scope_kind,
            target_id: target_id.into(),
        }
    }

    #[must_use]
    pub fn for_scratch_chat(conversation_id: Option<i64>) -> Self {
        Self {
            project_id: None,
            scope_kind: DraftScopeKindWire::ScratchChat,
            target_id: chat_draft_target_id(conversation_id),
        }
    }

    #[must_use]
    pub fn for_chat(
        role: ChatSurfaceRole,
        project_id: Option<&str>,
        conversation_id: Option<i64>,
    ) -> Self {
        match role {
            ChatSurfaceRole::ScratchSession => Self::for_scratch_chat(conversation_id),
            ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => Self {
                project_id: project_id.map(str::to_owned),
                scope_kind: chat_draft_scope(role),
                target_id: chat_draft_target_id(conversation_id),
            },
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        if self.target_id.is_empty() {
            return false;
        }
        if self.scope_kind == DraftScopeKindWire::ScratchChat {
            self.project_id.is_none()
        } else {
            self.project_id
                .as_deref()
                .is_some_and(|pid| !pid.is_empty())
        }
    }

    #[must_use]
    pub fn for_board_comment(
        project_id: &str,
        task_id: i64,
        parent_comment_id: Option<i64>,
    ) -> Self {
        let target_id = match parent_comment_id {
            Some(parent_id) => format!("task:{task_id}:reply:{parent_id}"),
            None => format!("task:{task_id}"),
        };
        Self::new(project_id, DraftScopeKindWire::BoardComment, target_id)
    }

    #[must_use]
    pub fn for_board_task_field(
        project_id: &str,
        task_id: i64,
        field: BoardTaskDraftField,
    ) -> Self {
        let suffix = match field {
            BoardTaskDraftField::Title => "title",
            BoardTaskDraftField::Description => "description",
        };
        Self::new(
            project_id,
            DraftScopeKindWire::BoardTask,
            format!("task:{task_id}:{suffix}"),
        )
    }

    #[must_use]
    pub fn for_board_milestone(project_id: &str, milestone_id: Option<i64>) -> Self {
        let target_id = match milestone_id {
            Some(id) => format!("milestone:{id}"),
            None => String::from("milestone:new"),
        };
        Self::new(project_id, DraftScopeKindWire::BoardTask, target_id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDraftUpdate {
    pub snapshot: DraftSnapshot,
    pub attachments: Vec<ManagerAttachmentUploadResponse>,
    pub updated_at: i64,
}

#[must_use]
pub const fn chat_draft_scope(role: ChatSurfaceRole) -> DraftScopeKindWire {
    match role {
        ChatSurfaceRole::Manager => DraftScopeKindWire::ManagerChat,
        ChatSurfaceRole::CodingSession => DraftScopeKindWire::CodingChat,
        ChatSurfaceRole::ScratchSession => DraftScopeKindWire::ScratchChat,
    }
}

#[must_use]
pub fn chat_draft_target_id(conversation_id: Option<i64>) -> String {
    match conversation_id {
        Some(id) => id.to_string(),
        None => String::from("new"),
    }
}

#[must_use]
pub fn quotes_to_dtos(quotes: &[String]) -> Vec<ServerDraftQuoteDto> {
    quotes
        .iter()
        .enumerate()
        .filter(|(_, text)| !text.is_empty())
        .map(|(idx, text)| ServerDraftQuoteDto {
            quote_id: format!("q{idx}"),
            label: String::new(),
            text: text.clone(),
        })
        .collect()
}

#[must_use]
pub fn dtos_to_quotes(quotes: &[ServerDraftQuoteDto]) -> Vec<String> {
    quotes
        .iter()
        .filter(|quote| !quote.text.is_empty())
        .map(|quote| quote.text.clone())
        .collect()
}

#[must_use]
pub fn merge_draft_snapshots(
    existing: &DraftSnapshot,
    incoming: &DraftSnapshot,
    prepend_body: bool,
) -> DraftSnapshot {
    let body = match (
        incoming.body.trim().is_empty(),
        existing.body.trim().is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => incoming.body.clone(),
        (true, false) => existing.body.clone(),
        (false, false) => {
            if incoming.body == existing.body {
                existing.body.clone()
            } else if prepend_body {
                format!("{}\n\n{}", incoming.body, existing.body)
            } else {
                format!("{}\n\n{}", existing.body, incoming.body)
            }
        }
    };
    let title = incoming
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .or_else(|| existing.title.as_deref().filter(|t| !t.is_empty()))
        .map(str::to_owned);

    let mut attachment_ids =
        Vec::with_capacity(incoming.attachment_ids.len() + existing.attachment_ids.len());
    let mut seen_att = HashSet::new();
    for id in incoming
        .attachment_ids
        .iter()
        .chain(existing.attachment_ids.iter())
    {
        if !id.is_empty() && seen_att.insert(id.clone()) {
            attachment_ids.push(id.clone());
        }
    }

    let mut quote_texts = Vec::with_capacity(incoming.quotes.len() + existing.quotes.len());
    let mut seen_quotes = HashSet::new();
    for quote in incoming.quotes.iter().chain(existing.quotes.iter()) {
        if !quote.text.is_empty() && seen_quotes.insert(quote.text.clone()) {
            quote_texts.push(quote.text.clone());
        }
    }

    DraftSnapshot {
        body,
        title,
        attachment_ids,
        quotes: quotes_to_dtos(&quote_texts),
    }
    .normalized()
}

pub(super) fn build_put_request(
    target: &DraftSyncTarget,
    snapshot: &DraftSnapshot,
    expected_revision: Option<i64>,
) -> PutServerDraftRequest {
    PutServerDraftRequest {
        scope_kind: target.scope_kind,
        target_id: target.target_id.clone(),
        body: snapshot.body.clone(),
        title: snapshot.title.clone(),
        attachment_ids: snapshot.attachment_ids.clone(),
        quotes: snapshot.quotes.clone(),
        expected_revision,
    }
}

pub(super) fn saved_revision(saved: &PutServerDraftResponse) -> Option<i64> {
    saved
        .revision
        .or_else(|| saved.draft.as_ref().map(|draft| draft.revision))
}
