// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_core::ledger::{BlockId, Role};
use beamshift_core::llm::ReasoningOrigin;

use crate::projection::{
    ContentPart, HistoryPartFilter, LlmProjection, ProjectionBlock, content_part_char_count,
    projection_order,
};

use super::outcome::{CompactionCutLimits, CompactionCutOutcome, NoCutReason};
use super::threshold::{VERBATIM_SHARE_DENOMINATOR, VERBATIM_SHARE_NUMERATOR};

struct ProjectedEntry {
    block_id: BlockId,
    effective_pos: i64,
    item: LlmProjection,
}

struct CutScan {
    stripped_origins: HashSet<ReasoningOrigin>,
    latest_announcement: HashMap<String, usize>,
    governing: Option<(BlockId, i64, u64)>,
    last_turn_index: HashMap<String, usize>,
    protect_from_idx: Option<usize>,
    protect_min_pos: Option<i64>,
}

fn collect_projected<B: ProjectionBlock>(
    blocks: &[B],
    project: impl Fn(&B) -> Option<LlmProjection>,
) -> (HashMap<BlockId, i64>, Vec<ProjectedEntry>) {
    let ordered = projection_order(blocks);
    let mut block_positions = HashMap::with_capacity(ordered.len());
    let mut projected = Vec::with_capacity(ordered.len());
    for block in ordered {
        let block_id = block.block_id();
        let effective_pos = block
            .projection_position()
            .unwrap_or_else(|| block_id.as_i64());
        block_positions.extend([(block_id, effective_pos)]);
        if let Some(item) = project(block) {
            projected.push(ProjectedEntry {
                block_id,
                effective_pos,
                item,
            });
        }
    }
    (block_positions, projected)
}

fn scan_for_cut(projected: &[ProjectedEntry], block_positions: &HashMap<BlockId, i64>) -> CutScan {
    let mut stripped_origins: HashSet<ReasoningOrigin> = HashSet::new();
    let mut latest_announcement: HashMap<String, usize> = HashMap::new();
    let mut governing: Option<(BlockId, i64, u64)> = None;
    let mut first_turn_index: HashMap<String, usize> = HashMap::new();
    let mut last_turn_index: HashMap<String, usize> = HashMap::new();
    let mut newest_assistant_idx: Option<usize> = None;

    for (idx, entry) in projected.iter().enumerate() {
        match &entry.item {
            LlmProjection::HistoryPartFilter(HistoryPartFilter::StripReasoningOrigin(origin)) => {
                stripped_origins.extend([origin.clone()]);
            }
            LlmProjection::SystemPrefixContribution {
                announced_state: Some(state_key),
                ..
            }
            | LlmProjection::NeutralMessage {
                announced_state: Some(state_key),
                ..
            } => {
                latest_announcement.extend([(state_key.clone(), idx)]);
            }
            LlmProjection::HistoryCompaction { cut, summary } => {
                let cut_pos = block_positions
                    .get(cut)
                    .copied()
                    .unwrap_or_else(|| cut.as_i64());
                let replace = governing
                    .as_ref()
                    .is_none_or(|(_, prev_cut_pos, _)| cut_pos >= *prev_cut_pos);
                if replace {
                    let summary_chars = u64::try_from(summary.chars().count()).unwrap_or(u64::MAX);
                    governing = Some((*cut, cut_pos, summary_chars));
                }
            }
            LlmProjection::TurnContribution { response_id, .. } => {
                if !first_turn_index.contains_key(response_id) {
                    first_turn_index.extend([(response_id.clone(), idx)]);
                }
                last_turn_index.extend([(response_id.clone(), idx)]);
                newest_assistant_idx = Some(idx);
            }
            LlmProjection::NeutralMessage {
                role: Role::Assistant,
                announced_state: None,
                ..
            } => {
                newest_assistant_idx = Some(idx);
            }
            LlmProjection::SystemPrefixContribution {
                announced_state: None,
                ..
            }
            | LlmProjection::NeutralMessage {
                role: Role::System | Role::User | Role::Tool,
                announced_state: None,
                ..
            } => {}
        }
    }

    let protect_from_idx = newest_assistant_idx.map(|last_idx| match &projected[last_idx].item {
        LlmProjection::TurnContribution { response_id, .. } => first_turn_index
            .get(response_id)
            .copied()
            .unwrap_or(last_idx),
        _ => last_idx,
    });
    let protect_min_pos = protect_from_idx.and_then(|start| {
        projected
            .iter()
            .skip(start)
            .map(|entry| entry.effective_pos)
            .min()
    });

    CutScan {
        stripped_origins,
        latest_announcement,
        governing,
        last_turn_index,
        protect_from_idx,
        protect_min_pos,
    }
}

