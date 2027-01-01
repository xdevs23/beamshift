// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, VecDeque};

use crate::board::{
    FieldPatch, MilestoneDependencyId, MilestoneId, NewMilestoneDependency, NewTask,
    NewTaskRelation, SnippetWriteGuard, Task, TaskCreator, TaskCreatorConversation, TaskId,
    TaskPatch, TaskRelation, TaskRelationId, TaskRelationKind, TaskStatus, TaskTrack, TaskType,
    TaskWriteGuard, derive_effective_status, is_paused_by_parent,
};
use crate::board_comment::TaskCommentId;
use crate::board_draft::{BoardDraft, DraftId, DraftStatus};
use crate::board_event::BoardEventActor;
use crate::board_request::{TaskRequest, TaskRequestId, TaskRequestStatus};

use super::entry::BoardFact;
use super::error::{BoardLinkError, BoardRuleError, BoardTransitionError, TaskWriteRefusal};
use super::fold::BoardFold;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedNewTask {
    pub milestone_id: Option<MilestoneId>,
    pub stored_status: Option<TaskStatus>,
    pub effective_status: TaskStatus,
    pub paused_by_parent: bool,
    pub track: TaskTrack,
    pub task_type: TaskType,
}

#[derive(Clone, Copy)]
enum InheritedMilestone {
    Unchanged,
    FromParent(Option<MilestoneId>),
}

struct ParentResolution {
    next_parent: Option<TaskId>,
    parent_stored_status: Option<TaskStatus>,
    parent_track: Option<TaskTrack>,
    milestone_hint: InheritedMilestone,
}

struct StatusResolution {
    effective: TaskStatus,
    stored: Option<TaskStatus>,
    paused_by_parent: bool,
    write_fact: bool,
}

#[derive(Clone, Copy)]
struct TrackResolution {
    track: TaskTrack,
    write_fact: bool,
}

#[derive(Clone, Copy)]
enum SubtaskTargetStored {
    Inherit,
    Explicit(TaskStatus),
}

impl SubtaskTargetStored {
    const fn from_target(target: TaskStatus) -> Option<Self> {
        match target {
            TaskStatus::Recorded => None,
            TaskStatus::Ready => Some(Self::Inherit),
            TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Done => {
                Some(Self::Explicit(target))
            }
        }
    }

    const fn into_option(self) -> Option<TaskStatus> {
        match self {
            Self::Inherit => None,
            Self::Explicit(status) => Some(status),
        }
    }
}

pub fn validate_new_task(
    fold: &BoardFold,
    input: &NewTask,
    guard: Option<&TaskWriteGuard>,
) -> Result<ResolvedNewTask, BoardRuleError> {
    if &input.project_id != fold.project_id() {
        return Err(BoardRuleError::ProjectMismatch {
            expected: fold.project_id().clone(),
            actual: input.project_id.clone(),
        });
    }
    if let Some(active_guard) = guard
        && input.project_id != active_guard.project_id
    {
        return Err(BoardRuleError::ProjectMismatch {
            expected: active_guard.project_id.clone(),
            actual: input.project_id.clone(),
        });
    }

    let task_type = input.task_type.unwrap_or(TaskType::Todo);
    let (parent_milestone, stored_status, effective_status, paused_by_parent, track) =
        if let Some(parent_id) = input.parent_task_id {
            let parent = fetch_parent_candidate(fold, parent_id)?;
            if let Some(active_guard) = guard
                && !active_guard.allowed_tracks.contains(&parent.track)
            {
                return Err(TaskWriteRefusal::CreateTrackNotAllowed {
                    track: parent.track,
                }
                .into());
            }
            if let Some(requested) = input.track
                && requested != parent.track
            {
                return Err(BoardTransitionError::SubtaskTrackInherited {
                    task_id: None,
                    parent_task_id: parent_id,
                    parent_track: parent.track,
                }
                .into());
            }
            let parent_stored = parent.stored_status.unwrap_or(TaskStatus::Recorded);
            if matches!(parent_stored, TaskStatus::InReview | TaskStatus::Done) {
                return Err(BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
                    parent_task_id: parent_id,
                    parent_status: parent_stored,
                }
                .into());
            }
            match input.status {
                None | Some(TaskStatus::Recorded | TaskStatus::Ready) => {}
                Some(status) => {
                    return Err(
                        BoardTransitionError::SubtaskInitialStatusNotAllowed { status }.into(),
                    );
                }
            }
            (
                parent.milestone_id,
                None,
                derive_effective_status(None, Some(parent_stored)),
                is_paused_by_parent(None, Some(parent_stored)),
                parent.track,
            )
        } else {
            let track = input.track.unwrap_or(TaskTrack::Manual);
            if let Some(active_guard) = guard
                && (!active_guard.allowed_tracks.contains(&track)
                    || (track == TaskTrack::Orchestrated && !active_guard.allow_track_change))
            {
                return Err(TaskWriteRefusal::CreateTrackNotAllowed { track }.into());
            }
            let concrete = input.status.unwrap_or(TaskStatus::Recorded);
            (
                None,
                Some(concrete),
                derive_effective_status(Some(concrete), None),
                is_paused_by_parent(Some(concrete), None),
                track,
            )
        };

    let milestone_id = match input.milestone_id {
        Some(mid) => {
            if !fold.is_milestone_visible(mid) {
                return Err(BoardRuleError::MilestoneNotFound { id: mid });
            }
            Some(mid)
        }
        None => parent_milestone,
    };

    Ok(ResolvedNewTask {
        milestone_id,
        stored_status,
        effective_status,
        paused_by_parent,
        track,
        task_type,
    })
}

