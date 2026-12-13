// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::TaskStatus;
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_core::host_command::HostCommandStatus;
use beamshift_core::project::Project;
use beamshift_core::worktree::ProjectWorktree;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::worktrees::query_all_worktrees;
use crate::{SqliteStore, StoreError, query_all_projects};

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

impl SqliteStore {
    /// # Errors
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
    let (board_in_review, board_in_progress, board_open_requests, pending_host_approvals) =
        query_attention_counts(&transaction)?;
    let board_attention_project_id = query_board_attention_project_id(&transaction)?;
    let projects = query_all_projects(&transaction)?;
    let worktrees = query_all_worktrees(&transaction)?;
    transaction
        .commit()
        .map_err(|source| StoreError::CommitTransaction { source })?;
    Ok(DashboardStoreData {
        projects,
        worktrees,
        board_in_review,
        board_in_progress,
        board_open_requests,
        board_attention_project_id,
        pending_host_approvals,
    })
}

fn query_attention_counts(
    connection: &Connection,
) -> Result<(usize, usize, usize, usize), StoreError> {
    let raw: (i64, i64, i64, i64) = connection
        .query_row(
            "SELECT
                (SELECT COUNT(*) FROM tasks WHERE status = ?1),
                (SELECT COUNT(*) FROM tasks WHERE status = ?2),
                (SELECT COUNT(*) FROM task_requests WHERE status = ?3),
                (SELECT COUNT(*) FROM host_command_requests WHERE status = ?4);",
            params![
                TaskStatus::InReview.as_str(),
                TaskStatus::InProgress.as_str(),
                TaskRequestStatus::Open.as_str(),
                HostCommandStatus::Pending.as_str(),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|source| StoreError::Query {
            operation: "dashboard_attention_counts",
            source,
        })?;
    Ok((
        count_to_usize("dashboard board_in_review count", raw.0)?,
        count_to_usize("dashboard board_in_progress count", raw.1)?,
        count_to_usize("dashboard board_open_requests count", raw.2)?,
        count_to_usize("dashboard pending_host_approvals count", raw.3)?,
    ))
}

fn query_board_attention_project_id(connection: &Connection) -> Result<Option<String>, StoreError> {
    connection
        .query_row(
            "SELECT p.id
             FROM projects p
             WHERE EXISTS (
                 SELECT 1 FROM tasks t WHERE t.project_id = p.id AND t.status = ?1
             )
                OR EXISTS (
                 SELECT 1 FROM task_requests r
                 JOIN tasks t ON t.id = r.task_id
                 WHERE t.project_id = p.id AND r.status = ?2
             )
             ORDER BY p.created_at ASC, p.id ASC
             LIMIT 1;",
            params![
                TaskStatus::InReview.as_str(),
                TaskRequestStatus::Open.as_str()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "dashboard_attention_project_id",
            source,
        })
}

fn count_to_usize(operation: &'static str, raw: i64) -> Result<usize, StoreError> {
    usize::try_from(raw).map_err(|source| StoreError::InvalidCount {
        operation,
        raw,
        source,
    })
}