fn is_stripped(part: &ContentPart, stripped_origins: &HashSet<ReasoningOrigin>) -> bool {
    matches!(
        part,
        ContentPart::ReasoningPart(reasoning) if stripped_origins.contains(reasoning.origin())
    )
}

fn parts_char_count(parts: &[ContentPart], stripped_origins: &HashSet<ReasoningOrigin>) -> u64 {
    let mut total: u64 = 0;
    for part in parts {
        if !is_stripped(part, stripped_origins) {
            total = total.saturating_add(content_part_char_count(part));
        }
    }
    total
}

fn item_char_count(item: &LlmProjection, stripped_origins: &HashSet<ReasoningOrigin>) -> u64 {
    match item {
        LlmProjection::SystemPrefixContribution { content, .. } => {
            u64::try_from(content.chars().count()).unwrap_or(u64::MAX)
        }
        LlmProjection::NeutralMessage { parts, .. } => parts_char_count(parts, stripped_origins),
        LlmProjection::TurnContribution { parts, .. } => {
            let mut total: u64 = 0;
            for turn_part in parts {
                if !is_stripped(&turn_part.part, stripped_origins) {
                    total = total.saturating_add(content_part_char_count(&turn_part.part));
                }
            }
            total
        }
        LlmProjection::HistoryPartFilter(_) | LlmProjection::HistoryCompaction { .. } => 0,
    }
}

fn is_retained_announcement(
    idx: usize,
    item: &LlmProjection,
    latest_announcement: &HashMap<String, usize>,
) -> bool {
    let key = match item {
        LlmProjection::SystemPrefixContribution {
            announced_state, ..
        }
        | LlmProjection::NeutralMessage {
            announced_state, ..
        } => announced_state.as_deref(),
        LlmProjection::TurnContribution { .. }
        | LlmProjection::HistoryPartFilter(_)
        | LlmProjection::HistoryCompaction { .. } => None,
    };
    key.is_some_and(|state_key| latest_announcement.get(state_key) == Some(&idx))
}

fn update_tool_balance(item: &LlmProjection, open_calls: &mut HashMap<String, usize>) {
    match item {
        LlmProjection::NeutralMessage { parts, .. } => {
            for part in parts {
                apply_part_tool_balance(part, open_calls);
            }
        }
        LlmProjection::TurnContribution { parts, .. } => {
            for turn_part in parts {
                apply_part_tool_balance(&turn_part.part, open_calls);
            }
        }
        LlmProjection::SystemPrefixContribution { .. }
        | LlmProjection::HistoryPartFilter(_)
        | LlmProjection::HistoryCompaction { .. } => {}
    }
}

fn apply_part_tool_balance(part: &ContentPart, open_calls: &mut HashMap<String, usize>) {
    match part {
        ContentPart::ToolUse { call_id, .. } => {
            let count = open_calls.entry(call_id.clone()).or_insert(0);
            *count = count.saturating_add(1);
        }
        ContentPart::ToolResult { call_id, .. } => {
            if let Some(count) = open_calls.get_mut(call_id) {
                if *count <= 1 {
                    let removed = open_calls.remove(call_id);
                    debug_assert!(removed.is_some());
                } else {
                    *count -= 1;
                }
            }
        }
        ContentPart::Text(_)
        | ContentPart::MediaReference(_)
        | ContentPart::InlineMedia(_)
        | ContentPart::ReasoningPart(_) => {}
    }
}

