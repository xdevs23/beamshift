// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::{AuthorKind, MilestoneId, TaskId, TaskTrack};
use beamshift_core::board_event::{
    BoardChangesPage, BoardChangesStatus, BoardEvent, BoardEventKind,
    format_board_notification_markdown,
};
use beamshift_guest_wire::{
    BoardActorKindWire, BoardChangesStatusWire, BoardEventKindWire, BoardNotificationBatch,
    BoardNotificationEvent, BoardTrackWire,
};

#[must_use]
pub(crate) const fn changes_status_to_wire(status: BoardChangesStatus) -> BoardChangesStatusWire {
    match status {
        BoardChangesStatus::Bootstrap => BoardChangesStatusWire::Bootstrap,
        BoardChangesStatus::UpToDate => BoardChangesStatusWire::UpToDate,
        BoardChangesStatus::ChangesAvailable => BoardChangesStatusWire::ChangesAvailable,
        BoardChangesStatus::FilteredEmpty => BoardChangesStatusWire::FilteredEmpty,
    }
}

#[must_use]
const fn event_kind_to_wire(kind: BoardEventKind) -> BoardEventKindWire {
    match kind {
        BoardEventKind::TaskCreated => BoardEventKindWire::TaskCreated,
        BoardEventKind::TaskUpdated => BoardEventKindWire::TaskUpdated,
        BoardEventKind::TaskStatusMoved => BoardEventKindWire::TaskStatusMoved,
        BoardEventKind::TaskDeleted => BoardEventKindWire::TaskDeleted,
        BoardEventKind::MilestoneCreated => BoardEventKindWire::MilestoneCreated,
        BoardEventKind::MilestoneUpdated => BoardEventKindWire::MilestoneUpdated,
        BoardEventKind::MilestoneDeleted => BoardEventKindWire::MilestoneDeleted,
        BoardEventKind::CommentAdded => BoardEventKindWire::CommentAdded,
        BoardEventKind::CommentDeleted => BoardEventKindWire::CommentDeleted,
        BoardEventKind::EvidenceAdded => BoardEventKindWire::EvidenceAdded,
        BoardEventKind::EvidenceDeleted => BoardEventKindWire::EvidenceDeleted,
        BoardEventKind::RequestCreated => BoardEventKindWire::RequestCreated,
        BoardEventKind::RequestAnswered => BoardEventKindWire::RequestAnswered,
        BoardEventKind::RequestClosed => BoardEventKindWire::RequestClosed,
        BoardEventKind::RequestDeleted => BoardEventKindWire::RequestDeleted,
        BoardEventKind::DraftAttached => BoardEventKindWire::DraftAttached,
        BoardEventKind::DraftDecided => BoardEventKindWire::DraftDecided,
        BoardEventKind::DraftDeleted => BoardEventKindWire::DraftDeleted,
        BoardEventKind::RelationChanged => BoardEventKindWire::RelationChanged,
        BoardEventKind::SnippetChanged => BoardEventKindWire::SnippetChanged,
    }
}

#[must_use]
const fn actor_kind_to_wire(kind: AuthorKind) -> BoardActorKindWire {
    match kind {
        AuthorKind::User => BoardActorKindWire::User,
        AuthorKind::Agent => BoardActorKindWire::Agent,
    }
}

#[must_use]
const fn track_to_wire(track: TaskTrack) -> BoardTrackWire {
    match track {
        TaskTrack::Manual => BoardTrackWire::Manual,
        TaskTrack::Orchestrated => BoardTrackWire::Orchestrated,
    }
}

#[must_use]
pub(crate) fn board_event_to_wire(event: &BoardEvent) -> BoardNotificationEvent {
    BoardNotificationEvent {
        seq: event.seq,
        task_id: event.task_id.map(TaskId::as_i64),
        parent_task_id: event.parent_task_id.map(TaskId::as_i64),
        milestone_id: event.milestone_id.map(MilestoneId::as_i64),
        track: event.track.map(track_to_wire),
        kind: event_kind_to_wire(event.kind),
        actor_kind: actor_kind_to_wire(event.actor_kind),
        actor_label: event.actor_label.clone(),
        summary: event.summary.clone(),
        created_at: event.created_at,
    }
}

#[must_use]
pub(crate) fn page_to_notification_batch(page: BoardChangesPage) -> BoardNotificationBatch {
    let formatted_markdown = format_board_notification_markdown(&page.events, page.next_cursor);
    let events = page.events.iter().map(board_event_to_wire).collect();
    BoardNotificationBatch {
        status: changes_status_to_wire(page.status),
        from_cursor: page.from_cursor,
        next_cursor: page.next_cursor,
        latest_cursor: page.latest_cursor,
        has_more: page.has_more,
        events,
        formatted_markdown,
        summary: page.summary,
    }
}
