// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerBackgroundTaskDto, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerToolKind,
};

use crate::manager::activity::{collect_backend_task_keys, is_background_command_tool};
use crate::manager::spine_chains::{QuietStep, SpineNode};
use crate::manager::tool_view::{ToolExecution, ToolRunStatus, ToolStableId};

use super::{AssistantSegment, is_turn_boundary_block};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolLiveness {
    None,
    Foreground,
    BackgroundOnly,
}

impl ToolLiveness {
    pub(super) const fn allows_running(self) -> bool {
        !matches!(self, Self::None)
    }
}

fn is_background_terminal_boundary(payload: &ManagerBlockPayloadDto) -> bool {
    matches!(
        payload,
        ManagerBlockPayloadDto::SlashCommand { .. }
            | ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                ..
            }
            | ManagerBlockPayloadDto::TurnError { .. }
    )
}

pub(super) struct TurnLivenessWindow<'a> {
    is_running: bool,
    has_active_background_turn: bool,
    active_turn_start: usize,
    background_terminal_start: usize,
    last_terminal_idx: Option<usize>,
    last_assistant_text_idx: Option<usize>,
    has_streaming_text: bool,
    backend_task_keys: HashSet<&'a str>,
}

impl<'a> TurnLivenessWindow<'a> {
    pub(super) fn from_turn(
        blocks: &[ManagerBlockDto],
        streaming_tails: &[ManagerStreamingTailDto],
        is_running: bool,
        has_background_work: bool,
        background_tasks: &'a [ManagerBackgroundTaskDto],
    ) -> Self {
        let active_turn_start = blocks
            .iter()
            .rposition(|block| is_turn_boundary_block(&block.payload))
            .unwrap_or(0);
        let background_terminal_start = blocks
            .iter()
            .rposition(|block| is_background_terminal_boundary(&block.payload))
            .unwrap_or(0);
        let backend_task_keys = collect_backend_task_keys(background_tasks);
        let has_active_background_turn = is_running || has_background_work;

        if !is_running {
            return Self {
                is_running: false,
                has_active_background_turn,
                active_turn_start,
                background_terminal_start,
                last_terminal_idx: None,
                last_assistant_text_idx: None,
                has_streaming_text: false,
                backend_task_keys,
            };
        }

        let mut last_terminal_idx = None;
        let mut last_assistant_text_idx = None;
        for (idx, block) in blocks.iter().enumerate().skip(active_turn_start) {
            match &block.payload {
                ManagerBlockPayloadDto::Status {
                    kind: ManagerStatusKind::Interrupted,
                    ..
                }
                | ManagerBlockPayloadDto::TurnError { .. } => {
                    last_terminal_idx = Some(idx);
                }
                ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    ..
                }
                | ManagerBlockPayloadDto::CommandOutput { .. } => {
                    last_assistant_text_idx = Some(idx);
                }
                _ => {}
            }
        }
        let has_streaming_text = streaming_tails
            .iter()
            .any(|tail| matches!(tail.kind, ManagerStreamKind::Text));

        Self {
            is_running: true,
            has_active_background_turn,
            active_turn_start,
            background_terminal_start,
            last_terminal_idx,
            last_assistant_text_idx,
            has_streaming_text,
            backend_task_keys,
        }
    }

    pub(super) const fn is_running(&self) -> bool {
        self.is_running
    }

    fn allows_foreground_running(&self, idx: usize) -> bool {
        self.is_running
            && idx >= self.active_turn_start
            && self.last_terminal_idx.is_none_or(|last| last <= idx)
            && !self.has_streaming_text
            && self.last_assistant_text_idx.is_none_or(|last| last <= idx)
    }

    fn is_live_background_tool(
        &self,
        idx: usize,
        call_id: &str,
        kind: ManagerToolKind,
        name: &str,
    ) -> bool {
        if !call_id.is_empty() && self.backend_task_keys.contains(call_id) {
            return true;
        }
        self.has_active_background_turn
            && idx >= self.background_terminal_start
            && is_background_command_tool(kind, name)
    }

    pub(super) fn tool_liveness(
        &self,
        idx: usize,
        call_id: &str,
        kind: ManagerToolKind,
        name: &str,
    ) -> ToolLiveness {
        if self.allows_foreground_running(idx) {
            ToolLiveness::Foreground
        } else if self.is_live_background_tool(idx, call_id, kind, name) {
            ToolLiveness::BackgroundOnly
        } else {
            ToolLiveness::None
        }
    }
}

fn tool_is_foreground_running(
    tool: &ToolExecution,
    background_only_tools: &HashSet<ToolStableId>,
) -> bool {
    tool.status == ToolRunStatus::Running && !background_only_tools.contains(&tool.stable_id())
}

pub(super) fn spine_node_has_foreground_indicator(
    node: &SpineNode,
    background_only_tools: &HashSet<ToolStableId>,
) -> bool {
    match node {
        SpineNode::Thinking(step) => step.streaming,
        SpineNode::ThinkingChain { steps, .. } => steps.iter().any(|step| step.streaming),
        SpineNode::Tool(tool) => tool_is_foreground_running(&tool.tool, background_only_tools),
        SpineNode::Milestone(tool) => tool_is_foreground_running(tool, background_only_tools),
        SpineNode::ToolChain { tools, .. } => tools
            .iter()
            .any(|item| tool_is_foreground_running(&item.tool, background_only_tools)),
        SpineNode::ActivityChain { items, .. } => items.iter().any(|item| match item {
            QuietStep::Thinking(step) => step.streaming,
            QuietStep::Tool(tool) => tool_is_foreground_running(&tool.tool, background_only_tools),
        }),
        SpineNode::ErrorGroup { .. }
        | SpineNode::Approval { .. }
        | SpineNode::Stopped { .. }
        | SpineNode::TurnError { .. }
        | SpineNode::SkillInjection { .. }
        | SpineNode::SystemNotice { .. } => false,
    }
}

pub(super) fn segment_has_foreground_indicator(
    segment: &AssistantSegment,
    background_only_tools: &HashSet<ToolStableId>,
) -> bool {
    match segment {
        AssistantSegment::Prose { streaming, .. } => *streaming,
        AssistantSegment::CommandOutput { .. } => false,
        AssistantSegment::Spine(nodes) => nodes
            .iter()
            .any(|node| spine_node_has_foreground_indicator(node, background_only_tools)),
    }
}