#[derive(Debug, Clone, Copy)]
struct CutCandidate {
    cut_block_id: BlockId,
    leaving_chars: u64,
    remaining_chars: u64,
}

#[derive(Debug, Clone, Copy)]
struct ClassifiedItem {
    in_conversation: bool,
    retained: bool,
    pre_gov_dropped: bool,
    char_len: u64,
}

fn classify_items(projected: &[ProjectedEntry], scan: &CutScan) -> (Vec<ClassifiedItem>, u64) {
    let gov_pos = scan.governing.map(|(_, pos, _)| pos);
    let mut prefix_sealed = false;
    let mut classified = Vec::with_capacity(projected.len());
    let mut total_active_chars = scan.governing.map_or(0, |(_, _, summary_len)| summary_len);

    for (idx, entry) in projected.iter().enumerate() {
        let is_meta = matches!(
            entry.item,
            LlmProjection::HistoryPartFilter(_) | LlmProjection::HistoryCompaction { .. }
        );
        if is_meta {
            classified.push(ClassifiedItem {
                in_conversation: false,
                retained: false,
                pre_gov_dropped: false,
                char_len: 0,
            });
            continue;
        }
        if matches!(entry.item, LlmProjection::SystemPrefixContribution { .. }) && !prefix_sealed {
            classified.push(ClassifiedItem {
                in_conversation: false,
                retained: false,
                pre_gov_dropped: false,
                char_len: 0,
            });
            continue;
        }
        prefix_sealed = true;
        let retained = is_retained_announcement(idx, &entry.item, &scan.latest_announcement);
        let pre_gov = gov_pos.is_some_and(|gp| entry.effective_pos <= gp);
        let pre_gov_dropped = pre_gov && !retained;
        let char_len = if pre_gov_dropped {
            0
        } else {
            item_char_count(&entry.item, &scan.stripped_origins)
        };
        if !pre_gov_dropped {
            total_active_chars = total_active_chars.saturating_add(char_len);
        }
        classified.push(ClassifiedItem {
            in_conversation: true,
            retained,
            pre_gov_dropped,
            char_len,
        });
    }

    (classified, total_active_chars)
}

fn collect_candidates(
    projected: &[ProjectedEntry],
    classified: &[ClassifiedItem],
    scan: &CutScan,
    total_active_chars: u64,
    protect_from_idx: usize,
) -> Vec<CutCandidate> {
    let gov_pos = scan.governing.map(|(_, pos, _)| pos);
    let mut leaving_chars = scan.governing.map_or(0, |(_, _, summary_len)| summary_len);
    let mut leaving_items: usize = 0;
    let mut open_calls: HashMap<String, usize> = HashMap::new();
    let mut open_responses: HashSet<String> = HashSet::new();
    let mut candidates = Vec::new();
    let mut saw_conversation = false;

    for (idx, (entry, info)) in projected.iter().zip(classified.iter()).enumerate() {
        if info.in_conversation {
            saw_conversation = true;
            if !info.pre_gov_dropped {
                update_tool_balance(&entry.item, &mut open_calls);
                if let LlmProjection::TurnContribution { response_id, .. } = &entry.item {
                    if scan
                        .last_turn_index
                        .get(response_id)
                        .is_some_and(|&last_idx| last_idx > idx)
                    {
                        open_responses.extend([response_id.clone()]);
                    } else {
                        open_responses.retain(|active| active != response_id);
                    }
                }
                if !info.retained {
                    leaving_chars = leaving_chars.saturating_add(info.char_len);
                    leaving_items = leaving_items.saturating_add(1);
                }
            }
        }

        if idx >= protect_from_idx {
            break;
        }
        if !saw_conversation || leaving_items == 0 {
            continue;
        }
        if gov_pos.is_some_and(|gp| entry.effective_pos <= gp) {
            continue;
        }
        if scan
            .protect_min_pos
            .is_some_and(|min_pos| entry.effective_pos >= min_pos)
        {
            continue;
        }
        let next_same_pos = projected
            .get(idx + 1)
            .is_some_and(|next| next.effective_pos <= entry.effective_pos);
        if next_same_pos {
            continue;
        }
        if !open_calls.is_empty() || !open_responses.is_empty() {
            continue;
        }

        let remaining_chars = total_active_chars.saturating_sub(leaving_chars);
        candidates.push(CutCandidate {
            cut_block_id: entry.block_id,
            leaving_chars,
            remaining_chars,
        });
    }

    candidates
}

