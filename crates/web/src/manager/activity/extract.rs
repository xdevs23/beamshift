// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

use beamshift_contracts::{
    HarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerStreamKind, ManagerStreamingTailDto,
    ManagerSubagentDto, ManagerSubagentStatus, ManagerToolKind, first_non_empty_line,
};
use serde::Deserialize;

use crate::manager::spine::{BlockOutcomeIndex, is_turn_boundary_block};
use crate::manager::tool_view::ToolRunStatus;

use super::model::{
    ActivityBackgroundTask, ActivitySubagentItem, ActivityWorkflow, SubagentPartition,
    WorkflowPhase, background_status_sort_rank, sort_subagent_items,
};

#[derive(Deserialize)]
struct CommandToolInput {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
}

fn parse_command_from_input(raw_input: &str) -> Option<String> {
    let parsed: CommandToolInput = serde_json::from_str(raw_input).ok()?;
    let candidate = parsed.command.or(parsed.cmd)?;
    let trimmed = candidate.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn last_non_empty_line(raw: &str) -> Option<&str> {
    raw.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
}

fn build_background_tail_preview(
    status: ToolRunStatus,
    output: Option<&str>,
    interrupted: bool,
) -> String {
    match status {
        ToolRunStatus::Running => output
            .and_then(last_non_empty_line)
            .unwrap_or("Running\u{2026}")
            .to_owned(),
        ToolRunStatus::Done => output
            .and_then(last_non_empty_line)
            .unwrap_or("Completed")
            .to_owned(),
        ToolRunStatus::Error => output
            .and_then(last_non_empty_line)
            .unwrap_or(if interrupted {
                "Command interrupted"
            } else {
                "Command failed"
            })
            .to_owned(),
    }
}

fn resolve_command_strings(
    presentation_summary: &str,
    presentation_label: &str,
    raw_input: &str,
    tool_name: &str,
) -> (String, String) {
    let input_command = parse_command_from_input(raw_input);
    let short = first_non_empty_line(presentation_summary)
        .or_else(|| first_non_empty_line(presentation_label))
        .or_else(|| input_command.as_deref().and_then(first_non_empty_line))
        .unwrap_or(tool_name)
        .to_owned();
    let full = input_command.unwrap_or_else(|| short.clone());
    (short, full)
}

fn allocate_empty_call_id(
    turn_anchor: i64,
    tool_name: &str,
    ordinals: &mut HashMap<String, usize>,
) -> String {
    let next = ordinals.entry(tool_name.to_owned()).or_insert(0);
    let ordinal = *next;
    *next += 1;
    format!("turn-{turn_anchor}-cmd-{tool_name}-{ordinal}")
}

struct BlockExtraction<'a> {
    tasks: Vec<ActivityBackgroundTask>,
    seen_calls: HashSet<&'a str>,
    unresolved_empty_calls: Vec<(String, String)>,
    empty_call_ordinals: HashMap<String, usize>,
}

fn collect_block_background_tasks<'a>(
    blocks: &'a [ManagerBlockDto],
    outcomes: &BlockOutcomeIndex,
    active_turn_start: usize,
    active_turn_anchor: i64,
    is_turn_running: bool,
) -> BlockExtraction<'a> {
    let turn_last_ms = blocks.last().map_or(0_i64, |block| block.created_at);
    let mut seen_calls = HashSet::<&'a str>::new();
    let mut unresolved_empty_calls = Vec::<(String, String)>::new();
    let mut empty_call_ordinals = HashMap::<String, usize>::new();
    let mut tasks = Vec::new();

    for (idx, block) in blocks.iter().enumerate() {
        let ManagerBlockPayloadDto::ToolCall {
            call_id,
            name,
            input,
            presentation,
            ..
        } = &block.payload
        else {
            continue;
        };
        if presentation.kind != ManagerToolKind::Command {
            continue;
        }
        if !call_id.is_empty() {
            seen_calls.extend(std::iter::once(call_id.as_str()));
        }
        if idx < active_turn_start {
            continue;
        }
        let outcome = outcomes.results_by_block.get(&block.id);
        let (status, output, finished_at_ms, interrupted) = match outcome {
            Some(res) => (
                res.status,
                Some(res.output.clone()),
                Some(res.completed_at_ms),
                false,
            ),
            None if is_turn_running => (ToolRunStatus::Running, None, None, false),
            None => (
                ToolRunStatus::Error,
                None,
                Some(turn_last_ms.max(block.created_at)),
                true,
            ),
        };
        let (command, full_command) =
            resolve_command_strings(&presentation.summary, &presentation.label, input, name);
        let id = if call_id.is_empty() {
            if outcome.is_none() {
                unresolved_empty_calls.push((name.clone(), full_command.clone()));
            }
            allocate_empty_call_id(active_turn_anchor, name, &mut empty_call_ordinals)
        } else {
            call_id.clone()
        };
        let tail_preview = build_background_tail_preview(status, output.as_deref(), interrupted);
        tasks.push(ActivityBackgroundTask {
            id,
            block_id: Some(block.id),
            tool_name: name.clone(),
            command,
            full_command,
            status,
            output,
            tail_preview,
            started_at_ms: block.created_at,
            finished_at_ms,
        });
    }

    BlockExtraction {
        tasks,
        seen_calls,
        unresolved_empty_calls,
        empty_call_ordinals,
    }
}

