// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::convert::Infallible;

use beamshift_core::board::{BoardStore, MilestoneId, Task, TaskId, TaskTrack};
use beamshift_core::board_draft::{BoardDraft, DraftTarget};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole};
use beamshift_core::project::ProjectId;
use beamshift_store::{SqliteStore, StoreError};

#[derive(Clone, Copy)]
pub(super) struct TaskScopeInfo {
    pub(super) id: TaskId,
    pub(super) parent_task_id: Option<TaskId>,
    pub(super) milestone_id: Option<MilestoneId>,
    pub(super) track: TaskTrack,
    pub(super) matches_project: bool,
}

impl TaskScopeInfo {
    pub(super) fn from_task(task: &Task, expected_project: &ProjectId) -> Self {
        Self {
            id: task.id,
            parent_task_id: task.parent_task_id,
            milestone_id: task.milestone_id,
            track: task.track,
            matches_project: task.project_id == *expected_project,
        }
    }
}

pub(super) fn index_task_scopes(
    tasks: &[Task],
    expected_project: &ProjectId,
) -> HashMap<TaskId, TaskScopeInfo> {
    tasks
        .iter()
        .map(|task| (task.id, TaskScopeInfo::from_task(task, expected_project)))
        .collect()
}

pub(super) fn is_task_authorized_with<E>(
    task: TaskScopeInfo,
    principal: &McpPrincipal,
    mut lookup_task: impl FnMut(TaskId) -> Result<Option<TaskScopeInfo>, E>,
) -> Result<bool, E> {
    if !task.matches_project || !principal.allows_track(task.track) {
        return Ok(false);
    }
    match principal.scoped_task_id {
        Some(scoped_id) => {
            let Some(scoped_task) = lookup_task(scoped_id)? else {
                return Ok(false);
            };
            if !scoped_task.matches_project || !principal.allows_track(scoped_task.track) {
                return Ok(false);
            }
            Ok(task.id == scoped_id
                || task.parent_task_id == Some(scoped_id)
                || scoped_task.parent_task_id == Some(task.id))
        }
        None => Ok(principal.role != McpRole::OrchestratedAgent),
    }
}

pub(super) fn is_milestone_authorized_with<E>(
    milestone_id: MilestoneId,
    principal: &McpPrincipal,
    mut lookup_task: impl FnMut(TaskId) -> Result<Option<TaskScopeInfo>, E>,
) -> Result<bool, E> {
    if !principal.has_permission(McpPermission::BoardMilestonesRead) {
        return Ok(false);
    }
    match principal.scoped_task_id {
        Some(scoped_id) => {
            let Some(scoped_task) = lookup_task(scoped_id)? else {
                return Ok(false);
            };
            if !scoped_task.matches_project || !principal.allows_track(scoped_task.track) {
                return Ok(false);
            }
            if scoped_task.milestone_id == Some(milestone_id) {
                return Ok(true);
            }
            if let Some(parent_id) = scoped_task.parent_task_id
                && let Some(parent) = lookup_task(parent_id)?
            {
                return Ok(parent.matches_project
                    && principal.allows_track(parent.track)
                    && parent.milestone_id == Some(milestone_id));
            }
            Ok(false)
        }
        None => Ok(principal.role != McpRole::OrchestratedAgent),
    }
}

pub(super) fn is_draft_authorized_with<E>(
    draft: &BoardDraft,
    principal: &McpPrincipal,
    mut lookup_task: impl FnMut(TaskId) -> Result<Option<TaskScopeInfo>, E>,
) -> Result<bool, E> {
    if draft.project_id != principal.project_id
        || !principal.has_permission(McpPermission::BoardDraftsRead)
    {
        return Ok(false);
    }
    match draft.target {
        DraftTarget::Task(task_id) => {
            let Some(task) = lookup_task(task_id)? else {
                return Ok(false);
            };
            is_task_authorized_with(task, principal, lookup_task)
        }
        DraftTarget::Milestone(milestone_id) => {
            is_milestone_authorized_with(milestone_id, principal, lookup_task)
        }
    }
}

pub(super) fn is_task_authorized_in_store(
    store: &SqliteStore,
    task_id: TaskId,
    principal: &McpPrincipal,
) -> Result<bool, StoreError> {
    let Some(task) = store.get_task(task_id)? else {
        return Ok(false);
    };
    let scope = TaskScopeInfo::from_task(&task, &principal.project_id);
    is_task_authorized_with(scope, principal, |id| {
        Ok(store
            .get_task(id)?
            .map(|candidate| TaskScopeInfo::from_task(&candidate, &principal.project_id)))
    })
}

pub(super) fn is_draft_authorized_in_store(
    store: &SqliteStore,
    draft: &BoardDraft,
    principal: &McpPrincipal,
) -> Result<bool, StoreError> {
    is_draft_authorized_with(draft, principal, |task_id| {
        Ok(store
            .get_task(task_id)?
            .map(|task| TaskScopeInfo::from_task(&task, &principal.project_id)))
    })
}

pub(super) fn is_task_authorized_in_snapshot(
    task: TaskScopeInfo,
    principal: &McpPrincipal,
    tasks_by_id: &HashMap<TaskId, TaskScopeInfo>,
) -> bool {
    let Ok(allowed) = is_task_authorized_with(task, principal, |id| {
        Ok::<_, Infallible>(tasks_by_id.get(&id).copied())
    });
    allowed
}

pub(super) fn is_milestone_authorized_in_snapshot(
    milestone_id: MilestoneId,
    principal: &McpPrincipal,
    tasks_by_id: &HashMap<TaskId, TaskScopeInfo>,
) -> bool {
    let Ok(allowed) = is_milestone_authorized_with(milestone_id, principal, |id| {
        Ok::<_, Infallible>(tasks_by_id.get(&id).copied())
    });
    allowed
}

pub(super) fn is_draft_authorized_in_snapshot(
    draft: &BoardDraft,
    principal: &McpPrincipal,
    tasks_by_id: &HashMap<TaskId, TaskScopeInfo>,
) -> bool {
    let Ok(allowed) = is_draft_authorized_with(draft, principal, |id| {
        Ok::<_, Infallible>(tasks_by_id.get(&id).copied())
    });
    allowed
}
