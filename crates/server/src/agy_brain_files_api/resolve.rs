// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use axum::http::StatusCode;
use beamshift_confined_fs::{ConfinedOpenError, ConfinedPathError, ConfinedRoot};
use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind};
use beamshift_core::project::ProjectId;
use beamshift_harness::{
    TerminalSessionDiscoveryEnv, agentic_vm_project_state_dir, canonical_project_targets,
    is_valid_session_id,
};
use beamshift_store::SqliteStore;
use tracing::warn;

use crate::files_api::{RelativeFilePathError, validate_relative_file_path};
use crate::harness_policy::HarnessPolicy;
use crate::scratch::ProjectRoots;

use super::lineage::{
    AGY_HARNESS_STATE_SUBDIR, check_entry_agy_authorization, collect_allowed_import_project_paths,
    collect_conversation_lineage, conv_dir, is_allowed_imported_source_root,
    is_real_non_symlink_dir, resolve_conversation_vm_workdir,
};

const SYSTEM_GENERATED_DIR: &str = ".system_generated";
const AGY_FORK_STATE_DIR: &str = "agy-state";
const AGY_BRAIN_DIR: &str = "brain";

pub(crate) struct AgyBrainOpenRequest<'a> {
    pub(crate) sessions_root: &'a Path,
    pub(crate) workspaces_root: &'a Path,
    pub(crate) discovery_env: &'a TerminalSessionDiscoveryEnv,
    pub(crate) expected_project_id: Option<&'a ProjectId>,
    pub(crate) conv_id: ConversationId,
    pub(crate) expected_kind: ConversationKind,
    pub(crate) agy_conv_id: &'a str,
    pub(crate) rel_path: &'a str,
}

pub(crate) struct OpenedAgyBrainFile {
    pub(crate) file: File,
    pub(crate) metadata: Metadata,
    pub(crate) display_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CandidateRoot {
    ForkSessionDir(PathBuf),
    Direct(PathBuf),
}

pub(crate) fn open_agy_brain_file(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    request: &AgyBrainOpenRequest<'_>,
) -> Result<OpenedAgyBrainFile, (StatusCode, &'static str)> {
    if !is_valid_session_id(request.agy_conv_id) {
        return Err((StatusCode::BAD_REQUEST, "Invalid AGY session identifier."));
    }
    let rel = validate_agy_brain_rel_path(request.rel_path)?;
    let lineage = collect_conversation_lineage(
        store,
        request.conv_id,
        request.expected_kind,
        request.expected_project_id,
    )?;
    let candidate_roots = collect_authorized_candidate_roots(store, harnesses, request, &lineage)?;

    for candidate in candidate_roots {
        let (root_dir, walk_rel) = match candidate {
            CandidateRoot::ForkSessionDir(session_dir) => (
                session_dir,
                Path::new(AGY_FORK_STATE_DIR)
                    .join(AGY_BRAIN_DIR)
                    .join(request.agy_conv_id)
                    .join(rel),
            ),
            CandidateRoot::Direct(state_root) => (
                state_root,
                Path::new(AGY_BRAIN_DIR).join(request.agy_conv_id).join(rel),
            ),
        };
        if !is_real_non_symlink_dir(&root_dir) {
            continue;
        }
        let root = match ConfinedRoot::open(&root_dir) {
            Ok(root) => root,
            Err(
                ConfinedPathError::NotFound
                | ConfinedPathError::Symlink
                | ConfinedPathError::NotDirectory(_),
            ) => continue,
            Err(err) => {
                warn!(
                    %err,
                    root = %root_dir.display(),
                    "failed to open AGY brain candidate root"
                );
                continue;
            }
        };
        match root.open_regular_file_within(&walk_rel) {
            Ok((file, metadata)) => {
                return Ok(OpenedAgyBrainFile {
                    file,
                    metadata,
                    display_path: rel.to_path_buf(),
                });
            }
            Err(ConfinedOpenError::NotFound) => {}
            Err(ConfinedOpenError::Symlink) => {
                return Err((StatusCode::NOT_FOUND, "File not found."));
            }
            Err(ConfinedOpenError::InvalidPath) => {
                return Err((StatusCode::FORBIDDEN, "Invalid file path."));
            }
            Err(ConfinedOpenError::NotRegular) => {
                return Err((StatusCode::BAD_REQUEST, "Path is not a regular file."));
            }
            Err(ConfinedOpenError::Io(io_err))
                if io_err.kind() == io::ErrorKind::PermissionDenied =>
            {
                warn!(%io_err, path = %rel.display(), "AGY brain file access denied");
                return Err((StatusCode::FORBIDDEN, "File cannot be read."));
            }
            Err(ConfinedOpenError::Io(io_err)) => {
                warn!(%io_err, path = %rel.display(), "failed to open AGY brain file");
                return Err((StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file."));
            }
        }
    }

    Err((StatusCode::NOT_FOUND, "File not found."))
}

fn validate_agy_brain_rel_path(rel_path: &str) -> Result<&Path, (StatusCode, &'static str)> {
    if rel_path.chars().any(char::is_control) {
        return Err((StatusCode::BAD_REQUEST, "Invalid file path."));
    }
    let rel = validate_relative_file_path(rel_path).map_err(|err| match err {
        RelativeFilePathError::EmptyPath => (StatusCode::BAD_REQUEST, "File path cannot be empty."),
        RelativeFilePathError::InvalidPath => (StatusCode::FORBIDDEN, "Invalid file path."),
    })?;
    if path_contains_system_generated(rel) {
        return Err((StatusCode::NOT_FOUND, "File not found."));
    }
    Ok(rel)
}

fn path_contains_system_generated(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            Component::Normal(segment) if segment == OsStr::new(SYSTEM_GENERATED_DIR)
        )
    })
}

