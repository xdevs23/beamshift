// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_core::ledger::{Block, BlockId, Role};
use beamshift_core::llm::ReasoningOrigin;

use super::parts::{ContentPart, content_part_char_count};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnPart {
    pub output_position: Option<u32>,
    pub part: ContentPart,
}

impl TurnPart {
    #[must_use]
    pub const fn effective_output_position(&self) -> Option<u32> {
        if self.output_position.is_some() {
            return self.output_position;
        }
        match &self.part {
            ContentPart::ReasoningPart(reasoning) => reasoning.output_position(),
            ContentPart::Text(_)
            | ContentPart::ToolUse { .. }
            | ContentPart::ToolResult { .. }
            | ContentPart::MediaReference(_)
            | ContentPart::InlineMedia(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryPartFilter {
    StripReasoningOrigin(ReasoningOrigin),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmProjection {
    SystemPrefixContribution {
        content: String,
        announced_state: Option<String>,
    },
    NeutralMessage {
        role: Role,
        parts: Vec<ContentPart>,
        announced_state: Option<String>,
    },
    TurnContribution {
        response_id: String,
        parts: Vec<TurnPart>,
    },
    HistoryPartFilter(HistoryPartFilter),
    HistoryCompaction {
        cut: BlockId,
        summary: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeutralMessage {
    pub role: Role,
    pub parts: Vec<ContentPart>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FoldedHistory {
    pub system_prefix: Vec<String>,
    pub messages: Vec<NeutralMessage>,
    pub active_compaction_cut: Option<BlockId>,
}

pub trait ProjectionBlock {
    fn block_id(&self) -> BlockId;

    fn projection_position(&self) -> Option<i64> {
        None
    }
}

impl ProjectionBlock for Block {
    fn block_id(&self) -> BlockId {
        self.id
    }
}

#[must_use]
pub fn projection_order<B: ProjectionBlock>(blocks: &[B]) -> Vec<&B> {
    let has_custom_positions = blocks
        .iter()
        .any(|block| block.projection_position().is_some());
    if !has_custom_positions {
        return blocks.iter().collect();
    }
    let mut indexed: Vec<(i64, usize, &B)> = blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let key = block
                .projection_position()
                .unwrap_or_else(|| block.block_id().as_i64());
            (key, index, block)
        })
        .collect();
    indexed.sort_by_key(|&(key, index, _)| (key, index));
    indexed.into_iter().map(|(_, _, block)| block).collect()
}

enum MessageSlot {
    Direct(NeutralMessage),
    Turn(Vec<(Option<u32>, usize, ContentPart)>),
}

struct HistoryScan {
    stripped_origins: HashSet<ReasoningOrigin>,
    latest_announcement: HashMap<String, usize>,
    active_compaction: Option<(BlockId, i64, String)>,
}

fn scan_history(
    projected: &[(i64, LlmProjection)],
    block_positions: &HashMap<BlockId, i64>,
) -> HistoryScan {
    let mut stripped_origins: HashSet<ReasoningOrigin> = HashSet::new();
    let mut latest_announcement: HashMap<String, usize> = HashMap::new();
    let mut active_compaction: Option<(BlockId, i64, String)> = None;

    for (idx, (_, item)) in projected.iter().enumerate() {
        match item {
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
                let replace = active_compaction
                    .as_ref()
                    .is_none_or(|(_, prev_cut_pos, _)| cut_pos >= *prev_cut_pos);
                if replace {
                    active_compaction = Some((*cut, cut_pos, summary.clone()));
                }
            }
            LlmProjection::SystemPrefixContribution {
                announced_state: None,
                ..
            }
            | LlmProjection::NeutralMessage {
                announced_state: None,
                ..
            }
            | LlmProjection::TurnContribution { .. } => {}
        }
    }

    HistoryScan {
        stripped_origins,
        latest_announcement,
        active_compaction,
    }
}

fn should_strip_part(part: &ContentPart, stripped_origins: &HashSet<ReasoningOrigin>) -> bool {
    match part {
        ContentPart::ReasoningPart(reasoning) => stripped_origins.contains(reasoning.origin()),
        ContentPart::Text(_)
        | ContentPart::ToolUse { .. }
        | ContentPart::ToolResult { .. }
        | ContentPart::MediaReference(_)
        | ContentPart::InlineMedia(_) => false,
    }
}

fn emit_compaction_summary_if_pending(
    active_compaction: Option<(i64, &str)>,
    compaction_emitted: &mut bool,
    slots: &mut Vec<MessageSlot>,
) {
    if let Some((_, summary)) = active_compaction
        && !*compaction_emitted
    {
        slots.push(MessageSlot::Direct(NeutralMessage {
            role: Role::System,
            parts: vec![ContentPart::Text(summary.to_owned())],
        }));
        *compaction_emitted = true;
    }
}

fn should_retain_pre_cut(
    idx: usize,
    announced_state: Option<&str>,
    latest_announcement: &HashMap<String, usize>,
) -> bool {
    announced_state.is_some_and(|key| latest_announcement.get(key) == Some(&idx))
}

fn finalize_slots(slots: Vec<MessageSlot>) -> Vec<NeutralMessage> {
    let mut messages: Vec<NeutralMessage> = Vec::with_capacity(slots.len());
    for slot in slots {
        match slot {
            MessageSlot::Direct(message) => messages.push(message),
            MessageSlot::Turn(mut items) => {
                items.sort_by_key(|&(pos, seq, _)| (pos.unwrap_or(u32::MAX), seq));
                let parts: Vec<ContentPart> = items.into_iter().map(|(_, _, part)| part).collect();
                if !parts.is_empty() {
                    messages.push(NeutralMessage {
                        role: Role::Assistant,
                        parts,
                    });
                }
            }
        }
    }
    messages
}

fn append_turn_contribution(
    response_id: String,
    parts: Vec<TurnPart>,
    stripped_origins: &HashSet<ReasoningOrigin>,
    arrival_seq: &mut usize,
    turn_slots: &mut HashMap<String, usize>,
    slots: &mut Vec<MessageSlot>,
) {
    let surviving: Vec<(Option<u32>, usize, ContentPart)> = parts
        .into_iter()
        .filter(|item| !should_strip_part(&item.part, stripped_origins))
        .map(|item| {
            let pos = item.effective_output_position();
            let seq = *arrival_seq;
            *arrival_seq += 1;
            (pos, seq, item.part)
        })
        .collect();
    if let Some(&slot_index) = turn_slots.get(&response_id) {
        if let Some(MessageSlot::Turn(existing)) = slots.get_mut(slot_index) {
            existing.extend(surviving);
        }
    } else {
        let slot_index = slots.len();
        slots.push(MessageSlot::Turn(surviving));
        turn_slots.extend([(response_id, slot_index)]);
    }
}

struct FoldState<'a> {
    scan: &'a HistoryScan,
    compaction_ref: Option<(i64, &'a str)>,
    system_prefix: Vec<String>,
    slots: Vec<MessageSlot>,
    turn_slots: HashMap<String, usize>,
    prefix_sealed: bool,
    compaction_emitted: bool,
    arrival_seq: usize,
}

impl<'a> FoldState<'a> {
    fn new(scan: &'a HistoryScan) -> Self {
        let compaction_ref = scan
            .active_compaction
            .as_ref()
            .map(|(_, cut_pos, summary)| (*cut_pos, summary.as_str()));
        Self {
            scan,
            compaction_ref,
            system_prefix: Vec::new(),
            slots: Vec::new(),
            turn_slots: HashMap::new(),
            prefix_sealed: false,
            compaction_emitted: false,
            arrival_seq: 0,
        }
    }

    fn apply_item(&mut self, idx: usize, effective_pos: i64, item: LlmProjection) {
        let is_pre_cut = self
            .compaction_ref
            .is_some_and(|(cut_pos, _)| effective_pos <= cut_pos);
        match item {
            LlmProjection::HistoryPartFilter(_) | LlmProjection::HistoryCompaction { .. } => {}
            LlmProjection::SystemPrefixContribution {
                content,
                announced_state,
            } => self.apply_system_prefix(idx, is_pre_cut, content, announced_state.as_deref()),
            LlmProjection::NeutralMessage {
                role,
                parts,
                announced_state,
            } => {
                self.apply_neutral_message(
                    idx,
                    is_pre_cut,
                    role,
                    parts,
                    announced_state.as_deref(),
                );
            }
            LlmProjection::TurnContribution { response_id, parts } => {
                self.prefix_sealed = true;
                if is_pre_cut {
                    return;
                }
                emit_compaction_summary_if_pending(
                    self.compaction_ref,
                    &mut self.compaction_emitted,
                    &mut self.slots,
                );
                append_turn_contribution(
                    response_id,
                    parts,
                    &self.scan.stripped_origins,
                    &mut self.arrival_seq,
                    &mut self.turn_slots,
                    &mut self.slots,
                );
            }
        }
    }

    fn apply_system_prefix(
        &mut self,
        idx: usize,
        is_pre_cut: bool,
        content: String,
        announced_state: Option<&str>,
    ) {
        if !self.prefix_sealed {
            if is_pre_cut
                && announced_state.is_some()
                && !should_retain_pre_cut(idx, announced_state, &self.scan.latest_announcement)
            {
                return;
            }
            self.system_prefix.push(content);
            return;
        }
        if is_pre_cut {
            if !should_retain_pre_cut(idx, announced_state, &self.scan.latest_announcement) {
                return;
            }
        } else {
            emit_compaction_summary_if_pending(
                self.compaction_ref,
                &mut self.compaction_emitted,
                &mut self.slots,
            );
        }
        self.slots.push(MessageSlot::Direct(NeutralMessage {
            role: Role::System,
            parts: vec![ContentPart::Text(content)],
        }));
    }

    fn apply_neutral_message(
        &mut self,
        idx: usize,
        is_pre_cut: bool,
        role: Role,
        parts: Vec<ContentPart>,
        announced_state: Option<&str>,
    ) {
        self.prefix_sealed = true;
        if is_pre_cut {
            if !should_retain_pre_cut(idx, announced_state, &self.scan.latest_announcement) {
                return;
            }
        } else {
            emit_compaction_summary_if_pending(
                self.compaction_ref,
                &mut self.compaction_emitted,
                &mut self.slots,
            );
        }
        let filtered: Vec<ContentPart> = parts
            .into_iter()
            .filter(|part| !should_strip_part(part, &self.scan.stripped_origins))
            .collect();
        if !filtered.is_empty() {
            self.slots.push(MessageSlot::Direct(NeutralMessage {
                role,
                parts: filtered,
            }));
        }
    }
}

#[must_use]
pub fn folded_history_char_count(history: &FoldedHistory) -> u64 {
    let mut total: u64 = 0;
    for prefix in &history.system_prefix {
        total = total.saturating_add(u64::try_from(prefix.chars().count()).unwrap_or(u64::MAX));
    }
    for message in &history.messages {
        for part in &message.parts {
            total = total.saturating_add(content_part_char_count(part));
        }
    }
    total
}

#[must_use]
pub fn fold_history<B: ProjectionBlock>(
    blocks: &[B],
    project: impl Fn(&B) -> Option<LlmProjection>,
) -> FoldedHistory {
    fold_history_bounded(blocks, None, project)
}

#[must_use]
pub fn fold_history_through<B: ProjectionBlock>(
    blocks: &[B],
    through_cut: BlockId,
    project: impl Fn(&B) -> Option<LlmProjection>,
) -> FoldedHistory {
    fold_history_bounded(blocks, Some(through_cut), project)
}

fn fold_history_bounded<B: ProjectionBlock>(
    blocks: &[B],
    through_cut: Option<BlockId>,
    project: impl Fn(&B) -> Option<LlmProjection>,
) -> FoldedHistory {
    let ordered = projection_order(blocks);
    let mut block_positions: HashMap<BlockId, i64> = HashMap::with_capacity(ordered.len());
    let mut projected: Vec<(i64, LlmProjection)> = Vec::with_capacity(ordered.len());
    for block in ordered {
        let effective_pos = block
            .projection_position()
            .unwrap_or_else(|| block.block_id().as_i64());
        block_positions.extend([(block.block_id(), effective_pos)]);
        if let Some(item) = project(block) {
            projected.push((effective_pos, item));
        }
    }

    let max_pos = through_cut.map(|cut_id| {
        block_positions
            .get(&cut_id)
            .copied()
            .unwrap_or_else(|| cut_id.as_i64())
    });

    let scan = scan_history(&projected, &block_positions);
    let mut state = FoldState::new(&scan);
    for (idx, (effective_pos, item)) in projected.into_iter().enumerate() {
        if max_pos.is_some_and(|bound| effective_pos > bound) {
            continue;
        }
        state.apply_item(idx, effective_pos, item);
    }
    emit_compaction_summary_if_pending(
        state.compaction_ref,
        &mut state.compaction_emitted,
        &mut state.slots,
    );

    FoldedHistory {
        system_prefix: state.system_prefix,
        messages: finalize_slots(state.slots),
        active_compaction_cut: scan.active_compaction.map(|(cut, _, _)| cut),
    }
}