pub fn plan_create_task(
    fold: &BoardFold,
    task_id: TaskId,
    input: &NewTask,
    guard: Option<&TaskWriteGuard>,
    actor: &BoardEventActor,
    creator_conversation: Option<TaskCreatorConversation>,
) -> Result<Vec<BoardFact>, BoardRuleError> {
    let resolved = validate_new_task(fold, input, guard)?;
    let creator = TaskCreator::from_actor(actor, creator_conversation);
    let mut facts = vec![
        BoardFact::TaskTitle {
            task_id,
            title: input.title.clone(),
        },
        BoardFact::TaskDescription {
            task_id,
            description: input.description.clone(),
        },
        BoardFact::TaskStoredStatus {
            task_id,
            status: resolved.stored_status,
        },
        BoardFact::TaskTrack {
            task_id,
            track: resolved.track,
        },
        BoardFact::TaskType {
            task_id,
            task_type: resolved.task_type,
        },
        BoardFact::TaskCreator { task_id, creator },
    ];
    if let Some(parent_task_id) = input.parent_task_id {
        facts.push(BoardFact::TaskParent {
            task_id,
            parent_task_id: Some(parent_task_id),
        });
    }
    if let Some(milestone_id) = resolved.milestone_id {
        facts.push(BoardFact::TaskMilestone {
            task_id,
            milestone_id: Some(milestone_id),
        });
    }
    if let Some(actor_link_id) = actor.link_id {
        facts.push(BoardFact::TaskActorLink {
            task_id,
            actor_link_id: Some(actor_link_id),
        });
    }
    Ok(facts)
}

pub fn plan_update_task(
    fold: &BoardFold,
    id: TaskId,
    patch: &TaskPatch,
    guard: Option<&TaskWriteGuard>,
) -> Result<Vec<BoardFact>, BoardRuleError> {
    let existing = fold
        .visible_task(id)
        .ok_or(BoardRuleError::TaskNotFound { id })?;
    let changes_status_or_parent =
        patch.status.is_some() || !matches!(patch.parent_task_id, FieldPatch::Unchanged);
    let recorded_reparent =
        guard.is_some_and(|active| is_unstarted_recorded_reparent(&existing, patch, active));
    if let Some(active_guard) = guard {
        if recorded_reparent {
            enforce_task_write_guard_scope(&existing, active_guard)?;
        } else {
            validate_task_write_guard_access(&existing, active_guard, patch.status)?;
        }
    }

    let parent_resolution = resolve_parent_patch(fold, &existing, patch)?;
    if let Some(active_guard) = guard {
        enforce_task_write_guard_parent(&existing, &parent_resolution, patch.status, active_guard)?;
    }
    let track_resolution = resolve_track_transition(&existing, patch, &parent_resolution)?;
    if let Some(active_guard) = guard {
        enforce_task_write_guard_track(&existing, track_resolution.track, active_guard)?;
    }
    let inherited_milestone = matches!(
        parent_resolution.milestone_hint,
        InheritedMilestone::FromParent(_)
    );
    let next_milestone =
        resolve_milestone_patch(fold, &existing, patch, parent_resolution.milestone_hint)?;
    let status_resolution = resolve_status_transition(
        fold,
        &existing,
        patch,
        parent_resolution.next_parent,
        parent_resolution.parent_stored_status,
    )?;
    if let Some(active_guard) = guard
        && changes_status_or_parent
        && !(recorded_reparent
            && status_resolution.effective == TaskStatus::Recorded
            && !status_resolution.paused_by_parent)
    {
        enforce_task_write_guard_target(
            &existing,
            parent_resolution.next_parent.is_some(),
            active_guard,
            status_resolution.effective,
        )?;
    }

    Ok(build_update_task_facts(
        fold,
        &existing,
        patch,
        &ResolvedTaskUpdate {
            next_parent: parent_resolution.next_parent,
            next_milestone,
            inherited_milestone,
            status: status_resolution,
            track: track_resolution,
        },
    ))
}