fn collect_authorized_candidate_roots(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    request: &AgyBrainOpenRequest<'_>,
    lineage: &[Conversation],
) -> Result<Vec<CandidateRoot>, (StatusCode, &'static str)> {
    let state_home = request.discovery_env.effective_xdg_state_home();
    let mut project_roots: Option<ProjectRoots> = None;
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let mut authorized = false;

    for (idx, entry) in lineage.iter().enumerate() {
        let auth = check_entry_agy_authorization(store, entry, request.agy_conv_id)?;
        if !auth.authorized {
            continue;
        }
        authorized = true;

        for descendant in &lineage[..=idx] {
            push_candidate(
                &mut roots,
                &mut seen,
                CandidateRoot::ForkSessionDir(conv_dir(request.sessions_root, descendant.id)),
            );
        }

        let entry_workdir = resolve_conversation_vm_workdir(
            store,
            entry,
            request.workspaces_root,
            &mut project_roots,
        )?;
        if let (Some(workdir), Some(state_home)) = (entry_workdir.as_deref(), state_home.as_deref())
        {
            for target in canonical_project_targets(&[workdir.to_path_buf()]) {
                if let Some(state_dir) =
                    agentic_vm_project_state_dir(state_home, AGY_HARNESS_STATE_SUBDIR, &target)
                {
                    push_candidate(&mut roots, &mut seen, CandidateRoot::Direct(state_dir));
                }
            }
        }

        if let Some(import_record) = auth.resume_import {
            let source_root = Path::new(&import_record.source_root);
            let entry_session_dir = conv_dir(request.sessions_root, entry.id);
            let allowed_project_paths =
                collect_allowed_import_project_paths(store, entry, entry_workdir.as_deref())?;
            if is_real_non_symlink_dir(source_root)
                && is_allowed_imported_source_root(
                    harnesses,
                    &import_record.harness,
                    source_root,
                    &allowed_project_paths,
                    &entry_session_dir,
                    request.discovery_env,
                )
            {
                push_candidate(
                    &mut roots,
                    &mut seen,
                    CandidateRoot::Direct(source_root.to_path_buf()),
                );
            }
        }
    }

    if !authorized {
        return Err((StatusCode::NOT_FOUND, "File not found."));
    }
    Ok(roots)
}

fn push_candidate(
    roots: &mut Vec<CandidateRoot>,
    seen: &mut HashSet<CandidateRoot>,
    candidate: CandidateRoot,
) {
    if seen.insert(candidate.clone()) {
        roots.push(candidate);
    }
}
