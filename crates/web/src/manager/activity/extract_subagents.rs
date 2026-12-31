// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};

use beamshift_contracts::{HarnessId, ManagerSubagentDto, ManagerSubagentStatus};

use crate::manager::subagents::build_code_review_group_summary_from_refs;

use super::model::{
    ActivitySubagentItem, ActivityWorkflow, SubagentPartition, WorkflowPhase, sort_subagent_items,
};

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

fn split_review_groups<'a>(
    subagents: &'a [ManagerSubagentDto],
    harness_name: &impl Fn(&HarnessId) -> String,
) -> (
    Vec<crate::manager::subagents::CodeReviewGroupSummary>,
    Vec<&'a ManagerSubagentDto>,
) {
    let mut review_buckets: HashMap<i64, (bool, Vec<&'a ManagerSubagentDto>)> = HashMap::new();
    let mut non_review: Vec<&'a ManagerSubagentDto> = Vec::new();
    for item in subagents {
        if let Some(review) = item.review.as_ref() {
            let entry = review_buckets
                .entry(review.review_group_id)
                .or_insert_with(|| (false, Vec::new()));
            if item.status == ManagerSubagentStatus::Running {
                entry.0 = true;
            }
            entry.1.push(item);
        } else {
            non_review.push(item);
        }
    }

    let mut code_reviews = Vec::new();
    for (group_id, (has_running, group_items)) in review_buckets {
        if !has_running {
            continue;
        }
        if let Some(summary) =
            build_code_review_group_summary_from_refs(&group_items, group_id, &[], harness_name)
        {
            code_reviews.push(summary);
        }
    }
    code_reviews.sort_by_key(|group| (group.failed_count == 0, Reverse(group.review_group_id)));
    (code_reviews, non_review)
}

#[must_use]
pub fn partition_subagents(
    subagents: &[ManagerSubagentDto],
    harness_name: &impl Fn(&HarnessId) -> String,
) -> SubagentPartition {
    if subagents.is_empty() {
        return SubagentPartition::default();
    }

    let (code_reviews, non_review) = split_review_groups(subagents, harness_name);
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