struct ResolvedTaskUpdate {
    next_parent: Option<TaskId>,
    next_milestone: Option<MilestoneId>,
    inherited_milestone: bool,
    status: StatusResolution,
    track: TrackResolution,
}

fn build_update_task_facts(
    fold: &BoardFold,
    existing: &Task,
    patch: &TaskPatch,
    resolved: &ResolvedTaskUpdate,
) -> Vec<BoardFact> {
    let id = existing.id;
    let mut facts = Vec::new();
    if !matches!(patch.parent_task_id, FieldPatch::Unchanged) {
        facts.push(BoardFact::TaskParent {
            task_id: id,
            parent_task_id: resolved.next_parent,
        });
    }
    if !matches!(patch.milestone_id, FieldPatch::Unchanged) || resolved.inherited_milestone {
        facts.push(BoardFact::TaskMilestone {
            task_id: id,
            milestone_id: resolved.next_milestone,
        });
    }
    if let Some(title) = &patch.title {
        facts.push(BoardFact::TaskTitle {
            task_id: id,
            title: title.clone(),
        });
    }
    if let Some(description) = &patch.description {
        facts.push(BoardFact::TaskDescription {
            task_id: id,
            description: description.clone(),
        });
    }
    if resolved.status.write_fact {
        facts.push(BoardFact::TaskStoredStatus {
            task_id: id,
            status: resolved.status.stored,
        });
    }
    if resolved.track.write_fact {
        facts.push(BoardFact::TaskTrack {
            task_id: id,
            track: resolved.track.track,
        });
    }
    if let Some(task_type) = patch.task_type {
        facts.push(BoardFact::TaskType {
            task_id: id,
            task_type,
        });
    }

    if resolved.next_parent.is_none() {
        let sync_milestone = resolved.next_milestone != existing.milestone_id;
        let sync_track = resolved.track.track != existing.track;
        if sync_milestone || sync_track {
            for child in fold.visible_subtasks(id) {
                if sync_milestone {
                    facts.push(BoardFact::TaskMilestone {
                        task_id: child.id,
                        milestone_id: resolved.next_milestone,
                    });
                }
                if sync_track {
                    facts.push(BoardFact::TaskTrack {
                        task_id: child.id,
                        track: resolved.track.track,
                    });
                }
            }
        }
    }

    facts
}