fn matches_unresolved_empty_call(
    unresolved: &mut Vec<(String, String)>,
    name: &str,
    full_command: &str,
) -> bool {
    let pos = unresolved.iter().position(|(block_name, block_cmd)| {
        block_name == name
            && (full_command.is_empty()
                || block_cmd == full_command
                || block_cmd.starts_with(full_command))
    });
    if let Some(idx) = pos {
        drop(unresolved.remove(idx));
        true
    } else {
        false
    }
}

fn append_stream_background_tasks(
    streaming_tails: &[ManagerStreamingTailDto],
    active_turn_anchor: i64,
    is_turn_running: bool,
    stream_start_times: &mut HashMap<String, i64>,
    extraction: &mut BlockExtraction<'_>,
) {
    let mut active_stream_keys = HashSet::<String>::new();

    for tail in streaming_tails {
        let ManagerStreamKind::ToolCall {
            call_id,
            name,
            presentation,
        } = &tail.kind
        else {
            continue;
        };
        if presentation.kind != ManagerToolKind::Command {
            continue;
        }
        if !call_id.is_empty() && extraction.seen_calls.contains(call_id.as_str()) {
            continue;
        }
        let (command, full_command) = resolve_command_strings(
            &presentation.summary,
            &presentation.label,
            &tail.content,
            name,
        );
        if call_id.is_empty()
            && matches_unresolved_empty_call(
                &mut extraction.unresolved_empty_calls,
                name,
                &full_command,
            )
        {
            continue;
        }
        let id = if call_id.is_empty() {
            allocate_empty_call_id(
                active_turn_anchor,
                name,
                &mut extraction.empty_call_ordinals,
            )
        } else {
            call_id.clone()
        };
        active_stream_keys.extend(std::iter::once(id.clone()));
        let started_at_ms = *stream_start_times
            .entry(id.clone())
            .or_insert(tail.updated_at);
        let (status, finished_at_ms, tail_preview) = if is_turn_running {
            (
                ToolRunStatus::Running,
                None,
                String::from("Running\u{2026}"),
            )
        } else {
            (
                ToolRunStatus::Error,
                Some(tail.updated_at.max(started_at_ms)),
                String::from("Command interrupted"),
            )
        };
        extraction.tasks.push(ActivityBackgroundTask {
            id,
            block_id: None,
            tool_name: name.clone(),
            command,
            full_command,
            status,
            output: None,
            tail_preview,
            started_at_ms,
            finished_at_ms,
        });
    }

    stream_start_times.retain(|key, _| active_stream_keys.contains(key));
}

#[must_use]
pub fn extract_background_tasks(
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
    is_turn_running: bool,
    stream_start_times: &mut HashMap<String, i64>,
) -> Vec<ActivityBackgroundTask> {
    let outcomes = BlockOutcomeIndex::from_blocks(blocks);
    let active_turn_start = blocks
        .iter()
        .rposition(|block| is_turn_boundary_block(&block.payload))
        .unwrap_or(0);
    let active_turn_anchor = blocks
        .get(active_turn_start)
        .map_or(0_i64, |block| block.id);
    let mut extraction = collect_block_background_tasks(
        blocks,
        &outcomes,
        active_turn_start,
        active_turn_anchor,
        is_turn_running,
    );
    append_stream_background_tasks(
        streaming_tails,
        active_turn_anchor,
        is_turn_running,
        stream_start_times,
        &mut extraction,
    );
    extraction.tasks.sort_by(|left, right| {
        (
            background_status_sort_rank(left.status),
            Reverse(left.started_at_ms),
            Reverse(left.block_id.unwrap_or(0)),
            &left.id,
        )
            .cmp(&(
                background_status_sort_rank(right.status),
                Reverse(right.started_at_ms),
                Reverse(right.block_id.unwrap_or(0)),
                &right.id,
            ))
    });
    extraction.tasks
}

fn phase_label_for_depth(depth: usize) -> String {
    if depth == 0 {
        String::from("Orchestrator")
    } else {
        format!("Stage {depth}")
    }
}

