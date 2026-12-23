// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::access::AccessLinkId;
use crate::board::{AuthorKind, BoardAuthor, MilestoneId, TaskId, TaskTrack};
use crate::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use crate::project::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardEventId(i64);

impl BoardEventId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for BoardEventId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardEventKind {
    TaskCreated,
    TaskUpdated,
    TaskStatusMoved,
    TaskDeleted,
    MilestoneCreated,
    MilestoneUpdated,
    MilestoneDeleted,
    CommentAdded,
    CommentDeleted,
    EvidenceAdded,
    EvidenceDeleted,
    RequestCreated,
    RequestAnswered,
    RequestClosed,
    RequestDeleted,
    DraftAttached,
    DraftDecided,
    DraftDeleted,
    RelationChanged,
    SnippetChanged,
}

impl BoardEventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TaskCreated => "task_created",
            Self::TaskUpdated => "task_updated",
            Self::TaskStatusMoved => "task_status_moved",
            Self::TaskDeleted => "task_deleted",
            Self::MilestoneCreated => "milestone_created",
            Self::MilestoneUpdated => "milestone_updated",
            Self::MilestoneDeleted => "milestone_deleted",
            Self::CommentAdded => "comment_added",
            Self::CommentDeleted => "comment_deleted",
            Self::EvidenceAdded => "evidence_added",
            Self::EvidenceDeleted => "evidence_deleted",
            Self::RequestCreated => "request_created",
            Self::RequestAnswered => "request_answered",
            Self::RequestClosed => "request_closed",
            Self::RequestDeleted => "request_deleted",
            Self::DraftAttached => "draft_attached",
            Self::DraftDecided => "draft_decided",
            Self::DraftDeleted => "draft_deleted",
            Self::RelationChanged => "relation_changed",
            Self::SnippetChanged => "snippet_changed",
        }
    }

    #[must_use]
    pub const fn is_milestone_event(self) -> bool {
        matches!(
            self,
            Self::MilestoneCreated | Self::MilestoneUpdated | Self::MilestoneDeleted
        )
    }
}

impl fmt::Display for BoardEventKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEventKindParseError {
    pub raw: String,
}

impl fmt::Display for BoardEventKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown board event kind: {}", self.raw)
    }
}

impl Error for BoardEventKindParseError {}

