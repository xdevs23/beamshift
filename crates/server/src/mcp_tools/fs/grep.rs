// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::{self, Read};

use beamshift_confined_fs::{ConfinedDir, ConfinedEntryKind};
use regex::Regex;

use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};

use super::confined::{
    ChildDirSpec, DirFrameSpec, MAX_TRAVERSAL_DEPTH, ResolvedDirTarget, ResolvedFsTarget,
    WalkBudget, WalkFilter, WalkStats, display_scope_path, open_dir_frame, resolve_confined_target,
    serialized_item_bytes, should_skip_entry, try_descend_dir,
};
use super::error::FsToolError;
use super::schema::{FsGrepMatchOutput, FsGrepOutput, FsWalkOutcomeFields};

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
    pub(super) offset: usize,
    pub(super) max_bytes: usize,
}

struct GrepAccum {
    matches: Vec<FsGrepMatchOutput>,
    seen_matches: usize,
    files_searched: usize,
    skipped_binary_files: usize,
    skipped_large_files: usize,
    used_bytes: usize,
    truncated: bool,
    next_offset: Option<usize>,
}

impl GrepAccum {
    const fn new() -> Self {
        Self {
            matches: Vec::new(),
            seen_matches: 0,
            files_searched: 0,
            skipped_binary_files: 0,
            skipped_large_files: 0,
            used_bytes: 0,
            truncated: false,
            next_offset: None,
        }
    }
}

struct GrepState {
    budget: WalkBudget,
    stats: WalkStats,
    accum: GrepAccum,
}

struct GrepFileTarget<'a> {
    dir: &'a ConfinedDir,
    file_name: &'a OsStr,
    rel_path: &'a str,
    stat_size_bytes: u64,
}

pub(super) fn execute_grep(
    scope: &CallerWorkspaceScope,
    req: GrepRequest,
) -> Result<FsGrepOutput, FsToolError> {
    let mut state = GrepState {
        budget: WalkBudget::new(),
        stats: WalkStats::default(),
        accum: GrepAccum::new(),
    };
    let target = resolve_confined_target(
        scope,
        &req.path,
        req.filter.respect_gitignore,
        true,
        &mut state.budget,
        &mut state.stats,
    )?;
    let scope_path = display_scope_path(&req.path);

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
                let file_target = GrepFileTarget {
                    dir: &parent_dir,
                    file_name: &file_name,
                    rel_path: &rel_path,
                    stat_size_bytes: size_bytes,
                };
                grep_regular_file(&file_target, &req, &mut state)?;
            }
        }
        ResolvedFsTarget::Dir(dir_target) => {
            grep_directory(dir_target, &req, &mut state)?;
        }
    }

    if state.accum.next_offset.is_none()
        && (state.budget.timed_out || state.budget.hit_visit_cap)
        && !state.accum.matches.is_empty()
    {
        state.accum.next_offset = Some(req.offset.saturating_add(state.accum.matches.len()));
    }

    Ok(FsGrepOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        pattern: req.pattern,
        regex: req.is_regex,
        matches: state.accum.matches,
        offset: req.offset,
        files_searched: state.accum.files_searched,
        skipped_binary_files: state.accum.skipped_binary_files,
        skipped_large_files: state.accum.skipped_large_files,
        truncated: state.accum.truncated
            || state.budget.timed_out
            || state.budget.hit_visit_cap
            || state.stats.pruned_by_depth_cap,
        next_offset: state.accum.next_offset,
        outcome: FsWalkOutcomeFields::from_walk(&state.budget, &state.stats),
    })
}

