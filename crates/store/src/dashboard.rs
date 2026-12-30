// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_core::board::TaskStatus;
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_core::host_command::HostCommandStatus;
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::project::{Project, ProjectId};
use beamshift_core::subagent::SubagentId;
use beamshift_core::worktree::{ProjectWorktree, WorktreeId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::board_ledger::{BoardFoldCache, load_project_fold_in_tx};
use crate::ledger::StoredSpelling;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConversationMetadata {
    pub id: ConversationId,
    pub kind: ConversationKind,
    pub project_id: Option<ProjectId>,
    pub worktree_id: Option<WorktreeId>,
    pub owner_conversation_id: Option<ConversationId>,
    pub owner_conversation_kind: Option<ConversationKind>,
    pub owner_worktree_id: Option<WorktreeId>,
    pub subagent_id: Option<SubagentId>,
    pub scratch_name: Option<String>,
}

impl SqliteStore {
    pub fn load_dashboard_data(&self) -> Result<DashboardStoreData, StoreError> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |transaction| load_dashboard_data_in_tx(transaction, &cache))
    }

    pub fn load_vm_conversation_metadata(
        &self,
        ids: &[ConversationId],
    ) -> Result<HashMap<ConversationId, VmConversationMetadata>, StoreError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let unique_ids: Vec<ConversationId> = {
            let mut seen = HashSet::with_capacity(ids.len());
            ids.iter().copied().filter(|id| seen.insert(*id)).collect()
        };
        self.with_connection(move |connection| {
            query_vm_conversation_metadata(connection, &unique_ids)
        })
    }
}

struct RawVmConversationRow {
    id: i64,
    kind: String,
    project_id: Option<String>,
    worktree_id: Option<String>,
    owner_conversation_id: Option<i64>,
    owner_conversation_kind: Option<String>,
    owner_worktree_id: Option<String>,
    subagent_id: Option<i64>,
    scratch_name: Option<String>,
}

fn query_vm_conversation_metadata(
    connection: &Connection,
    ids: &[ConversationId],
) -> Result<HashMap<ConversationId, VmConversationMetadata>, StoreError> {
    let mut statement = connection
        .prepare(
            "SELECT c.id,
                    c.conversation_kind,
                    c.project_id,
                    c.worktree_id,
                    c.owner_conversation_id,
                    parent.conversation_kind,
                    parent.worktree_id,
                    s.id,
                    sc.name
             FROM conversations AS c
             LEFT JOIN conversations AS parent ON parent.id = c.owner_conversation_id
             LEFT JOIN subagents AS s ON s.ledger_conversation_id = c.id
             LEFT JOIN scratch_conversations AS sc ON sc.conversation_id = c.id
             WHERE c.id = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "dashboard_vm_conversation_metadata",
            source,
        })?;

    let mut result = HashMap::with_capacity(ids.len());
    for &conv_id in ids {
        let raw = statement
            .query_row(params![conv_id.as_i64()], |row| {
                Ok(RawVmConversationRow {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    project_id: row.get(2)?,
                    worktree_id: row.get(3)?,
                    owner_conversation_id: row.get(4)?,
                    owner_conversation_kind: row.get(5)?,
                    owner_worktree_id: row.get(6)?,
                    subagent_id: row.get(7)?,
                    scratch_name: row.get(8)?,
                })
            })
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "dashboard_vm_conversation_metadata",
                source,
            })?;
        let Some(raw) = raw else {
            continue;
        };
        let id = ConversationId::new(raw.id);
        let kind = ConversationKind::parse_stored(&raw.kind)?;
        let owner_conversation_kind = raw
            .owner_conversation_kind
            .as_deref()
            .map(ConversationKind::parse_stored)
            .transpose()?;
        let metadata = VmConversationMetadata {
            id,
            kind,
            project_id: raw.project_id.map(ProjectId::new),
            worktree_id: raw.worktree_id.map(WorktreeId::new),
            owner_conversation_id: raw.owner_conversation_id.map(ConversationId::new),
            owner_conversation_kind,
            owner_worktree_id: raw.owner_worktree_id.map(WorktreeId::new),
            subagent_id: raw.subagent_id.map(SubagentId::new),
            scratch_name: raw.scratch_name,
        };
        result.extend([(id, metadata)]);
    }
    Ok(result)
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