#[must_use]
pub fn governing_cut<B: ProjectionBlock>(
    blocks: &[B],
    project: impl Fn(&B) -> Option<LlmProjection>,
) -> Option<BlockId> {
    let (block_positions, projected) = collect_projected(blocks, project);
    let scan = scan_for_cut(&projected, &block_positions);
    scan.governing.map(|(cut_id, _, _)| cut_id)
}

#[must_use]
pub fn compaction_cut<B: ProjectionBlock>(
    blocks: &[B],
    project: impl Fn(&B) -> Option<LlmProjection>,
    limits: CompactionCutLimits,
) -> CompactionCutOutcome {
    let (block_positions, projected) = collect_projected(blocks, project);
    let scan = scan_for_cut(&projected, &block_positions);
    let Some(protect_from_idx) = scan.protect_from_idx else {
        return CompactionCutOutcome::NoCut {
            reason: NoCutReason::NoAssistantTurn,
        };
    };

    let (classified, total_active_chars) = classify_items(&projected, &scan);
    let candidates = collect_candidates(
        &projected,
        &classified,
        &scan,
        total_active_chars,
        protect_from_idx,
    );
    if candidates.is_empty() {
        return CompactionCutOutcome::NoCut {
            reason: NoCutReason::NoSafeBoundary,
        };
    }

    let covered_ok: Vec<CutCandidate> = candidates
        .into_iter()
        .filter(|candidate| {
            limits
                .covered_limit
                .is_none_or(|limit| candidate.leaving_chars <= limit)
        })
        .collect();
    if covered_ok.is_empty() {
        return CompactionCutOutcome::NoCut {
            reason: NoCutReason::ExceedsCoveredLimit,
        };
    }

    let feasible: Vec<CutCandidate> = covered_ok
        .into_iter()
        .filter(|candidate| {
            limits
                .remaining_limit
                .is_none_or(|limit| candidate.remaining_chars <= limit)
        })
        .collect();
    if feasible.is_empty() {
        return CompactionCutOutcome::NoCut {
            reason: NoCutReason::ExceedsRemainingLimit,
        };
    }

    let target_remaining = u64::try_from(
        u128::from(total_active_chars).saturating_mul(u128::from(VERBATIM_SHARE_NUMERATOR))
            / u128::from(VERBATIM_SHARE_DENOMINATOR),
    )
    .unwrap_or(u64::MAX);

    let mut best = feasible[0];
    for candidate in feasible.into_iter().skip(1) {
        let cand_diff = candidate.remaining_chars.abs_diff(target_remaining);
        let best_diff = best.remaining_chars.abs_diff(target_remaining);
        if cand_diff < best_diff
            || (cand_diff == best_diff && candidate.remaining_chars > best.remaining_chars)
        {
            best = candidate;
        }
    }

    CompactionCutOutcome::Cut {
        cut_block_id: best.cut_block_id,
        leaving_chars: best.leaving_chars,
        remaining_chars: best.remaining_chars,
    }
}