fn grep_directory(
    target: ResolvedDirTarget,
    req: &GrepRequest,
    state: &mut GrepState,
) -> Result<(), FsToolError> {
    let mut gitignore = target.gitignore;
    let mut stack = vec![open_dir_frame(
        target.dir,
        DirFrameSpec {
            scope_rel: target.scope_rel,
            target_rel: String::new(),
            workspace_rel: target.workspace_rel,
            depth: 1,
            pushed_gitignore: false,
        },
        &mut state.budget,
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
        if !state.budget.record_visit() {
            state.accum.truncated = true;
            break;
        }
        let Some(entry_name) = entry.name.to_str() else {
            state.stats.record_non_utf8();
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
                    let child_frame = try_descend_dir(
                        &frame.dir,
                        child,
                        &mut gitignore,
                        &mut state.budget,
                        &mut state.stats,
                    )?;
                    if state.budget.timed_out {
                        break;
                    }
                    if let Some(child_frame) = child_frame {
                        stack.push(child_frame);
                    }
                } else {
                    state.stats.record_depth_cap();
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
                let file_target = GrepFileTarget {
                    dir: &frame.dir,
                    file_name: &entry.name,
                    rel_path: &entry_scope_rel,
                    stat_size_bytes: entry.size_bytes,
                };
                grep_regular_file(&file_target, req, state)?;
                if state.accum.truncated || state.budget.timed_out {
                    break;
                }
            }
            ConfinedEntryKind::Symlink | ConfinedEntryKind::Other => {}
        }
    }
    Ok(())
}

fn grep_regular_file(
    target: &GrepFileTarget<'_>,
    req: &GrepRequest,
    state: &mut GrepState,
) -> Result<(), FsToolError> {
    if !state.budget.check_deadline() {
        state.accum.truncated = true;
        return Ok(());
    }
    if target.stat_size_bytes > MAX_GREP_FILE_BYTES {
        state.accum.skipped_large_files = state.accum.skipped_large_files.saturating_add(1);
        return Ok(());
    }
    let file = match target.dir.open_regular_file_nofollow(target.file_name) {
        Ok(Some(file)) => file,
        Ok(None) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            state.stats.record_unreadable();
            return Ok(());
        }
        Err(source) => {
            return Err(FsToolError::Io {
                path: target.rel_path.to_owned(),
                source,
            });
        }
    };
    let mut bytes = Vec::new();
    let read_cap = MAX_GREP_FILE_BYTES.saturating_add(1);
    if let Err(source) = file.take(read_cap).read_to_end(&mut bytes) {
        if source.kind() == io::ErrorKind::PermissionDenied {
            state.stats.record_unreadable();
            return Ok(());
        }
        return Err(FsToolError::Io {
            path: target.rel_path.to_owned(),
            source,
        });
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_GREP_FILE_BYTES {
        state.accum.skipped_large_files = state.accum.skipped_large_files.saturating_add(1);
        return Ok(());
    }
    if bytes.contains(&0) {
        state.accum.skipped_binary_files = state.accum.skipped_binary_files.saturating_add(1);
        return Ok(());
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        state.accum.skipped_binary_files = state.accum.skipped_binary_files.saturating_add(1);
        return Ok(());
    };

    state.accum.files_searched = state.accum.files_searched.saturating_add(1);
    for (idx, raw_line) in text.lines().enumerate() {
        if idx.is_multiple_of(64) && !state.budget.check_deadline() {
            state.accum.truncated = true;
            return Ok(());
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !req.matcher.is_match(line) {
            continue;
        }
        if state.accum.seen_matches >= req.offset {
            if state.accum.matches.len() >= req.max_matches {
                state.accum.truncated = true;
                state.accum.next_offset =
                    Some(req.offset.saturating_add(state.accum.matches.len()));
                return Ok(());
            }
            let item = FsGrepMatchOutput {
                path: target.rel_path.to_owned(),
                line_number: idx.saturating_add(1),
                line: truncate_line_utf8(line),
            };
            let item_bytes = serialized_item_bytes(&item)?;
            if state.accum.used_bytes.saturating_add(item_bytes) > req.max_bytes {
                if state.accum.matches.is_empty() {
                    return Err(FsToolError::MaxBytesTooSmall {
                        max_bytes: req.max_bytes,
                    });
                }
                state.accum.truncated = true;
                state.accum.next_offset =
                    Some(req.offset.saturating_add(state.accum.matches.len()));
                return Ok(());
            }
            state.accum.used_bytes = state.accum.used_bytes.saturating_add(item_bytes);
            state.accum.matches.push(item);
        }
        state.accum.seen_matches = state.accum.seen_matches.saturating_add(1);
    }
    if !state.budget.check_deadline() {
        state.accum.truncated = true;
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
