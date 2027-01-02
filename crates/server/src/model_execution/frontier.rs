// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet};

use beamshift_core::ledger::{Block, BlockId, BlockPayload, ModelCapabilityBlock, Role};
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};

#[must_use]
pub fn history_character_count(history: &FoldedHistory) -> u64 {
    let mut total: u64 = 0;
    for prefix in &history.system_prefix {
        total = total.saturating_add(u64::try_from(prefix.chars().count()).unwrap_or(u64::MAX));
    }
    for message in &history.messages {
        for part in &message.parts {
            let chars = match part {
                ContentPart::Text(text) => text.chars().count(),
                ContentPart::ToolUse {
                    call_id,
                    name,
                    input,
                } => call_id.chars().count() + name.chars().count() + input.chars().count(),
                ContentPart::ToolResult {
                    call_id, content, ..
                } => call_id.chars().count() + content.chars().count(),
                ContentPart::MediaReference(reference) => reference.display_name.chars().count(),
                ContentPart::InlineMedia(inline) => inline
                    .display_name
                    .as_deref()
                    .map_or(0, |name| name.chars().count()),
                ContentPart::ReasoningPart(part) => {
                    part.text().map_or(0, |s| s.chars().count())
                        + part.summary().map_or(0, |s| s.chars().count())
                }
            };
            total = total.saturating_add(u64::try_from(chars).unwrap_or(u64::MAX));
        }
    }
    total
}

#[must_use]
pub fn find_unresolved_ledger_tool_calls(blocks: &[Block]) -> BTreeMap<BlockId, String> {
    let mut unresolved: BTreeMap<BlockId, String> = BTreeMap::new();
    let mut resolved_ids: HashSet<BlockId> = HashSet::new();
    for block in blocks {
        match &block.payload {
            BlockPayload::ToolCall { call_id, .. } => {
                let prev = unresolved.insert(block.id, call_id.clone());
                debug_assert!(prev.is_none());
            }
            BlockPayload::ToolResult {
                source_block_id, ..
            }
            | BlockPayload::ToolError {
                source_block_id, ..
            } => {
                resolved_ids.extend([*source_block_id]);
            }
            _ => {}
        }
    }
    unresolved.retain(|block_id, _| !resolved_ids.contains(block_id));
    unresolved
}

pub fn assert_forward_frontier_clean(messages: &[NeutralMessage]) -> Result<(), Vec<String>> {
    let mut open_calls: Vec<String> = Vec::new();
    let mut open_set: HashSet<String> = HashSet::new();

    for message in messages {
        if !open_calls.is_empty() && message.role != Role::Tool {
            return Err(open_calls);
        }
        if message.role == Role::Tool {
            let mut resolved_any = false;
            for part in &message.parts {
                if let ContentPart::ToolResult { call_id, .. } = part {
                    if !open_set.remove(call_id) {
                        return Err(vec![call_id.clone()]);
                    }
                    open_calls.retain(|id| id != call_id);
                    resolved_any = true;
                }
            }
            if !resolved_any {
                return Err(open_calls);
            }
            continue;
        }
        for part in &message.parts {
            match part {
                ContentPart::ToolUse { call_id, .. } => {
                    if message.role != Role::Assistant {
                        return Err(vec![call_id.clone()]);
                    }
                    if open_set.insert(call_id.clone()) {
                        open_calls.push(call_id.clone());
                    }
                }
                ContentPart::ToolResult { call_id, .. } => {
                    return Err(vec![call_id.clone()]);
                }
                ContentPart::Text(_)
                | ContentPart::MediaReference(_)
                | ContentPart::InlineMedia(_)
                | ContentPart::ReasoningPart(_) => {}
            }
        }
    }

    if open_calls.is_empty() {
        Ok(())
    } else {
        Err(open_calls)
    }
}

#[must_use]
pub fn should_stamp_capability_block(blocks: &[Block], candidate: &ModelCapabilityBlock) -> bool {
    let latest = blocks.iter().rev().find_map(|block| match &block.payload {
        BlockPayload::ModelCapability(cap) => Some(cap.as_ref()),
        _ => None,
    });
    latest != Some(candidate)
}
