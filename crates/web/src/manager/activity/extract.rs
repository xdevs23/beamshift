// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use beamshift_contracts::{
    HarnessId, ManagerBackgroundTaskDto, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentDto,
    ManagerSubagentStatus, ManagerToolKind, first_non_empty_line,
};

use crate::manager::spine::BlockOutcomeIndex;
use crate::manager::subagents::build_code_review_group_summary;
use crate::manager::tool_view::extract_command_from_input;

use super::model::{
    ActivityBackgroundTask, ActivitySubagentItem, ActivityWorkflow, SubagentPartition,
    WorkflowPhase, sort_subagent_items,
};

fn is_shell_control_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.trim(),
        "kill_shell" | "KillShell" | "bash_output" | "BashOutput" | "manage_task" | "ManageTask"
    )
}

#[must_use]
pub(super) fn is_background_command_tool(kind: ManagerToolKind, tool_name: &str) -> bool {
    kind == ManagerToolKind::Command && !is_shell_control_tool(tool_name)
}

fn is_background_turn_boundary(payload: &ManagerBlockPayloadDto) -> bool {
    matches!(
        payload,
        ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            ..
        } | ManagerBlockPayloadDto::Attachment {
            role: ManagerRole::User,
            ..
        } | ManagerBlockPayloadDto::SlashCommand { .. }
            | ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                ..
            }
            | ManagerBlockPayloadDto::TurnError { .. }
    )
}

