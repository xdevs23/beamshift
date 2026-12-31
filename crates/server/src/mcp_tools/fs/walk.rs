// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsString;

use beamshift_confined_fs::ConfinedEntryKind;
use regex::Regex;

use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};

use super::confined::{
    ChildDirSpec, DirFrame, DirFrameSpec, MAX_TRAVERSAL_DEPTH, WalkBudget, WalkFilter, WalkStats,
    display_scope_path, open_dir_frame, resolve_confined_dir_target, serialized_item_bytes,
    should_skip_entry, try_descend_dir,
};
use super::error::FsToolError;
use super::gitignore::GitignoreStack;
use super::schema::{
    FsDirEntryOutput, FsEntryKindOutput, FsGlobOutput, FsListDirOutput, FsWalkOutcomeFields,
};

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
    pub(super) offset: usize,
    pub(super) max_bytes: usize,
}

struct PageBuffer<T> {
    items: Vec<T>,
    seen: usize,
    used_bytes: usize,
    truncated: bool,
    next_offset: Option<usize>,
}

impl<T: serde::Serialize> PageBuffer<T> {
    const fn new() -> Self {
        Self {
            items: Vec::new(),
            seen: 0,
            used_bytes: 0,
            truncated: false,
            next_offset: None,
        }
    }

    fn push_item(
        &mut self,
        item: T,
        offset: usize,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<bool, FsToolError> {
        if self.seen >= offset {
            if self.items.len() >= max_items {
                self.truncated = true;
                self.next_offset = Some(offset.saturating_add(self.items.len()));
                return Ok(false);
            }
            let item_bytes = serialized_item_bytes(&item)?;
            if self.used_bytes.saturating_add(item_bytes) > max_bytes {
                if self.items.is_empty() {
                    return Err(FsToolError::MaxBytesTooSmall { max_bytes });
                }
                self.truncated = true;
                self.next_offset = Some(offset.saturating_add(self.items.len()));
                return Ok(false);
            }
            self.used_bytes = self.used_bytes.saturating_add(item_bytes);
            self.items.push(item);
        }
        self.seen = self.seen.saturating_add(1);
        Ok(true)
    }

    const fn finalize_next_offset(&mut self, offset: usize, budget: &WalkBudget) {
        if self.next_offset.is_none()
            && (budget.timed_out || budget.hit_visit_cap)
            && !self.items.is_empty()
        {
            self.next_offset = Some(offset.saturating_add(self.items.len()));
        }
    }
}

struct VisibleEntry {
    name: OsString,
    kind: ConfinedEntryKind,
    size_bytes: u64,
    scope_rel: String,
    target_rel: String,
    workspace_rel: String,
    depth: usize,
}

struct WalkCursor {
    stack: Vec<DirFrame>,
    gitignore: GitignoreStack,
    budget: WalkBudget,
    stats: WalkStats,
}

impl WalkCursor {
    fn open(
        scope: &CallerWorkspaceScope,
        path: &str,
        respect_gitignore: bool,
    ) -> Result<Self, FsToolError> {
        let mut budget = WalkBudget::new();
        let mut stats = WalkStats::default();
        let target =
            resolve_confined_dir_target(scope, path, respect_gitignore, &mut budget, &mut stats)?;
        let root_frame = open_dir_frame(
            target.dir,
            DirFrameSpec {
                scope_rel: target.scope_rel,
                target_rel: String::new(),
                workspace_rel: target.workspace_rel,
                depth: 1,
                pushed_gitignore: false,
            },
            &mut budget,
        )?;
        Ok(Self {
            stack: vec![root_frame],
            gitignore: target.gitignore,
            budget,
            stats,
        })
    }

    fn next_visible(&mut self, filter: WalkFilter) -> Option<VisibleEntry> {
        while let Some(frame) = self.stack.last_mut() {
            let Some(entry) = frame.entries.pop() else {
                if let Some(finished) = self.stack.pop()
                    && finished.pushed_gitignore
                {
                    self.gitignore.pop();
                }
                continue;
            };
            if !self.budget.record_visit() {
                return None;
            }
            let Some(entry_name) = entry.name.to_str() else {
                self.stats.record_non_utf8();
                continue;
            };
            let is_dir = entry.kind == ConfinedEntryKind::Directory;
            let workspace_rel = join_rel_paths(&frame.workspace_rel, entry_name);
            if should_skip_entry(entry_name, &workspace_rel, is_dir, filter, &self.gitignore) {
                continue;
            }
            let scope_rel = join_rel_paths(&frame.scope_rel, entry_name);
            let target_rel = join_rel_paths(&frame.target_rel, entry_name);
            return Some(VisibleEntry {
                name: entry.name,
                kind: entry.kind,
                size_bytes: entry.size_bytes,
                scope_rel,
                target_rel,
                workspace_rel,
                depth: frame.depth,
            });
        }
        None
    }