pub fn validate_task_writable(
    fold: &BoardFold,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<Task, BoardRuleError> {
    let task = fold
        .visible_task(task_id)
        .ok_or(BoardRuleError::TaskNotFound { id: task_id })?;
    if let Some(active_guard) = guard {
        validate_task_write_guard_access(&task, active_guard, None)?;
    }
    Ok(task)
}

pub fn validate_task_write_guard_access(
    task: &Task,
    guard: &TaskWriteGuard,
    target_status: Option<TaskStatus>,
) -> Result<(), BoardRuleError> {
    enforce_task_write_guard_scope(task, guard)?;
    if !guard
        .status_guard
        .allows_access(task.is_subtask(), task.status)
    {
        return Err(match target_status {
            Some(to) => TaskWriteRefusal::StatusTransitionNotAllowed {
                id: task.id,
                from: task.status,
                to,
            },
            None => TaskWriteRefusal::StatusNotAllowed {
                id: task.id,
                status: task.status,
            },
        }
        .into());
    }
    Ok(())
}

pub fn validate_snippet_write(
    fold: &BoardFold,
    task_id: TaskId,
    guard: Option<&SnippetWriteGuard>,
) -> Result<Task, BoardRuleError> {
    match guard {
        Some(active_guard) => {
            let task = fold
                .visible_task(task_id)
                .ok_or(BoardRuleError::TaskNotFound { id: task_id })?;
            if task.project_id != active_guard.write.project_id
                || !is_task_in_snippet_scope(fold, &task, active_guard)
            {
                return Err(BoardRuleError::TaskNotFound { id: task_id });
            }
            validate_task_write_guard_access(&task, &active_guard.write, None)?;
            Ok(task)
        }
        None => validate_task_writable(fold, task_id, None),
    }
}

pub fn validate_comment_write(
    fold: &BoardFold,
    task_id: TaskId,
    parent_comment_id: Option<TaskCommentId>,
    guard: Option<&TaskWriteGuard>,
) -> Result<Task, BoardRuleError> {
    let task = validate_task_writable(fold, task_id, guard)?;
    if let Some(parent_id) = parent_comment_id {
        let valid_parent = fold
            .visible_comment(parent_id)
            .is_some_and(|comment| comment.task_id == task_id);
        if !valid_parent {
            return Err(BoardRuleError::ParentCommentNotFound { id: parent_id });
        }
    }
    Ok(task)
}

pub fn validate_draft_write_guarded(
    fold: &BoardFold,
    task_id: TaskId,
    guard: &TaskWriteGuard,
) -> Result<Task, BoardRuleError> {
    let task = validate_task_writable(fold, task_id, Some(guard))?;
    if task.status == TaskStatus::Done || task.stored_status == Some(TaskStatus::Done) {
        return Err(TaskWriteRefusal::StatusNotAllowed {
            id: task.id,
            status: TaskStatus::Done,
        }
        .into());
    }
    Ok(task)
}

pub fn validate_draft_decision(
    fold: &BoardFold,
    draft_id: DraftId,
) -> Result<BoardDraft, BoardRuleError> {
    let draft = fold
        .visible_draft(draft_id)
        .ok_or(BoardRuleError::DraftNotFound { id: draft_id })?;
    if draft.status == DraftStatus::Superseded {
        return Err(BoardRuleError::DraftSuperseded {
            id: draft_id,
            superseded_by: draft.superseded_by,
        });
    }
    Ok(draft)
}

pub fn validate_request_resolution(
    fold: &BoardFold,
    request_id: TaskRequestId,
) -> Result<TaskRequest, BoardRuleError> {
    let request = fold
        .visible_request(request_id)
        .ok_or(BoardRuleError::TaskRequestNotFound { id: request_id })?;
    if request.status != TaskRequestStatus::Open {
        return Err(BoardRuleError::TaskRequestAlreadyResolved { id: request_id });
    }
    Ok(request)
}

#[must_use]
pub fn find_task_dependency_path(
    fold: &BoardFold,
    dependent: TaskId,
    prerequisite: TaskId,
) -> Option<Vec<TaskId>> {
    let mut adjacency: BTreeMap<TaskId, Vec<TaskId>> = BTreeMap::new();
    for rel in fold.visible_task_relations() {
        if rel.kind == TaskRelationKind::DependsOn {
            adjacency
                .entry(rel.from_task_id)
                .or_default()
                .push(rel.to_task_id);
        }
    }
    for neighbors in adjacency.values_mut() {
        neighbors.sort();
        neighbors.dedup();
    }
    find_existing_path(prerequisite, dependent, |node| {
        adjacency.get(&node).map_or(&[][..], Vec::as_slice)
    })
}

pub fn plan_create_task_relation(
    fold: &BoardFold,
    relation_id: TaskRelationId,
    input: &NewTaskRelation,
    guard: Option<&TaskWriteGuard>,
) -> Result<Vec<BoardFact>, BoardRuleError> {
    if &input.project_id != fold.project_id() {
        return Err(BoardRuleError::ProjectMismatch {
            expected: fold.project_id().clone(),
            actual: input.project_id.clone(),
        });
    }
    if let Some(active_guard) = guard
        && input.project_id != active_guard.project_id
    {
        return Err(BoardRuleError::ProjectMismatch {
            expected: active_guard.project_id.clone(),
            actual: input.project_id.clone(),
        });
    }
    if input.from_task_id == input.to_task_id {
        return Err(BoardLinkError::TaskRelationToSelf {
            id: input.from_task_id,
        }
        .into());
    }
    let raw_from = validate_task_writable(fold, input.from_task_id, guard)?;
    let raw_to = validate_task_writable(fold, input.to_task_id, guard)?;
    let (from_task_id, to_task_id) = if input.kind.is_symmetric() && raw_from.id > raw_to.id {
        (raw_to.id, raw_from.id)
    } else {
        (raw_from.id, raw_to.id)
    };

    if input.kind == TaskRelationKind::DependsOn
        && let Some(existing_path) = find_task_dependency_path(fold, from_task_id, to_task_id)
    {
        return Err(BoardLinkError::TaskRelationCycle {
            from_task_id,
            to_task_id,
            existing_path,
        }
        .into());
    }

    let duplicate = fold.visible_task_relations().into_iter().any(|rel| {
        rel.from_task_id == from_task_id && rel.to_task_id == to_task_id && rel.kind == input.kind
    });
    if duplicate {
        return Err(BoardLinkError::TaskRelationExists {
            from_task_id: input.from_task_id,
            to_task_id: input.to_task_id,
            kind: input.kind,
        }
        .into());
    }

    Ok(vec![
        BoardFact::TaskRelationFrom {
            relation_id,
            from_task_id,
        },
        BoardFact::TaskRelationTo {
            relation_id,
            to_task_id,
        },
        BoardFact::TaskRelationKind {
            relation_id,
            kind: input.kind,
        },
    ])
}

pub fn plan_delete_task_relation(
    fold: &BoardFold,
    relation_id: TaskRelationId,
    guard: Option<&TaskWriteGuard>,
) -> Result<Option<(TaskRelation, Vec<BoardFact>)>, BoardRuleError> {
    let Some(rel) = fold.visible_task_relation(relation_id) else {
        return Ok(None);
    };
    if let Some(active_guard) = guard
        && rel.project_id != active_guard.project_id
    {
        return Ok(None);
    }
    ensure_task_writable(fold, rel.from_task_id, guard)?;
    ensure_task_writable(fold, rel.to_task_id, guard)?;
    Ok(Some((
        rel,
        vec![BoardFact::TaskRelationDeleted {
            relation_id,
            deleted: true,
        }],
    )))
}

fn ensure_task_writable(
    fold: &BoardFold,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<(), BoardRuleError> {
    validate_task_writable(fold, task_id, guard).map(|_| ())
}

#[must_use]
pub fn find_milestone_dependency_path(
    fold: &BoardFold,
    dependent: MilestoneId,
    prerequisite: MilestoneId,
) -> Option<Vec<MilestoneId>> {
    let mut adjacency: BTreeMap<MilestoneId, Vec<MilestoneId>> = BTreeMap::new();
    for dep in fold.visible_milestone_dependencies() {
        adjacency
            .entry(dep.milestone_id)
            .or_default()
            .push(dep.depends_on_milestone_id);
    }
    for neighbors in adjacency.values_mut() {
        neighbors.sort();
        neighbors.dedup();
    }
    find_existing_path(prerequisite, dependent, |node| {
        adjacency.get(&node).map_or(&[][..], Vec::as_slice)
    })
}

pub fn plan_create_milestone_dependency(
    fold: &BoardFold,
    dependency_id: MilestoneDependencyId,
    input: &NewMilestoneDependency,
) -> Result<Vec<BoardFact>, BoardRuleError> {
    if &input.project_id != fold.project_id() {
        return Err(BoardRuleError::ProjectMismatch {
            expected: fold.project_id().clone(),
            actual: input.project_id.clone(),
        });
    }
    if input.milestone_id == input.depends_on_milestone_id {
        return Err(BoardLinkError::MilestoneDependencyOnSelf {
            id: input.milestone_id,
        }
        .into());
    }
    if !fold.is_milestone_visible(input.milestone_id) {
        return Err(BoardRuleError::MilestoneNotFound {
            id: input.milestone_id,
        });
    }
    if !fold.is_milestone_visible(input.depends_on_milestone_id) {
        return Err(BoardRuleError::MilestoneNotFound {
            id: input.depends_on_milestone_id,
        });
    }
    if let Some(existing_path) =
        find_milestone_dependency_path(fold, input.milestone_id, input.depends_on_milestone_id)
    {
        return Err(BoardLinkError::MilestoneDependencyCycle {
            milestone_id: input.milestone_id,
            depends_on_milestone_id: input.depends_on_milestone_id,
            existing_path,
        }
        .into());
    }
    let duplicate = fold
        .visible_milestone_dependencies()
        .into_iter()
        .any(|dep| {
            dep.milestone_id == input.milestone_id
                && dep.depends_on_milestone_id == input.depends_on_milestone_id
        });
    if duplicate {
        return Err(BoardLinkError::MilestoneDependencyExists {
            milestone_id: input.milestone_id,
            depends_on_milestone_id: input.depends_on_milestone_id,
        }
        .into());
    }
    Ok(vec![
        BoardFact::MilestoneDependencyMilestone {
            dependency_id,
            milestone_id: input.milestone_id,
        },
        BoardFact::MilestoneDependencyTarget {
            dependency_id,
            depends_on_milestone_id: input.depends_on_milestone_id,
        },
    ])
}

fn fetch_parent_candidate(fold: &BoardFold, parent_id: TaskId) -> Result<Task, BoardRuleError> {
    let parent = fold
        .visible_task(parent_id)
        .ok_or(BoardRuleError::ParentTaskNotFound { id: parent_id })?;
    if parent.parent_task_id.is_some() {
        return Err(BoardRuleError::CannotNestUnderSubtask { parent_id });
    }
    Ok(parent)
}

fn resolve_parent_patch(
    fold: &BoardFold,
    existing: &Task,
    patch: &TaskPatch,
) -> Result<ParentResolution, BoardRuleError> {
    match patch.parent_task_id {
        FieldPatch::Unchanged => {
            let parent = existing
                .parent_task_id
                .map(|parent_id| {
                    fold.visible_task(parent_id)
                        .ok_or(BoardRuleError::ParentTaskNotFound { id: parent_id })
                })
                .transpose()?;
            Ok(ParentResolution {
                next_parent: existing.parent_task_id,
                parent_stored_status: parent
                    .as_ref()
                    .map(|item| item.stored_status.unwrap_or(TaskStatus::Recorded)),
                parent_track: parent.as_ref().map(|item| item.track),
                milestone_hint: InheritedMilestone::Unchanged,
            })
        }
        FieldPatch::Clear => Ok(ParentResolution {
            next_parent: None,
            parent_stored_status: None,
            parent_track: None,
            milestone_hint: InheritedMilestone::Unchanged,
        }),
        FieldPatch::Set(new_parent) => {
            if new_parent == existing.id {
                return Err(BoardRuleError::CannotNestSelf { id: existing.id });
            }
            let parent = fetch_parent_candidate(fold, new_parent)?;
            if !fold.visible_subtasks(existing.id).is_empty() {
                return Err(BoardRuleError::CannotNestTaskWithChildren { id: existing.id });
            }
            Ok(ParentResolution {
                next_parent: Some(new_parent),
                parent_stored_status: Some(parent.stored_status.unwrap_or(TaskStatus::Recorded)),
                parent_track: Some(parent.track),
                milestone_hint: InheritedMilestone::FromParent(parent.milestone_id),
            })
        }
    }
}

fn resolve_track_transition(
    existing: &Task,
    patch: &TaskPatch,
    parent_resolution: &ParentResolution,
) -> Result<TrackResolution, BoardRuleError> {
    if let Some(parent_id) = parent_resolution.next_parent {
        let parent_track = parent_resolution
            .parent_track
            .ok_or(BoardRuleError::ParentTaskNotFound { id: parent_id })?;
        if let Some(requested) = patch.track
            && requested != parent_track
        {
            return Err(BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(existing.id),
                parent_task_id: parent_id,
                parent_track,
            }
            .into());
        }
        return Ok(TrackResolution {
            track: parent_track,
            write_fact: parent_track != existing.track
                || existing.parent_task_id != Some(parent_id),
        });
    }
    match patch.track {
        Some(track) => Ok(TrackResolution {
            track,
            write_fact: true,
        }),
        None => Ok(TrackResolution {
            track: existing.track,
            write_fact: existing.parent_task_id.is_some(),
        }),
    }
}

fn resolve_milestone_patch(
    fold: &BoardFold,
    existing: &Task,
    patch: &TaskPatch,
    parent_milestone_hint: InheritedMilestone,
) -> Result<Option<MilestoneId>, BoardRuleError> {
    match patch.milestone_id {
        FieldPatch::Set(mid) => {
            if !fold.is_milestone_visible(mid) {
                return Err(BoardRuleError::MilestoneNotFound { id: mid });
            }
            Ok(Some(mid))
        }
        FieldPatch::Clear => Ok(None),
        FieldPatch::Unchanged => Ok(match parent_milestone_hint {
            InheritedMilestone::FromParent(mid) => mid,
            InheritedMilestone::Unchanged => existing.milestone_id,
        }),
    }
}

fn resolve_status_transition(
    fold: &BoardFold,
    existing: &Task,
    patch: &TaskPatch,
    next_parent: Option<TaskId>,
    parent_status: Option<TaskStatus>,
) -> Result<StatusResolution, BoardRuleError> {
    match (existing.parent_task_id, next_parent) {
        (Some(_), None) => Ok(resolve_promote_status(existing, patch.status)),
        (None, None) => resolve_top_level_status_transition(fold, existing, patch.status),
        (Some(parent_id), Some(target_parent)) if parent_id == target_parent => {
            resolve_subtask_status_transition(existing, parent_id, parent_status, patch.status)
        }
        (_, Some(target_parent)) => {
            resolve_reparent_status_transition(existing, target_parent, parent_status, patch.status)
        }
    }
}

const fn resolve_promote_status(
    existing: &Task,
    requested: Option<TaskStatus>,
) -> StatusResolution {
    match requested {
        Some(target) => StatusResolution {
            effective: target,
            stored: Some(target),
            paused_by_parent: false,
            write_fact: true,
        },
        None => StatusResolution {
            effective: derive_effective_status(existing.stored_status, None),
            stored: existing.stored_status,
            paused_by_parent: false,
            write_fact: false,
        },
    }
}

fn resolve_top_level_status_transition(
    fold: &BoardFold,
    existing: &Task,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, BoardRuleError> {
    let Some(target) = requested else {
        return Ok(StatusResolution {
            effective: existing.status,
            stored: existing.stored_status,
            paused_by_parent: false,
            write_fact: false,
        });
    };
    if target == TaskStatus::Ready {
        let active_count = count_active_subtasks(fold, existing.id);
        if active_count > 0 {
            return Err(
                BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
                    task_id: existing.id,
                    active_count,
                }
                .into(),
            );
        }
    } else if matches!(target, TaskStatus::InReview | TaskStatus::Done) {
        let incomplete_count = count_incomplete_subtasks(fold, existing.id);
        if incomplete_count > 0 {
            return Err(
                BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                    task_id: existing.id,
                    target_status: target,
                    incomplete_count,
                }
                .into(),
            );
        }
    }
    Ok(StatusResolution {
        effective: target,
        stored: Some(target),
        paused_by_parent: false,
        write_fact: true,
    })
}

