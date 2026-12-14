// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::str::FromStr;

use beamshift_core::board::{TaskStatus, derive_effective_status};
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_core::host_command::HostCommandStatus;
use beamshift_core::project::Project;
use beamshift_core::worktree::ProjectWorktree;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::worktrees::query_all_worktrees;
use crate::{SqliteStore, StoreError, StoredValueError, query_all_projects};

#[derive(Debug, Clone)]
pub struct DashboardStoreData {
    pub projects: Vec<Project>,
    pub worktrees: Vec<ProjectWorktree>,
    pub board_in_review: usize,
    pub board_in_progress: usize,
    pub board_open_requests: usize,
    pub board_attention_project_id: Option<String>,
    pub pending_host_approvals: usize,
}

struct TaskAttentionSummary {
    in_review: usize,
    in_progress: usize,
    review_projects: HashSet<String>,
}

struct OpenRequestsSummary {
    count: usize,
    project_ids: HashSet<String>,
}

impl SqliteStore {
    pub fn load_dashboard_data(&self) -> Result<DashboardStoreData, StoreError> {
        self.with_connection(load_dashboard_data_with_connection)
    }
}

fn load_dashboard_data_with_connection(
    connection: &mut Connection,
) -> Result<DashboardStoreData, StoreError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|source| StoreError::BeginTransaction { source })?;
    let tasks = query_task_attention(&transaction)?;
    let open_requests = query_open_requests(&transaction)?;
    let pending_host_approvals = query_pending_host_approvals(&transaction)?;
    let projects = query_all_projects(&transaction)?;
    let worktrees = query_all_worktrees(&transaction)?;
    transaction
        .commit()
        .map_err(|source| StoreError::CommitTransaction { source })?;
    let board_attention_project_id = projects
        .iter()
        .find(|project| {
            tasks.review_projects.contains(project.id.as_str())
                || open_requests.project_ids.contains(project.id.as_str())
        })
        .map(|project| project.id.as_str().to_owned());
    Ok(DashboardStoreData {
        projects,
        worktrees,
        board_in_review: tasks.in_review,
        board_in_progress: tasks.in_progress,
        board_open_requests: open_requests.count,
        board_attention_project_id,
        pending_host_approvals,
    })
}

fn query_task_attention(connection: &Connection) -> Result<TaskAttentionSummary, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT t.project_id, t.parent_task_id, t.status, p.status
             FROM tasks t
             LEFT JOIN tasks p ON p.id = t.parent_task_id;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare dashboard_task_attention",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "dashboard_task_attention",
            source,
        })?;
    let mut in_review = 0_usize;
    let mut in_progress = 0_usize;
    let mut review_projects = HashSet::new();
    for row in rows {
        let (project_id, parent_task_id, raw_status, raw_parent_status) =
            row.map_err(|source| StoreError::Query {
                operation: "read dashboard_task_attention row",
                source,
            })?;
        let stored = parse_optional_status(raw_status)?;
        let parent_effective = if parent_task_id.is_some() {
            let parent_stored = parse_optional_status(raw_parent_status)?;
            Some(derive_effective_status(parent_stored, None))
        } else {
            None
        };
        match derive_effective_status(stored, parent_effective) {
            TaskStatus::InReview => {
                in_review += 1;
                review_projects.extend([project_id]);
            }
            TaskStatus::InProgress => {
                in_progress += 1;
            }
            TaskStatus::Recorded | TaskStatus::Ready | TaskStatus::Done => {}
        }
    }
    Ok(TaskAttentionSummary {
        in_review,
        in_progress,
        review_projects,
    })
}

fn query_open_requests(connection: &Connection) -> Result<OpenRequestsSummary, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT t.project_id
             FROM task_requests r
             JOIN tasks t ON t.id = r.task_id
             WHERE r.status = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare dashboard_open_requests",
            source,
        })?;
    let rows = stmt
        .query_map(params![TaskRequestStatus::Open.as_str()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|source| StoreError::Query {
            operation: "dashboard_open_requests",
            source,
        })?;
    let mut count = 0_usize;
    let mut project_ids = HashSet::new();
    for row in rows {
        let project_id = row.map_err(|source| StoreError::Query {
            operation: "read dashboard_open_requests row",
            source,
        })?;
        count += 1;
        project_ids.extend([project_id]);
    }
    Ok(OpenRequestsSummary { count, project_ids })
}

fn query_pending_host_approvals(connection: &Connection) -> Result<usize, StoreError> {
    let raw: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM host_command_requests WHERE status = ?1;",
            params![HostCommandStatus::Pending.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "dashboard_pending_host_approvals",
            source,
        })?;
    count_to_usize("dashboard pending_host_approvals count", raw)
}

fn parse_optional_status(raw: Option<String>) -> Result<Option<TaskStatus>, StoreError> {
    raw.map(|value| {
        TaskStatus::from_str(&value)
            .map_err(|_| StoreError::from(StoredValueError::TaskStatus { raw: value }))
    })
    .transpose()
}

fn count_to_usize(operation: &'static str, raw: i64) -> Result<usize, StoreError> {
    usize::try_from(raw).map_err(|source| StoreError::InvalidCount {
        operation,
        raw,
        source,
    })
}
