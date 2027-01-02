// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use beamshift_contracts::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportedTerminalSessionRecord, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::SubagentStore;
use beamshift_core::worktree::WorktreeStore;
use beamshift_harness::{TerminalSessionDiscoveryEnv, resolve_confined_dir};
use beamshift_store::SqliteStore;

use crate::fs_browse::path_has_control_chars;
use crate::harness_policy::HarnessPolicy;
use crate::scratch::{self, ProjectRoots};
use crate::scratch_cleanup::load_project_roots;

pub(super) const AGY_HARNESS_STATE_SUBDIR: &str = "agy";
const MAX_FORK_ANCESTOR_HOPS: usize = 16;

pub(super) struct EntryAgyAuth {
    pub(super) authorized: bool,
    pub(super) resume_import: Option<ImportedTerminalSessionRecord>,
}

pub(super) fn collect_conversation_lineage(
    store: &SqliteStore,
    conv_id: ConversationId,
    expected_kind: ConversationKind,
    expected_project_id: Option<&ProjectId>,
) -> Result<Vec<Conversation>, (StatusCode, &'static str)> {
    let root_conv = store
        .get_conversation(conv_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load conversation.",
            )
        })?
        .filter(|conv| {
            conv.kind == expected_kind && conv.project_id.as_ref() == expected_project_id
        })
        .ok_or((StatusCode::NOT_FOUND, "Conversation not found."))?;

    let mut lineage = vec![root_conv];
    let mut visited = HashSet::from([conv_id]);

    for _ in 0..MAX_FORK_ANCESTOR_HOPS {
        let Some(parent_id) = lineage.last().and_then(|conv| conv.parent_id) else {
            break;
        };
        if !visited.insert(parent_id) {
            break;
        }
        let parent = store.get_conversation(parent_id).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load conversation.",
            )
        })?;
        let Some(parent) = parent.filter(|conv| {
            conv.kind == expected_kind && conv.project_id.as_ref() == expected_project_id
        }) else {
            break;
        };
        lineage.push(parent);
    }

    Ok(lineage)
}

pub(super) fn check_entry_agy_authorization(
    store: &SqliteStore,
    entry: &Conversation,
    agy_conv_id: &str,
) -> Result<EntryAgyAuth, (StatusCode, &'static str)> {
    let mut authorized = false;

    if let Some(session) = store.get_manager_session(entry.id).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load conversation session.",
        )
    })? && session.harness.as_str() == AGY_HARNESS_STATE_SUBDIR
        && session
            .harness_session_id
            .as_ref()
            .is_some_and(|sid| sid.as_str() == agy_conv_id)
    {
        authorized = true;
    }

    let mut resume_import = None;
    if let Some(record) = store.get_imported_terminal_session(entry.id).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load imported session.",
        )
    })? && record.harness.as_str() == AGY_HARNESS_STATE_SUBDIR
        && record.source_session_id.as_str() == agy_conv_id
        && Some(&record.project_id) == entry.project_id.as_ref()
        && record.conversation_kind == entry.kind
    {
        authorized = true;
        if record.import_mode == TerminalSessionImportMode::Resume {
            resume_import = Some(record);
        }
    }

    if !authorized {
        let subagents = store
            .list_subagents_for_conversation(entry.id)
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to load conversation subagents.",
                )
            })?;
        for subagent in subagents {
            if subagent.harness.as_str() != AGY_HARNESS_STATE_SUBDIR {
                continue;
            }
            if let Some(session) = store
                .get_manager_session(subagent.ledger_conversation_id)
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load subagent session.",
                    )
                })?
                && session.harness.as_str() == AGY_HARNESS_STATE_SUBDIR
                && session
                    .harness_session_id
                    .as_ref()
                    .is_some_and(|sid| sid.as_str() == agy_conv_id)
            {
                authorized = true;
                break;
            }
        }
    }

    Ok(EntryAgyAuth {
        authorized,
        resume_import,
    })
}