    fn descend(&mut self, entry: VisibleEntry, respect_gitignore: bool) -> Result<(), FsToolError> {
        if entry.depth >= MAX_TRAVERSAL_DEPTH {
            self.stats.record_depth_cap();
            return Ok(());
        }
        let Some(parent_frame) = self.stack.last() else {
            return Ok(());
        };
        let child = ChildDirSpec {
            name: &entry.name,
            scope_rel: entry.scope_rel,
            target_rel: entry.target_rel,
            workspace_rel: entry.workspace_rel,
            depth: entry.depth + 1,
            respect_gitignore,
        };
        let descended = try_descend_dir(
            &parent_frame.dir,
            child,
            &mut self.gitignore,
            &mut self.budget,
            &mut self.stats,
        )?;
        if let Some(child_frame) = descended {
            self.stack.push(child_frame);
        }
        Ok(())
    }

    const fn is_truncated(&self, page_truncated: bool) -> bool {
        page_truncated
            || self.budget.timed_out
            || self.budget.hit_visit_cap
            || self.stats.pruned_by_depth_cap
    }
}

pub(super) fn execute_list_dir(
    scope: &CallerWorkspaceScope,
    req: &ListDirRequest,
) -> Result<FsListDirOutput, FsToolError> {
    let mut cursor = WalkCursor::open(scope, &req.path, req.filter.respect_gitignore)?;
    let scope_path = display_scope_path(&req.path);
    let mut page = PageBuffer::new();

    while let Some(entry) = cursor.next_visible(req.filter) {
        let item = FsDirEntryOutput {
            path: entry.scope_rel.clone(),
            kind: map_entry_kind(entry.kind),
            size_bytes: (entry.kind == ConfinedEntryKind::File).then_some(entry.size_bytes),
        };
        if !page.push_item(item, req.offset, req.max_entries, req.max_bytes)? {
            break;
        }
        if entry.kind == ConfinedEntryKind::Directory && entry.depth < req.max_depth {
            cursor.descend(entry, req.filter.respect_gitignore)?;
            if cursor.budget.timed_out {
                break;
            }
        }
    }

    page.finalize_next_offset(req.offset, &cursor.budget);
    Ok(FsListDirOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        entries: page.items,
        offset: req.offset,
        truncated: cursor.is_truncated(page.truncated),
        next_offset: page.next_offset,
        outcome: FsWalkOutcomeFields::from_walk(&cursor.budget, &cursor.stats),
    })
}

pub(super) fn execute_glob(
    scope: &CallerWorkspaceScope,
    req: GlobRequest,
) -> Result<FsGlobOutput, FsToolError> {
    let mut cursor = WalkCursor::open(scope, &req.path, req.filter.respect_gitignore)?;
    let scope_path = display_scope_path(&req.path);
    let mut page = PageBuffer::new();

    while let Some(entry) = cursor.next_visible(req.filter) {
        match entry.kind {
            ConfinedEntryKind::Directory => {
                cursor.descend(entry, req.filter.respect_gitignore)?;
                if cursor.budget.timed_out {
                    break;
                }
            }
            ConfinedEntryKind::File => {
                if req.matcher.is_match(&entry.target_rel)
                    && !page.push_item(
                        entry.scope_rel,
                        req.offset,
                        req.max_results,
                        req.max_bytes,
                    )?
                {
                    break;
                }
            }
            ConfinedEntryKind::Symlink | ConfinedEntryKind::Other => {}
        }
    }

    page.finalize_next_offset(req.offset, &cursor.budget);
    Ok(FsGlobOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        scope_path,
        pattern: req.pattern,
        matches: page.items,
        offset: req.offset,
        truncated: cursor.is_truncated(page.truncated),
        next_offset: page.next_offset,
        outcome: FsWalkOutcomeFields::from_walk(&cursor.budget, &cursor.stats),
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
