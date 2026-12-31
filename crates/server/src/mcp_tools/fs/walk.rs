// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_confined_fs::ConfinedEntryKind;
use regex::Regex;

use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};

use super::confined::{
    ChildDirSpec, MAX_TRAVERSAL_DEPTH, WalkBudget, WalkFilter, display_scope_path, open_dir_frame,
    resolve_confined_dir_target, serialized_item_bytes, should_skip_entry, try_descend_dir,
};
use super::error::FsToolError;
use super::schema::{FsDirEntryOutput, FsEntryKindOutput, FsGlobOutput, FsListDirOutput};

pub(super) struct ListDirRequest {
    pub(super) path: String,
    pub(super) max_depth: usize,
    pub(super) filter: WalkFilter,
    pub(super) max_entries: usize,
    pub(super) offset: usize,
    pub(super) max_bytes: usize,
}

pub(super) struct GlobRequest {
    pub(super) path: String,
    pub(super) pattern: String,
    pub(super) matcher: Regex,
    pub(super) filter: WalkFilter,
    pub(super) max_results: usize,
    pub(super) max_bytes: usize,
}

pub(super) fn execute_list_dir(
    scope: &CallerWorkspaceScope,
    req: &ListDirRequest,
) -> Result<FsListDirOutput, FsToolError> {
    let target = resolve_confined_dir_target(scope, &req.path, req.filter.respect_gitignore)?;
    let scope_path = display_scope_path(&req.path);
    let mut gitignore = target.gitignore;
    let mut budget = WalkBudget::new();
    let mut stack = vec![open_dir_frame(
        target.dir,
        target.scope_rel,
        String::new(),
        target.workspace_rel,
        1,
        false,
    )?];

    let mut entries = Vec::new();
    let mut seen_entries = 0_usize;
    let mut used_bytes = 0_usize;
    let mut truncated = false;
    let mut next_offset = None;

    while let Some(frame) = stack.last_mut() {
        let Some(entry) = frame.entries.pop() else {
            if let Some(finished) = stack.pop()
                && finished.pushed_gitignore
            {
                gitignore.pop();
            }
            continue;
        };
        if !budget.record_visit() {
            truncated = true;
            break;
        }
        let Some(entry_name) = entry.name.to_str() else {
            continue;
        };
        let is_dir = entry.kind == ConfinedEntryKind::Directory;
        let entry_workspace_rel = join_rel_paths(&frame.workspace_rel, entry_name);
        if should_skip_entry(
            entry_name,
            &entry_workspace_rel,
            is_dir,
            req.filter,
            &gitignore,
        ) {
            continue;
        }
        let entry_scope_rel = join_rel_paths(&frame.scope_rel, entry_name);
        let entry_target_rel = join_rel_paths(&frame.target_rel, entry_name);

        if seen_entries >= req.offset {
            if entries.len() >= req.max_entries {
                truncated = true;
                next_offset = Some(req.offset.saturating_add(entries.len()));
                break;
            }
            let item = FsDirEntryOutput {
                path: entry_scope_rel.clone(),
                kind: map_entry_kind(entry.kind),
                size_bytes: (entry.kind == ConfinedEntryKind::File).then_some(entry.size_bytes),
            };
            let item_bytes = serialized_item_bytes(&item)?;
            if used_bytes.saturating_add(item_bytes) > req.max_bytes {
                if entries.is_empty() {
                    return Err(FsToolError::MaxBytesTooSmall {
                        max_bytes: req.max_bytes,
                    });
                }
                truncated = true;
                next_offset = Some(req.offset.saturating_add(entries.len()));
                break;
            }
            used_bytes = used_bytes.saturating_add(item_bytes);
            entries.push(item);
        }
        seen_entries = seen_entries.saturating_add(1);

        if is_dir && frame.depth < req.max_depth && frame.depth < MAX_TRAVERSAL_DEPTH {
            let child = ChildDirSpec {
                name: &entry.name,
                scope_rel: entry_scope_rel,
                target_rel: entry_target_rel,
                workspace_rel: entry_workspace_rel,
                depth: frame.depth + 1,
                respect_gitignore: req.filter.respect_gitignore,
            };
            let child_frame = try_descend_dir(&frame.dir, child, &mut gitignore)?;
            if let Some(child_frame) = child_frame {
                stack.push(child_frame);
            }
        }
    }

    Ok(FsListDirOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        entries,
        offset: req.offset,
        truncated: truncated || budget.timed_out || budget.hit_visit_cap,
        next_offset,
        timed_out: budget.timed_out,
    })
}