fn resolve_subtask_status_transition(
    existing: &Task,
    parent_id: TaskId,
    parent_stored_status: Option<TaskStatus>,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, BoardRuleError> {
    let Some(target) = requested else {
        return Ok(StatusResolution {
            effective: existing.status,
            stored: existing.stored_status,
            paused_by_parent: existing.paused_by_parent,
            write_fact: false,
        });
    };
    let Some(target_stored) = SubtaskTargetStored::from_target(target) else {
        return Err(BoardTransitionError::SubtaskCannotSetRecorded {
            task_id: existing.id,
        }
        .into());
    };
    let p_stored =
        parent_stored_status.ok_or(BoardRuleError::ParentTaskNotFound { id: parent_id })?;
    if !matches!(p_stored, TaskStatus::Ready | TaskStatus::InProgress) {
        return Err(BoardTransitionError::SubtaskMoveRequiresParentInProgress {
            task_id: existing.id,
            parent_task_id: parent_id,
            parent_status: p_stored,
        }
        .into());
    }
    let next_stored = target_stored.into_option();
    Ok(StatusResolution {
        effective: derive_effective_status(next_stored, Some(p_stored)),
        stored: next_stored,
        paused_by_parent: is_paused_by_parent(next_stored, Some(p_stored)),
        write_fact: true,
    })
}

fn resolve_reparent_status_transition(
    existing: &Task,
    target_parent: TaskId,
    parent_stored_status: Option<TaskStatus>,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, BoardRuleError> {
    let p_stored =
        parent_stored_status.ok_or(BoardRuleError::ParentTaskNotFound { id: target_parent })?;
    if matches!(p_stored, TaskStatus::InReview | TaskStatus::Done) {
        return Err(BoardTransitionError::CannotNestIntoParentStatus {
            task_id: existing.id,
            parent_task_id: target_parent,
            parent_status: p_stored,
        }
        .into());
    }
    if let Some(target) = requested {
        if target == TaskStatus::Recorded {
            return Err(BoardTransitionError::SubtaskCannotSetRecorded {
                task_id: existing.id,
            }
            .into());
        }
        if !matches!(p_stored, TaskStatus::Ready | TaskStatus::InProgress) {
            return Err(BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                task_id: existing.id,
                parent_task_id: target_parent,
                parent_status: p_stored,
            }
            .into());
        }
    }
    let candidate = requested
        .or(existing.stored_status)
        .unwrap_or(existing.status);
    let next_stored = match candidate {
        TaskStatus::Recorded | TaskStatus::Ready => None,
        TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Done => Some(candidate),
    };
    Ok(StatusResolution {
        effective: derive_effective_status(next_stored, Some(p_stored)),
        stored: next_stored,
        paused_by_parent: is_paused_by_parent(next_stored, Some(p_stored)),
        write_fact: true,
    })
}

fn count_active_subtasks(fold: &BoardFold, parent_id: TaskId) -> usize {
    fold.visible_subtasks(parent_id)
        .into_iter()
        .filter(|child| child.stored_status.is_some())
        .count()
}

fn count_incomplete_subtasks(fold: &BoardFold, parent_id: TaskId) -> usize {
    fold.visible_subtasks(parent_id)
        .into_iter()
        .filter(|child| child.stored_status != Some(TaskStatus::Done))
        .count()
}

const fn is_unstarted_recorded_reparent(
    existing: &Task,
    patch: &TaskPatch,
    guard: &TaskWriteGuard,
) -> bool {
    patch.status.is_none()
        && !matches!(patch.parent_task_id, FieldPatch::Unchanged)
        && matches!(existing.status, TaskStatus::Recorded)
        && !existing.paused_by_parent
        && guard.status_guard.allows_recorded_reparent()
}

fn enforce_task_write_guard_scope(
    task: &Task,
    guard: &TaskWriteGuard,
) -> Result<(), BoardRuleError> {
    if task.project_id != guard.project_id {
        return Err(BoardRuleError::TaskNotFound { id: task.id });
    }
    if !guard.allowed_tracks.contains(&task.track) {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: task.id,
            track: task.track,
        }
        .into());
    }
    Ok(())
}