fn resolve_command_strings(
    presentation_summary: &str,
    presentation_label: &str,
    raw_input: &str,
    tool_name: &str,
) -> (String, String) {
    let input_command = extract_command_from_input(raw_input);
    let short = first_non_empty_line(presentation_summary)
        .or_else(|| first_non_empty_line(presentation_label))
        .or_else(|| input_command.as_deref().and_then(first_non_empty_line))
        .unwrap_or(tool_name)
        .to_owned();
    let full = input_command
        .or_else(|| {
            let trimmed = presentation_summary.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .or_else(|| {
            let trimmed = presentation_label.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .unwrap_or_else(|| short.clone());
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
    backend_keys: &HashSet<&str>,
    active_turn_start: usize,
    active_turn_anchor: i64,
) -> BlockExtraction<'a> {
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
        if !is_background_command_tool(presentation.kind, name) {
            continue;
        }
        if !call_id.is_empty() {
            seen_calls.extend(std::iter::once(call_id.as_str()));
        }
        if idx < active_turn_start {
            continue;
        }
        let is_resolved = outcomes.results_by_block.contains_key(&block.id);
        let id = if call_id.is_empty() {
            allocate_empty_call_id(active_turn_anchor, name, &mut empty_call_ordinals)
        } else {
            call_id.clone()
        };
        if is_resolved {
            continue;
        }
        if (!call_id.is_empty() && backend_keys.contains(call_id.as_str()))
            || backend_keys.contains(id.as_str())
        {
            continue;
        }
        let (command, full_command) =
            resolve_command_strings(&presentation.summary, &presentation.label, input, name);
        if call_id.is_empty() {
            unresolved_empty_calls.push((name.clone(), full_command.clone()));
        }
        tasks.push(ActivityBackgroundTask {
            id,
            block_id: Some(block.id),
            tool_name: name.clone(),
            command,
            full_command,
            started_at_ms: block.created_at,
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
    backend_keys: &HashSet<&str>,
    active_turn_anchor: i64,
    stream_start_times: &HashMap<String, i64>,
    extraction: &mut BlockExtraction<'_>,
) {
    for tail in streaming_tails {
        let ManagerStreamKind::ToolCall {
            call_id,
            name,
            presentation,
        } = &tail.kind
        else {
            continue;
        };
        if !is_background_command_tool(presentation.kind, name) {
            continue;
        }
        if !call_id.is_empty()
            && (extraction.seen_calls.contains(call_id.as_str())
                || backend_keys.contains(call_id.as_str()))
        {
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
        if backend_keys.contains(id.as_str()) {
            continue;
        }
        let started_at_ms = stream_start_times
            .get(&id)
            .copied()
            .unwrap_or(tail.updated_at);
        extraction.tasks.push(ActivityBackgroundTask {
            id,
            block_id: None,
            tool_name: name.clone(),
            command,
            full_command,
            started_at_ms,
        });
    }
}

#[must_use]
pub fn reconcile_stream_start_times(
    previous: &HashMap<String, i64>,
    tasks: &[ActivityBackgroundTask],
) -> HashMap<String, i64> {
    let mut next = HashMap::new();
    for task in tasks {
        if task.block_id.is_none() {
            let started_at = previous
                .get(&task.id)
                .copied()
                .unwrap_or(task.started_at_ms);
            next.extend(std::iter::once((task.id.clone(), started_at)));
        }
    }
    next
}

#[must_use]
pub fn extract_background_tasks(
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
    backend_tasks: &[ManagerBackgroundTaskDto],
    is_turn_running: bool,
    stream_start_times: &HashMap<String, i64>,
) -> Vec<ActivityBackgroundTask> {
    let mut tasks = Vec::with_capacity(backend_tasks.len());
    let mut backend_keys = HashSet::<&str>::new();
    for task in backend_tasks {
        if !task.id.is_empty() {
            backend_keys.extend(std::iter::once(task.id.as_str()));
        }
        if let Some(call_id) = task.call_id.as_deref()
            && !call_id.is_empty()
        {
            backend_keys.extend(std::iter::once(call_id));
        }
        let full_command = if task.full_command.trim().is_empty() {
            if task.command.trim().is_empty() {
                task.id.clone()
            } else {
                task.command.clone()
            }
        } else {
            task.full_command.clone()
        };
        let command = first_non_empty_line(&task.command)
            .or_else(|| first_non_empty_line(&full_command))
            .unwrap_or(&task.tool_name)
            .to_owned();
        tasks.push(ActivityBackgroundTask {
            id: task.id.clone(),
            block_id: None,
            tool_name: task.tool_name.clone(),
            command,
            full_command,
            started_at_ms: task.started_at_ms,
        });
    }

    if is_turn_running {
        let outcomes = BlockOutcomeIndex::from_blocks(blocks);
        let active_turn_start = blocks
            .iter()
            .rposition(|block| is_background_turn_boundary(&block.payload))
            .unwrap_or(0);
        let active_turn_anchor = blocks
            .get(active_turn_start)
            .map_or(0_i64, |block| block.id);
        let mut extraction = collect_block_background_tasks(
            blocks,
            &outcomes,
            &backend_keys,
            active_turn_start,
            active_turn_anchor,
        );
        append_stream_background_tasks(
            streaming_tails,
            &backend_keys,
            active_turn_anchor,
            stream_start_times,
            &mut extraction,
        );
        tasks.extend(extraction.tasks);
    }

    tasks.sort_by(|left, right| {
        (
            Reverse(left.started_at_ms),
            Reverse(left.block_id.unwrap_or(0)),
            &left.id,
        )
            .cmp(&(
                Reverse(right.started_at_ms),
                Reverse(right.block_id.unwrap_or(0)),
                &right.id,
            ))
    });
    tasks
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
            .filter(|item| item.status == ManagerSubagentStatus::Completed)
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

    let review_group_ids: BTreeSet<i64> = subagents
        .iter()
        .filter_map(|item| item.review.as_ref().map(|review| review.review_group_id))
        .collect();
    let mut code_reviews = Vec::new();
    for group_id in review_group_ids {
        if let Some(summary) = build_code_review_group_summary(subagents, group_id, harness_name)
            && summary.running_count > 0
        {
            code_reviews.push(summary);
        }
    }
    code_reviews.sort_by_key(|group| (group.failed_count == 0, Reverse(group.review_group_id)));

    let non_review: Vec<&ManagerSubagentDto> = subagents
        .iter()
        .filter(|item| item.review.is_none())
        .collect();
    if non_review.is_empty() {
        return SubagentPartition {
            code_reviews,
            standalone: Vec::new(),
            workflows: Vec::new(),
        };
    }

    let by_id: HashMap<i64, &ManagerSubagentDto> =
        non_review.iter().map(|&item| (item.id, item)).collect();

    let mut children_by_parent: HashMap<i64, Vec<i64>> = HashMap::new();
    for &item in &non_review {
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

    let mut roots: Vec<&ManagerSubagentDto> = non_review
        .iter()
        .copied()
        .filter(|item| {
            item.parent_subagent_id
                .is_none_or(|parent_id| parent_id == item.id || !by_id.contains_key(&parent_id))
        })
        .collect();
    roots.sort_by_key(|dto| (dto.created_at, dto.id));

    let mut visited = HashSet::<i64>::with_capacity(non_review.len());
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
            let workflow = build_workflow_tree(
                root,
                &by_id,
                &children_by_parent,
                &mut visited,
                harness_name,
            );
            if workflow.is_running() {
                workflows.push(workflow);
            }
        } else {
            visited.extend(std::iter::once(root.id));
            if root.status == ManagerSubagentStatus::Running {
                standalone.push(ActivitySubagentItem::from_dto(root, harness_name));
            }
        }
    }

    for &item in &non_review {
        if !visited.contains(&item.id) {
            visited.extend(std::iter::once(item.id));
            if item.status == ManagerSubagentStatus::Running {
                standalone.push(ActivitySubagentItem::from_dto(item, harness_name));
            }
        }
    }

    sort_subagent_items(&mut standalone);
    workflows.sort_by_key(|wf| (wf.failed_agents == 0, Reverse(wf.root_id)));

    SubagentPartition {
        code_reviews,
        standalone,
        workflows,
    }
}