pub(super) fn execute_glob(
    scope: &CallerWorkspaceScope,
    req: GlobRequest,
) -> Result<FsGlobOutput, FsToolError> {
    let target = resolve_confined_dir_target(scope, &req.path, req.filter.respect_gitignore)?;
    let scope_path = display_scope_path(&req.path);
    let mut gitignore = target.gitignore;
    let mut budget = WalkBudget::new();
    let mut stack = vec![open_dir_frame(
        target.dir,
        target.scope_rel,
        String::new(),
        target.workspace_rel,
        1,
        false,
    )?];

    let mut matches = Vec::new();
    let mut used_bytes = 0_usize;
    let mut truncated = false;

    while let Some(frame) = stack.last_mut() {
        let Some(entry) = frame.entries.pop() else {
            if let Some(finished) = stack.pop()
                && finished.pushed_gitignore
            {
                gitignore.pop();
            }
            continue;
        };
        if !budget.record_visit() {
            truncated = true;
            break;
        }
        let Some(entry_name) = entry.name.to_str() else {
            continue;
        };
        let is_dir = entry.kind == ConfinedEntryKind::Directory;
        let entry_workspace_rel = join_rel_paths(&frame.workspace_rel, entry_name);
        if should_skip_entry(
            entry_name,
            &entry_workspace_rel,
            is_dir,
            req.filter,
            &gitignore,
        ) {
            continue;
        }
        let entry_scope_rel = join_rel_paths(&frame.scope_rel, entry_name);
        let entry_target_rel = join_rel_paths(&frame.target_rel, entry_name);

        match entry.kind {
            ConfinedEntryKind::Directory => {
                if frame.depth < MAX_TRAVERSAL_DEPTH {
                    let child = ChildDirSpec {
                        name: &entry.name,
                        scope_rel: entry_scope_rel,
                        target_rel: entry_target_rel,
                        workspace_rel: entry_workspace_rel,
                        depth: frame.depth + 1,
                        respect_gitignore: req.filter.respect_gitignore,
                    };
                    let child_frame = try_descend_dir(&frame.dir, child, &mut gitignore)?;
                    if let Some(child_frame) = child_frame {
                        stack.push(child_frame);
                    }
                }
            }
            ConfinedEntryKind::File => {
                if req.matcher.is_match(&entry_target_rel) {
                    if matches.len() >= req.max_results {
                        truncated = true;
                        break;
                    }
                    let item_bytes = serialized_item_bytes(&entry_scope_rel)?;
                    if used_bytes.saturating_add(item_bytes) > req.max_bytes {
                        if matches.is_empty() {
                            return Err(FsToolError::MaxBytesTooSmall {
                                max_bytes: req.max_bytes,
                            });
                        }
                        truncated = true;
                        break;
                    }
                    used_bytes = used_bytes.saturating_add(item_bytes);
                    matches.push(entry_scope_rel);
                }
            }
            ConfinedEntryKind::Symlink | ConfinedEntryKind::Other => {}
        }
    }

    Ok(FsGlobOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        pattern: req.pattern,
        matches,
        truncated: truncated || budget.timed_out || budget.hit_visit_cap,
        timed_out: budget.timed_out,
    })
}

const fn map_entry_kind(kind: ConfinedEntryKind) -> FsEntryKindOutput {
    match kind {
        ConfinedEntryKind::Directory => FsEntryKindOutput::Dir,
        ConfinedEntryKind::File => FsEntryKindOutput::File,
        ConfinedEntryKind::Symlink => FsEntryKindOutput::Symlink,
        ConfinedEntryKind::Other => FsEntryKindOutput::Other,
    }
}
