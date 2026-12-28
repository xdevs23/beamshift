// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::ManagerConversationDto;

use crate::chat_role::ChatScope;

pub(super) use super::recency::{
    LocalCalendarBounds, RecencyGroup, classify_recency, conversation_preview,
    conversation_timestamp_ms, conversation_title, current_local_calendar_bounds, format_chat_age,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum FilterMode {
    All,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GuideColumn {
    Empty,
    Trunk,
    BranchLast,
    BranchHasNext,
}

impl GuideColumn {
    #[must_use]
    pub(super) const fn class_name(self) -> &'static str {
        match self {
            Self::Empty => "relative w-[20px] flex-none",
            Self::Trunk => {
                "relative w-[20px] flex-none before:content-[''] before:absolute before:left-[9px] before:inset-y-0 before:w-px before:bg-dock-tree-line"
            }
            Self::BranchLast => {
                "relative w-[20px] flex-none before:content-[''] before:absolute before:left-[9px] before:top-0 before:w-[9px] before:h-[22px] before:border-l before:border-b before:border-dock-tree-line before:rounded-bl-[6px]"
            }
            Self::BranchHasNext => {
                "relative w-[20px] flex-none before:content-[''] before:absolute before:left-[9px] before:top-0 before:w-[9px] before:h-[22px] before:border-l before:border-b before:border-dock-tree-line before:rounded-bl-[6px] after:content-[''] after:absolute after:left-[9px] after:top-[16px] after:bottom-0 after:w-px after:bg-dock-tree-line"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TreeEntry {
    pub(super) conversation: ManagerConversationDto,
    pub(super) effective_parent_id: Option<i64>,
    pub(super) guides: Vec<GuideColumn>,
    pub(super) is_unread: bool,
    pub(super) has_forked_children: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GroupedTree {
    pub(super) group: RecencyGroup,
    pub(super) items: Vec<TreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityFingerprint {
    last_activity_at: i64,
    last_processed_block_id: i64,
    preview: String,
    was_running: bool,
}

impl ActivityFingerprint {
    fn from_conversation(conv: &ManagerConversationDto) -> Self {
        Self {
            last_activity_at: conversation_timestamp_ms(conv),
            last_processed_block_id: conv.last_processed_block_id,
            preview: conv.preview.clone(),
            was_running: conv.is_running,
        }
    }

    fn has_new_activity(&self, next: &Self) -> bool {
        self.last_activity_at != next.last_activity_at
            || self.last_processed_block_id != next.last_processed_block_id
            || self.preview != next.preview
            || (self.was_running && !next.was_running)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct UnreadTracker {
    scope: Option<ChatScope>,
    initialized: bool,
    seen: HashMap<i64, ActivityFingerprint>,
    unread: HashSet<i64>,
}

impl UnreadTracker {
    pub(super) fn reset_for_scope(&mut self, scope: Option<&ChatScope>) {
        self.scope = scope.cloned();
        self.initialized = false;
        self.seen.clear();
        self.unread.clear();
    }

    pub(super) fn observe_snapshot(
        &mut self,
        scope: Option<&ChatScope>,
        conversations: &[ManagerConversationDto],
        active_id: Option<i64>,
        hidden_ids: &HashSet<i64>,
    ) -> bool {
        if self.scope.as_ref() != scope {
            self.reset_for_scope(scope);
        }
        let prev_unread = self.unread.clone();
        let present_ids: HashSet<i64> = conversations.iter().map(|conv| conv.id).collect();
        self.seen.retain(|id, _| present_ids.contains(id));
        self.unread
            .retain(|id| present_ids.contains(id) && !hidden_ids.contains(id));

        if !self.initialized {
            self.seen.extend(
                conversations
                    .iter()
                    .map(|conv| (conv.id, ActivityFingerprint::from_conversation(conv))),
            );
            self.initialized = true;
            return self.unread != prev_unread;
        }

        for conv in conversations {
            let next_fp = ActivityFingerprint::from_conversation(conv);
            if active_id == Some(conv.id) || hidden_ids.contains(&conv.id) {
                self.unread.retain(|&id| id != conv.id);
                self.seen.extend([(conv.id, next_fp)]);
                continue;
            }
            match self.seen.get(&conv.id) {
                Some(prev_fp) => {
                    if prev_fp.has_new_activity(&next_fp) {
                        self.unread.extend([conv.id]);
                    }
                }
                None => {
                    if !conv.preview.trim().is_empty() || conv.last_processed_block_id > 0 {
                        self.unread.extend([conv.id]);
                    }
                }
            }
            self.seen.extend([(conv.id, next_fp)]);
        }

        self.unread != prev_unread
    }

    pub(super) fn mark_read(&mut self, conv_id: i64) -> bool {
        self.unread.remove(&conv_id)
    }

    pub(super) fn forget(&mut self, conv_id: i64) -> bool {
        drop(self.seen.remove(&conv_id));
        self.unread.remove(&conv_id)
    }

    #[must_use]
    pub(super) fn unread_ids(&self) -> &HashSet<i64> {
        &self.unread
    }
}

#[must_use]
pub(super) fn matches_search_query(conv: &ManagerConversationDto, query: &str) -> bool {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let needle = trimmed.to_lowercase();
    let id_label = format!("#{}", conv.id);
    if id_label.contains(&needle) {
        return true;
    }
    if conversation_title(conv).to_lowercase().contains(&needle) {
        return true;
    }
    conv.preview.to_lowercase().contains(&needle)
}

#[must_use]
pub(super) fn resolve_effective_parent(
    conv_id: i64,
    by_id: &HashMap<i64, &ManagerConversationDto>,
    hidden_ids: &HashSet<i64>,
    included_ids: &HashSet<i64>,
) -> Option<i64> {
    let mut visited = HashSet::from([conv_id]);
    let mut cursor = by_id.get(&conv_id).and_then(|conv| conv.parent_id);
    while let Some(pid) = cursor {
        if !visited.insert(pid) {
            return None;
        }
        if !hidden_ids.contains(&pid) && included_ids.contains(&pid) {
            return Some(pid);
        }
        cursor = by_id.get(&pid).and_then(|parent| parent.parent_id);
    }
    None
}

#[must_use]
pub(super) fn visible_effective_parent(
    conversations: &[ManagerConversationDto],
    hidden_ids: &HashSet<i64>,
    conv_id: i64,
) -> Option<i64> {
    let by_id: HashMap<i64, &ManagerConversationDto> =
        conversations.iter().map(|conv| (conv.id, conv)).collect();
    let included_ids: HashSet<i64> = conversations
        .iter()
        .filter(|conv| !hidden_ids.contains(&conv.id))
        .map(|conv| conv.id)
        .collect();
    resolve_effective_parent(conv_id, &by_id, hidden_ids, &included_ids)
}

#[must_use]
pub(super) fn build_grouped_tree(
    conversations: &[ManagerConversationDto],
    hidden_ids: &HashSet<i64>,
    unread_ids: &HashSet<i64>,
    filter_mode: FilterMode,
    search_query: &str,
    bounds: Option<LocalCalendarBounds>,
) -> Vec<GroupedTree> {
    let by_id: HashMap<i64, &ManagerConversationDto> =
        conversations.iter().map(|conv| (conv.id, conv)).collect();
    let all_visible_ids: HashSet<i64> = conversations
        .iter()
        .filter(|conv| !hidden_ids.contains(&conv.id))
        .map(|conv| conv.id)
        .collect();
    let parents_with_children: HashSet<i64> = conversations
        .iter()
        .filter(|conv| !hidden_ids.contains(&conv.id))
        .filter_map(|conv| resolve_effective_parent(conv.id, &by_id, hidden_ids, &all_visible_ids))
        .collect();
    let visible: Vec<&ManagerConversationDto> = conversations
        .iter()
        .filter(|conv| !hidden_ids.contains(&conv.id))
        .filter(|conv| match filter_mode {
            FilterMode::All => true,
            FilterMode::Active => conv.is_running || unread_ids.contains(&conv.id),
        })
        .filter(|conv| matches_search_query(conv, search_query))
        .collect();
    let included_ids: HashSet<i64> = visible.iter().map(|conv| conv.id).collect();

    let mut effective_parents: HashMap<i64, Option<i64>> = HashMap::with_capacity(visible.len());
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut roots: Vec<i64> = Vec::new();
    for conv in &visible {
        let parent = resolve_effective_parent(conv.id, &by_id, hidden_ids, &included_ids);
        effective_parents.extend([(conv.id, parent)]);
        match parent {
            Some(pid) => children.entry(pid).or_default().push(conv.id),
            None => roots.push(conv.id),
        }
    }

    let mut subtree_latest: HashMap<i64, i64> = HashMap::with_capacity(visible.len());
    for &root_id in &roots {
        populate_subtree_latest(root_id, &by_id, &children, &mut subtree_latest);
    }

    let sort_desc = |ids: &mut Vec<i64>| {
        ids.sort_by(|left, right| {
            let left_ts = subtree_latest.get(left).copied().unwrap_or(0);
            let right_ts = subtree_latest.get(right).copied().unwrap_or(0);
            right_ts.cmp(&left_ts).then_with(|| right.cmp(left))
        });
    };
    sort_desc(&mut roots);
    for child_list in children.values_mut() {
        sort_desc(child_list);
    }

    let mut grouped = Vec::new();
    for group in RecencyGroup::ORDERED {
        let group_roots: Vec<i64> = roots
            .iter()
            .copied()
            .filter(|root_id| {
                let ts = subtree_latest.get(root_id).copied().unwrap_or(0);
                classify_recency(ts, bounds) == group
            })
            .collect();
        if group_roots.is_empty() {
            continue;
        }
        let walk_ctx = TreeWalkCtx {
            by_id: &by_id,
            effective_parents: &effective_parents,
            children: &children,
            parents_with_children: &parents_with_children,
            unread_ids,
        };
        let mut items = Vec::new();
        for root_id in group_roots {
            walk_tree(root_id, &[], &walk_ctx, &mut items);
        }
        grouped.push(GroupedTree { group, items });
    }
    grouped
}

fn populate_subtree_latest(
    node_id: i64,
    by_id: &HashMap<i64, &ManagerConversationDto>,
    children: &HashMap<i64, Vec<i64>>,
    memo: &mut HashMap<i64, i64>,
) {
    if memo.contains_key(&node_id) {
        return;
    }
    let mut latest = by_id
        .get(&node_id)
        .map_or(0, |conv| conversation_timestamp_ms(conv));
    if let Some(kids) = children.get(&node_id) {
        for &kid in kids {
            populate_subtree_latest(kid, by_id, children, memo);
            if let Some(&kid_latest) = memo.get(&kid) {
                latest = latest.max(kid_latest);
            }
        }
    }
    memo.extend([(node_id, latest)]);
}

struct TreeWalkCtx<'a> {
    by_id: &'a HashMap<i64, &'a ManagerConversationDto>,
    effective_parents: &'a HashMap<i64, Option<i64>>,
    children: &'a HashMap<i64, Vec<i64>>,
    parents_with_children: &'a HashSet<i64>,
    unread_ids: &'a HashSet<i64>,
}

fn walk_tree(
    node_id: i64,
    ancestor_has_next: &[bool],
    ctx: &TreeWalkCtx<'_>,
    out: &mut Vec<TreeEntry>,
) {
    let Some(conv) = ctx.by_id.get(&node_id) else {
        return;
    };
    let guides: Vec<GuideColumn> = ancestor_has_next
        .iter()
        .enumerate()
        .map(|(idx, &has_next)| {
            if idx + 1 == ancestor_has_next.len() {
                if has_next {
                    GuideColumn::BranchHasNext
                } else {
                    GuideColumn::BranchLast
                }
            } else if has_next {
                GuideColumn::Trunk
            } else {
                GuideColumn::Empty
            }
        })
        .collect();
    out.push(TreeEntry {
        conversation: (*conv).clone(),
        effective_parent_id: ctx.effective_parents.get(&node_id).copied().flatten(),
        guides,
        is_unread: ctx.unread_ids.contains(&node_id),
        has_forked_children: ctx.parents_with_children.contains(&node_id),
    });
    if let Some(kids) = ctx.children.get(&node_id) {
        let count = kids.len();
        for (idx, &kid_id) in kids.iter().enumerate() {
            let mut next_ancestors = ancestor_has_next.to_vec();
            next_ancestors.push(idx + 1 < count);
            walk_tree(kid_id, &next_ancestors, ctx, out);
        }
    }
}

#[must_use]
pub(super) fn flatten_tree_ids(groups: &[GroupedTree]) -> Vec<i64> {
    groups
        .iter()
        .flat_map(|group| group.items.iter().map(|entry| entry.conversation.id))
        .collect()
}

#[must_use]
pub(super) fn pick_next_active_after_delete(ordered_ids: &[i64], deleted_id: i64) -> Option<i64> {
    let pos = ordered_ids.iter().position(|&id| id == deleted_id)?;
    ordered_ids.get(pos + 1).copied().or_else(|| {
        pos.checked_sub(1)
            .and_then(|prev| ordered_ids.get(prev).copied())
    })
}
