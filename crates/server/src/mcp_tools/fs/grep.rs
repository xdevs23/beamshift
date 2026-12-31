// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::{self, Read};

use beamshift_confined_fs::{ConfinedDir, ConfinedEntryKind};
use regex::Regex;

use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};

use super::confined::{
    ChildDirSpec, MAX_TRAVERSAL_DEPTH, ResolvedDirTarget, ResolvedFsTarget, WalkBudget, WalkFilter,
    display_scope_path, open_dir_frame, resolve_confined_target, serialized_item_bytes,
    should_skip_entry, try_descend_dir,
};
use super::error::FsToolError;
use super::schema::{FsGrepMatchOutput, FsGrepOutput};

const MAX_GREP_FILE_BYTES: u64 = 1024 * 1024;
const MAX_GREP_LINE_BYTES: usize = 2048;

pub(super) struct GrepRequest {
    pub(super) path: String,
    pub(super) pattern: String,
    pub(super) is_regex: bool,
    pub(super) matcher: Regex,
    pub(super) file_glob: Option<Regex>,
    pub(super) filter: WalkFilter,
    pub(super) max_matches: usize,
    pub(super) max_bytes: usize,
}

struct GrepAccum {
    matches: Vec<FsGrepMatchOutput>,
    files_searched: usize,
    skipped_binary_files: usize,
    skipped_large_files: usize,
    used_bytes: usize,
    truncated: bool,
}

impl GrepAccum {
    const fn new() -> Self {
        Self {
            matches: Vec::new(),
            files_searched: 0,
            skipped_binary_files: 0,
            skipped_large_files: 0,
            used_bytes: 0,
            truncated: false,
        }
    }
}

pub(super) fn execute_grep(
    scope: &CallerWorkspaceScope,
    req: GrepRequest,
) -> Result<FsGrepOutput, FsToolError> {
    let target = resolve_confined_target(scope, &req.path, req.filter.respect_gitignore, true)?;
    let scope_path = display_scope_path(&req.path);
    let mut accum = GrepAccum::new();
    let mut budget = WalkBudget::new();

    match target {
        ResolvedFsTarget::File {
            parent_dir,
            file_name,
            rel_path,
            size_bytes,
        } => {
            let glob_allows = req.file_glob.as_ref().is_none_or(|glob| {
                file_name
                    .to_str()
                    .is_some_and(|name| glob.is_match(name) || glob.is_match(&rel_path))
            });
            if glob_allows {
                grep_regular_file(
                    &parent_dir,
                    &file_name,
                    &rel_path,
                    size_bytes,
                    &req,
                    &mut accum,
                )?;
            }
        }
        ResolvedFsTarget::Dir(dir_target) => {
            grep_directory(dir_target, &req, &mut budget, &mut accum)?;
        }
    }

    Ok(FsGrepOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        pattern: req.pattern,
        regex: req.is_regex,
        matches: accum.matches,
        files_searched: accum.files_searched,
        skipped_binary_files: accum.skipped_binary_files,
        skipped_large_files: accum.skipped_large_files,
        truncated: accum.truncated || budget.timed_out || budget.hit_visit_cap,
        timed_out: budget.timed_out,
    })
}

fn grep_directory(
    target: ResolvedDirTarget,
    req: &GrepRequest,
    budget: &mut WalkBudget,
    accum: &mut GrepAccum,
) -> Result<(), FsToolError> {
    let mut gitignore = target.gitignore;
    let mut stack = vec![open_dir_frame(
        target.dir,
        target.scope_rel,
        String::new(),
        target.workspace_rel,
        1,
        false,
    )?];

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
            accum.truncated = true;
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
                if req
                    .file_glob
                    .as_ref()
                    .is_some_and(|glob| !glob.is_match(&entry_target_rel))
                {
                    continue;
                }
                grep_regular_file(
                    &frame.dir,
                    &entry.name,
                    &entry_scope_rel,
                    entry.size_bytes,
                    req,
                    accum,
                )?;
                if accum.truncated {
                    break;
                }
            }
            ConfinedEntryKind::Symlink | ConfinedEntryKind::Other => {}
        }
    }
    Ok(())
}

fn grep_regular_file(
    dir: &ConfinedDir,
    file_name: &OsStr,
    rel_path: &str,
    stat_size_bytes: u64,
    req: &GrepRequest,
    accum: &mut GrepAccum,
) -> Result<(), FsToolError> {
    if stat_size_bytes > MAX_GREP_FILE_BYTES {
        accum.skipped_large_files = accum.skipped_large_files.saturating_add(1);
        return Ok(());
    }
    let file = match dir.open_regular_file_nofollow(file_name) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
        Err(source) => {
            return Err(FsToolError::Io {
                path: rel_path.to_owned(),
                source,
            });
        }
    };
    let mut bytes = Vec::new();
    let read_cap = MAX_GREP_FILE_BYTES.saturating_add(1);
    if let Err(source) = file.take(read_cap).read_to_end(&mut bytes) {
        if source.kind() == io::ErrorKind::PermissionDenied {
            return Ok(());
        }
        return Err(FsToolError::Io {
            path: rel_path.to_owned(),
            source,
        });
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_GREP_FILE_BYTES {
        accum.skipped_large_files = accum.skipped_large_files.saturating_add(1);
        return Ok(());
    }
    if bytes.contains(&0) {
        accum.skipped_binary_files = accum.skipped_binary_files.saturating_add(1);
        return Ok(());
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        accum.skipped_binary_files = accum.skipped_binary_files.saturating_add(1);
        return Ok(());
    };

    accum.files_searched = accum.files_searched.saturating_add(1);
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !req.matcher.is_match(line) {
            continue;
        }
        if accum.matches.len() >= req.max_matches {
            accum.truncated = true;
            return Ok(());
        }
        let item = FsGrepMatchOutput {
            path: rel_path.to_owned(),
            line_number: idx.saturating_add(1),
            line: truncate_line_utf8(line),
        };
        let item_bytes = serialized_item_bytes(&item)?;
        if accum.used_bytes.saturating_add(item_bytes) > req.max_bytes {
            if accum.matches.is_empty() {
                return Err(FsToolError::MaxBytesTooSmall {
                    max_bytes: req.max_bytes,
                });
            }
            accum.truncated = true;
            return Ok(());
        }
        accum.used_bytes = accum.used_bytes.saturating_add(item_bytes);
        accum.matches.push(item);
    }
    Ok(())
}

fn truncate_line_utf8(line: &str) -> String {
    if line.len() <= MAX_GREP_LINE_BYTES {
        return line.to_owned();
    }
    let mut end = MAX_GREP_LINE_BYTES;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end.saturating_add(3));
    out.push_str(&line[..end]);
    out.push_str("...");
    out
}
