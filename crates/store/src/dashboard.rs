// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::board::TaskStatus;
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_core::host_command::HostCommandStatus;
use beamshift_core::project::Project;
use beamshift_core::worktree::ProjectWorktree;
use rusqlite::{Connection, Transaction, params};

use crate::board_ledger::{BoardFoldCache, load_project_fold_in_tx};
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
    pub fn load_dashboard_data(&self) -> Result<DashboardStoreData, StoreError> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |transaction| load_dashboard_data_in_tx(transaction, &cache))
    }
}

fn load_dashboard_data_in_tx(
    transaction: &Transaction<'_>,
    cache: &BoardFoldCache,
) -> Result<DashboardStoreData, StoreError> {
    let pending_host_approvals = query_pending_host_approvals(transaction)?;
    let projects = query_all_projects(transaction)?;
    let worktrees = query_all_worktrees(transaction)?;

    let mut board_in_review = 0_usize;
    let mut board_in_progress = 0_usize;
    let mut board_open_requests = 0_usize;
    let mut attention_projects: HashSet<String> = HashSet::new();

    for project in &projects {
        let fold = load_project_fold_in_tx(transaction, cache, &project.id)?;
        for task in fold.visible_tasks() {
            match task.status {
                TaskStatus::InReview => {
                    board_in_review = board_in_review.saturating_add(1);
                    attention_projects.extend([project.id.as_str().to_owned()]);
                }
                TaskStatus::InProgress => {
                    board_in_progress = board_in_progress.saturating_add(1);
                }
                TaskStatus::Recorded | TaskStatus::Ready | TaskStatus::Done => {}
            }
        }
        for request in fold.visible_requests() {
            if request.status == TaskRequestStatus::Open {
                board_open_requests = board_open_requests.saturating_add(1);
                attention_projects.extend([project.id.as_str().to_owned()]);
            }
        }
    }

    let board_attention_project_id = projects
        .iter()
        .find(|project| attention_projects.contains(project.id.as_str()))
        .map(|project| project.id.as_str().to_owned());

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

fn count_to_usize(operation: &'static str, raw: i64) -> Result<usize, StoreError> {
    usize::try_from(raw).map_err(|source| StoreError::InvalidCount {
        operation,
        raw,
        source,
    })
}