impl FromStr for BoardEventKind {
    type Err = BoardEventKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "task_created" => Ok(Self::TaskCreated),
            "task_updated" => Ok(Self::TaskUpdated),
            "task_status_moved" => Ok(Self::TaskStatusMoved),
            "task_deleted" => Ok(Self::TaskDeleted),
            "milestone_created" => Ok(Self::MilestoneCreated),
            "milestone_updated" => Ok(Self::MilestoneUpdated),
            "milestone_deleted" => Ok(Self::MilestoneDeleted),
            "comment_added" => Ok(Self::CommentAdded),
            "comment_deleted" => Ok(Self::CommentDeleted),
            "evidence_added" => Ok(Self::EvidenceAdded),
            "evidence_deleted" => Ok(Self::EvidenceDeleted),
            "request_created" => Ok(Self::RequestCreated),
            "request_answered" => Ok(Self::RequestAnswered),
            "request_closed" => Ok(Self::RequestClosed),
            "request_deleted" => Ok(Self::RequestDeleted),
            "draft_attached" => Ok(Self::DraftAttached),
            "draft_decided" => Ok(Self::DraftDecided),
            "draft_deleted" => Ok(Self::DraftDeleted),
            "relation_changed" => Ok(Self::RelationChanged),
            "snippet_changed" => Ok(Self::SnippetChanged),
            other => Err(BoardEventKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEventActor {
    pub kind: AuthorKind,
    pub label: String,
    pub subject: Option<String>,
    pub link_id: Option<AccessLinkId>,
}

impl BoardEventActor {
    #[must_use]
    pub fn user() -> Self {
        Self {
            kind: AuthorKind::User,
            label: String::from("User"),
            subject: None,
            link_id: None,
        }
    }

    #[must_use]
    pub fn user_with_link(link_id: AccessLinkId) -> Self {
        Self {
            kind: AuthorKind::User,
            label: String::from("User"),
            subject: None,
            link_id: Some(link_id),
        }
    }

    #[must_use]
    pub fn agent(label: impl Into<String>) -> Self {
        Self {
            kind: AuthorKind::Agent,
            label: label.into(),
            subject: None,
            link_id: None,
        }
    }

    #[must_use]
    pub fn from_author(author: &BoardAuthor, subject: Option<String>) -> Self {
        Self {
            kind: author.kind(),
            label: author.label().to_owned(),
            subject,
            link_id: None,
        }
    }

    #[must_use]
    pub const fn with_link(mut self, link_id: Option<AccessLinkId>) -> Self {
        self.link_id = link_id;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEvent {
    pub seq: i64,
    pub project_id: ProjectId,
    pub task_id: Option<TaskId>,
    pub secondary_task_id: Option<TaskId>,
    pub parent_task_id: Option<TaskId>,
    pub previous_parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub track: Option<TaskTrack>,
    pub previous_track: Option<TaskTrack>,
    pub kind: BoardEventKind,
    pub actor_kind: AuthorKind,
    pub actor_label: String,
    pub actor_subject: Option<String>,
    pub actor_link_id: Option<AccessLinkId>,
    pub summary: String,
    pub created_at: i64,
}

impl BoardEvent {
    #[must_use]
    pub const fn matches_task(&self, task_id: TaskId) -> bool {
        let target = task_id.as_i64();
        matches!(self.task_id, Some(id) if id.as_i64() == target)
            || matches!(self.secondary_task_id, Some(id) if id.as_i64() == target)
            || matches!(self.parent_task_id, Some(id) if id.as_i64() == target)
            || matches!(self.previous_parent_task_id, Some(id) if id.as_i64() == target)
    }

    #[must_use]
    pub fn is_authored_by(&self, principal: &McpPrincipal) -> bool {
        self.actor_subject
            .as_deref()
            .and_then(|raw| raw.parse::<McpSubject>().ok())
            .as_ref()
            == Some(&principal.sub)
    }

    #[must_use]
    const fn matches_manual_session(&self) -> bool {
        (self.track.is_none() && self.previous_track.is_none())
            || matches!(self.track, Some(TaskTrack::Manual))
            || matches!(self.previous_track, Some(TaskTrack::Manual))
    }

    #[must_use]
    const fn requires_milestone_read(&self) -> bool {
        self.kind.is_milestone_event() || (self.task_id.is_none() && self.milestone_id.is_some())
    }

    #[must_use]
    fn matches_allowed_tracks(&self, principal: &McpPrincipal) -> bool {
        if self.track.is_none() && self.previous_track.is_none() {
            return true;
        }
        self.track
            .is_some_and(|track| principal.allows_track(track))
            || self
                .previous_track
                .is_some_and(|track| principal.allows_track(track))
    }

    #[must_use]
    pub fn is_relevant_to(
        &self,
        principal: &McpPrincipal,
        filter_task_id: Option<TaskId>,
        exclude_self: bool,
    ) -> bool {
        if self.project_id != principal.project_id {
            return false;
        }
        if exclude_self && self.is_authored_by(principal) {
            return false;
        }
        if self.requires_milestone_read()
            && !principal.has_permission(McpPermission::BoardMilestonesRead)
        {
            return false;
        }
        if let Some(tid) = filter_task_id
            && !self.matches_task(tid)
        {
            return false;
        }
        if let Some(scoped_tid) = principal.scoped_task_id
            && !self.matches_task(scoped_tid)
        {
            return false;
        }
        if !self.matches_allowed_tracks(principal) {
            return false;
        }
        match principal.role {
            McpRole::ProjectManager => true,
            McpRole::ManualSession => self.matches_manual_session(),
            McpRole::OrchestratedAgent => principal.scoped_task_id.is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardChangesStatus {
    Bootstrap,
    UpToDate,
    ChangesAvailable,
    FilteredEmpty,
}

impl BoardChangesStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bootstrap => "bootstrap",
            Self::UpToDate => "up_to_date",
            Self::ChangesAvailable => "changes_available",
            Self::FilteredEmpty => "filtered_empty",
        }
    }
}

impl fmt::Display for BoardChangesStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardChangesStatusParseError {
    pub raw: String,
}

impl fmt::Display for BoardChangesStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown board changes status: {}", self.raw)
    }
}

impl Error for BoardChangesStatusParseError {}

impl FromStr for BoardChangesStatus {
    type Err = BoardChangesStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "bootstrap" => Ok(Self::Bootstrap),
            "up_to_date" => Ok(Self::UpToDate),
            "changes_available" => Ok(Self::ChangesAvailable),
            "filtered_empty" => Ok(Self::FilteredEmpty),
            other => Err(BoardChangesStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardChangesPage {
    pub status: BoardChangesStatus,
    pub from_cursor: Option<i64>,
    pub next_cursor: i64,
    pub latest_cursor: i64,
    pub returned_count: usize,
    pub has_more: bool,
    pub remaining_count: usize,
    pub filtered_out_count: usize,
    pub summary: String,
    pub events: Vec<BoardEvent>,
}

#[must_use]
pub fn format_board_notification_items_markdown(events: &[BoardEvent]) -> String {
    let mut out = String::new();
    for (index, event) in events.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str("- [#");
        out.push_str(&event.seq.to_string());
        out.push_str("] ");
        out.push_str(&event.summary);
        if !event.actor_label.is_empty() {
            out.push_str(" (by ");
            out.push_str(&event.actor_label);
            out.push(')');
        }
    }
    out
}

#[must_use]
pub fn format_board_notification_markdown(events: &[BoardEvent], next_cursor: i64) -> String {
    if events.is_empty() {
        return String::new();
    }
    let noun = if events.len() == 1 {
        "change"
    } else {
        "changes"
    };
    let items = format_board_notification_items_markdown(events);
    format!(
        "### Board update ({} {noun}, cursor #{next_cursor})\n{items}",
        events.len()
    )
}

#[cfg(test)]
mod tests;