pub(super) fn resolve_conversation_vm_workdir(
    store: &SqliteStore,
    conversation: &Conversation,
    workspaces_root: &Path,
    project_roots: &mut Option<ProjectRoots>,
) -> Result<Option<PathBuf>, (StatusCode, &'static str)> {
    match conversation.kind {
        ConversationKind::Manager => Ok(Some(conv_dir(workspaces_root, conversation.id))),
        ConversationKind::Coding => {
            if conversation.checkout_pruned {
                return Ok(None);
            }
            let project_id = conversation
                .project_id
                .as_ref()
                .ok_or((StatusCode::NOT_FOUND, "Conversation not found."))?;
            if let Some(worktree_id) = conversation.worktree_id.as_ref() {
                let worktree = store
                    .get_worktree(worktree_id)
                    .map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to load worktree.",
                        )
                    })?
                    .filter(|wt| wt.project_id == *project_id && !wt.path.trim().is_empty());
                return Ok(worktree.map(|wt| PathBuf::from(wt.path)));
            }
            let Some(project) = store
                .get_explicit_project(project_id)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
            else {
                return Ok(None);
            };
            match project.source_kind {
                ProjectSourceKind::Local => Ok((!project.root_path.trim().is_empty())
                    .then(|| PathBuf::from(project.root_path))),
                ProjectSourceKind::ManagedGit => {
                    let primary = store.get_primary_worktree(project_id).map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to load primary worktree.",
                        )
                    })?;
                    Ok(primary
                        .filter(|wt| !wt.path.trim().is_empty())
                        .map(|wt| PathBuf::from(wt.path)))
                }
            }
        }
        ConversationKind::Scratch => {
            let Some(scratch_session) =
                store.get_scratch_session(conversation.id).map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load scratch session.",
                    )
                })?
            else {
                return Ok(None);
            };
            let roots = if let Some(roots) = project_roots {
                roots
            } else {
                let loaded = load_project_roots(store).map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load project roots.",
                    )
                })?;
                project_roots.insert(loaded)
            };
            Ok(scratch::identify_scratch_dir(&scratch_session.dir, roots).map(|id| id.dir))
        }
        ConversationKind::Subagent => Ok(None),
    }
}

pub(super) fn collect_allowed_import_project_paths(
    store: &SqliteStore,
    conversation: &Conversation,
    entry_workdir: Option<&Path>,
) -> Result<Vec<PathBuf>, (StatusCode, &'static str)> {
    match conversation.kind {
        ConversationKind::Manager => {
            let Some(project_id) = conversation.project_id.as_ref() else {
                return Ok(Vec::new());
            };
            let mut allowed_paths = Vec::new();
            if let Some(project) = store
                .get_explicit_project(project_id)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
                && project.source_kind == ProjectSourceKind::Local
                && !project.root_path.trim().is_empty()
            {
                allowed_paths.push(PathBuf::from(project.root_path));
            }
            let worktrees = store.list_worktrees(project_id).map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to load worktrees.",
                )
            })?;
            for worktree in worktrees {
                if worktree.path.trim().is_empty() {
                    continue;
                }
                let wt_path = PathBuf::from(worktree.path);
                if !allowed_paths.contains(&wt_path) {
                    allowed_paths.push(wt_path);
                }
            }
            Ok(allowed_paths)
        }
        ConversationKind::Coding => {
            if conversation.checkout_pruned {
                return Ok(Vec::new());
            }
            Ok(entry_workdir.map(Path::to_path_buf).into_iter().collect())
        }
        ConversationKind::Scratch | ConversationKind::Subagent => Ok(Vec::new()),
    }
}

pub(super) fn is_allowed_imported_source_root(
    harnesses: &HarnessPolicy,
    harness: &HarnessId,
    source_root: &Path,
    allowed_project_paths: &[PathBuf],
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> bool {
    if resolve_confined_dir(conv_session_dir, source_root).is_some() {
        return true;
    }
    harnesses
        .allowed_terminal_session_source_roots(harness, allowed_project_paths, env)
        .into_iter()
        .any(|allowed_root| resolve_confined_dir(&allowed_root, source_root).is_some())
}

pub(super) fn is_real_non_symlink_dir(path: &Path) -> bool {
    path.is_absolute()
        && !path_has_control_chars(path)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

pub(super) fn conv_dir(root: &Path, conv_id: ConversationId) -> PathBuf {
    root.join(format!("conv-{}", conv_id.as_i64()))
}