fn build_workflow_tree(
    root: &ManagerSubagentDto,
    by_id: &HashMap<i64, &ManagerSubagentDto>,
    children_by_parent: &HashMap<i64, Vec<i64>>,
    visited: &mut HashSet<i64>,
    harness_name: &impl Fn(&HarnessId) -> String,
) -> ActivityWorkflow {
    let mut levels: HashMap<usize, Vec<ActivitySubagentItem>> = HashMap::new();
    let mut queue = VecDeque::new();
    visited.extend(std::iter::once(root.id));
    queue.push_back((root.id, 0_usize));

    while let Some((node_id, rel_depth)) = queue.pop_front() {
        let Some(dto) = by_id.get(&node_id).copied() else {
            continue;
        };
        levels
            .entry(rel_depth)
            .or_default()
            .push(ActivitySubagentItem::from_dto(dto, harness_name));
        if let Some(child_ids) = children_by_parent.get(&node_id) {
            for &child_id in child_ids {
                if !visited.contains(&child_id) {
                    visited.extend(std::iter::once(child_id));
                    queue.push_back((child_id, rel_depth + 1));
                }
            }
        }
    }

    let is_orphan_root = root.parent_subagent_id.is_some();
    let orphan_base_depth = usize::try_from(root.depth).unwrap_or(1).max(1);
    let mut depth_keys: Vec<usize> = levels.keys().copied().collect();
    depth_keys.sort_unstable();

    let mut phases = Vec::with_capacity(depth_keys.len());
    let mut total_agents = 0_usize;
    let mut running_agents = 0_usize;
    let mut completed_agents = 0_usize;
    let mut failed_agents = 0_usize;

    for rel_depth in depth_keys {
        let mut agents = levels.remove(&rel_depth).unwrap_or_default();
        sort_subagent_items(&mut agents);
        let completed_count = agents
            .iter()
            .filter(|item| {
                matches!(
                    item.status,
                    ManagerSubagentStatus::Completed | ManagerSubagentStatus::Stopped
                )
            })
            .count();
        let running_count = agents
            .iter()
            .filter(|item| item.status == ManagerSubagentStatus::Running)
            .count();
        let failed_count = agents
            .iter()
            .filter(|item| item.status == ManagerSubagentStatus::Failed)
            .count();
        total_agents += agents.len();
        running_agents += running_count;
        completed_agents += completed_count;
        failed_agents += failed_count;
        let (phase_depth, label) = if is_orphan_root {
            let actual_depth = orphan_base_depth.saturating_add(rel_depth);
            (actual_depth, format!("Stage {actual_depth}"))
        } else {
            (rel_depth, phase_label_for_depth(rel_depth))
        };
        phases.push(WorkflowPhase {
            depth: phase_depth,
            label,
            agents,
            completed_count,
            running_count,
            failed_count,
        });
    }

    let trimmed_role = root.role.trim();
    let title = if trimmed_role.is_empty() {
        format!("Workflow #{}", root.id)
    } else {
        trimmed_role.to_owned()
    };

    ActivityWorkflow {
        root_id: root.id,
        title,
        phases,
        total_agents,
        running_agents,
        completed_agents,
        failed_agents,
    }
}

#[must_use]
pub fn partition_subagents(
    subagents: &[ManagerSubagentDto],
    harness_name: &impl Fn(&HarnessId) -> String,
) -> SubagentPartition {
    if subagents.is_empty() {
        return SubagentPartition::default();
    }

    let by_id: HashMap<i64, &ManagerSubagentDto> =
        subagents.iter().map(|item| (item.id, item)).collect();

    let mut children_by_parent: HashMap<i64, Vec<i64>> = HashMap::new();
    for item in subagents {
        if let Some(parent_id) = item.parent_subagent_id
            && parent_id != item.id
            && by_id.contains_key(&parent_id)
        {
            children_by_parent
                .entry(parent_id)
                .or_default()
                .push(item.id);
        }
    }
    for children in children_by_parent.values_mut() {
        children.sort_by_key(|child_id| {
            by_id
                .get(child_id)
                .map_or((0_i64, *child_id), |dto| (dto.created_at, dto.id))
        });
    }

    let mut roots: Vec<&ManagerSubagentDto> = subagents
        .iter()
        .filter(|item| {
            item.parent_subagent_id
                .is_none_or(|parent_id| parent_id == item.id || !by_id.contains_key(&parent_id))
        })
        .collect();
    roots.sort_by_key(|dto| (dto.created_at, dto.id));

    let mut visited = HashSet::<i64>::with_capacity(subagents.len());
    let mut standalone = Vec::new();
    let mut workflows = Vec::new();

    for root in roots {
        if visited.contains(&root.id) {
            continue;
        }
        let has_children = children_by_parent
            .get(&root.id)
            .is_some_and(|children| !children.is_empty());
        if has_children {
            workflows.push(build_workflow_tree(
                root,
                &by_id,
                &children_by_parent,
                &mut visited,
                harness_name,
            ));
        } else {
            visited.extend(std::iter::once(root.id));
            standalone.push(ActivitySubagentItem::from_dto(root, harness_name));
        }
    }

    for item in subagents {
        if !visited.contains(&item.id) {
            visited.extend(std::iter::once(item.id));
            standalone.push(ActivitySubagentItem::from_dto(item, harness_name));
        }
    }

    sort_subagent_items(&mut standalone);
    workflows.sort_by_key(|wf| (wf.failed_agents == 0, !wf.is_running(), Reverse(wf.root_id)));

    SubagentPartition {
        standalone,
        workflows,
    }
}