fn enforce_task_write_guard_parent(
    existing: &Task,
    parent_resolution: &ParentResolution,
    requested_status: Option<TaskStatus>,
    guard: &TaskWriteGuard,
) -> Result<(), BoardRuleError> {
    if let Some(parent_id) = parent_resolution.next_parent
        && let Some(parent_track) = parent_resolution.parent_track
        && !guard.allowed_tracks.contains(&parent_track)
    {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: parent_id,
            track: parent_track,
        }
        .into());
    }
    if let Some(target_status) = requested_status {
        enforce_task_write_guard_target(
            existing,
            parent_resolution.next_parent.is_some(),
            guard,
            target_status,
        )?;
    }
    Ok(())
}

fn enforce_task_write_guard_track(
    existing: &Task,
    next_track: TaskTrack,
    guard: &TaskWriteGuard,
) -> Result<(), BoardRuleError> {
    if next_track != existing.track && !guard.allow_track_change {
        return Err(TaskWriteRefusal::TrackChangeNotAllowed {
            id: existing.id,
            from: existing.track,
            to: next_track,
        }
        .into());
    }
    if !guard.allowed_tracks.contains(&next_track) {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: existing.id,
            track: next_track,
        }
        .into());
    }
    Ok(())
}

fn enforce_task_write_guard_target(
    task: &Task,
    next_is_subtask: bool,
    guard: &TaskWriteGuard,
    target_status: TaskStatus,
) -> Result<(), BoardRuleError> {
    if !guard
        .status_guard
        .allows_transition(next_is_subtask, task.status, target_status)
    {
        return Err(TaskWriteRefusal::StatusTransitionNotAllowed {
            id: task.id,
            from: task.status,
            to: target_status,
        }
        .into());
    }
    Ok(())
}

fn is_task_in_snippet_scope(fold: &BoardFold, task: &Task, guard: &SnippetWriteGuard) -> bool {
    let Some(scoped_id) = guard.scoped_task_id else {
        return true;
    };
    let Some(scoped_task) = fold.visible_task(scoped_id) else {
        return false;
    };
    if scoped_task.project_id != guard.write.project_id
        || !guard.write.allowed_tracks.contains(&scoped_task.track)
    {
        return false;
    }
    task.id == scoped_id
        || task.parent_task_id == Some(scoped_id)
        || scoped_task.parent_task_id == Some(task.id)
}

fn find_existing_path<'a, T: Copy + Ord + 'a>(
    start: T,
    goal: T,
    successors: impl Fn(T) -> &'a [T],
) -> Option<Vec<T>> {
    let mut parents: BTreeMap<T, T> = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        if node == goal {
            let mut path = vec![goal];
            let mut cursor = goal;
            while let Some(&parent) = parents.get(&cursor) {
                path.push(parent);
                cursor = parent;
            }
            path.reverse();
            return Some(path);
        }
        for &next in successors(node) {
            if next != start && !parents.contains_key(&next) {
                parents.extend([(next, node)]);
                queue.push_back(next);
            }
        }
    }
    None
}
