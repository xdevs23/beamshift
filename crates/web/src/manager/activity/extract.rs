// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    ManagerBackgroundTaskDto, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerToolKind,
    first_non_empty_line,
};

use crate::manager::spine::BlockOutcomeIndex;
use crate::manager::tool_view::extract_command_from_input;

use super::model::ActivityBackgroundTask;

pub use super::extract_subagents::partition_subagents;

fn is_shell_control_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.trim(),
        "kill_shell" | "KillShell" | "bash_output" | "BashOutput" | "manage_task" | "ManageTask"
    )
}

#[must_use]
pub(in crate::manager) fn is_background_command_tool(
    kind: ManagerToolKind,
    tool_name: &str,
) -> bool {
    kind == ManagerToolKind::Command && !is_shell_control_tool(tool_name)
}

#[must_use]
pub(in crate::manager) fn is_background_turn_boundary(payload: &ManagerBlockPayloadDto) -> bool {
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
pub(in crate::manager) fn collect_backend_task_keys(
    backend_tasks: &[ManagerBackgroundTaskDto],
) -> HashSet<&str> {
    let mut keys = HashSet::with_capacity(backend_tasks.len());
    for task in backend_tasks {
        if !task.id.is_empty() {
            keys.extend(std::iter::once(task.id.as_str()));
        }
        if let Some(call_id) = task.call_id.as_deref()
            && !call_id.is_empty()
        {
            keys.extend(std::iter::once(call_id));
        }
    }
    keys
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
    let backend_keys = collect_backend_task_keys(backend_tasks);
    for task in backend_tasks {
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
