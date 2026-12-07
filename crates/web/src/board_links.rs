// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{BoardSnapshot, TaskRelationKindWire, TaskStatusWire};

use crate::board_state::top_level_tasks;
use crate::url_state::BoardItem;

pub const RELATION_KINDS: [TaskRelationKindWire; 3] = [
    TaskRelationKindWire::DependsOn,
    TaskRelationKindWire::RelatedTo,
    TaskRelationKindWire::Duplicates,
];

pub const fn outgoing_label(kind: TaskRelationKindWire) -> &'static str {
    match kind {
        TaskRelationKindWire::DependsOn => "Depends on",
        TaskRelationKindWire::RelatedTo => "Related to",
        TaskRelationKindWire::Duplicates => "Duplicates",
        TaskRelationKindWire::Unknown => "Linked to",
    }
}

const fn incoming_label(kind: TaskRelationKindWire) -> &'static str {
    match kind {
        TaskRelationKindWire::DependsOn => "Blocks",
        TaskRelationKindWire::RelatedTo => "Related to",
        TaskRelationKindWire::Duplicates => "Duplicated by",
        TaskRelationKindWire::Unknown => "Linked from",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedTask {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub status: TaskStatusWire,
    pub opens: BoardItem,
}

impl LinkedTask {
    fn is_unfinished(&self) -> bool {
        self.status != TaskStatusWire::Done
    }
}

pub fn linked_tasks(snapshot: &BoardSnapshot) -> Vec<LinkedTask> {
    top_level_tasks(snapshot)
        .flat_map(|task| {
            let parent = LinkedTask {
                id: task.id,
                key: task.key.clone(),
                title: task.title.clone(),
                status: task.status,
                opens: BoardItem::Task(task.id),
            };
            let children = task.subtasks.iter().map(move |subtask| LinkedTask {
                id: subtask.id,
                key: subtask.key.clone(),
                title: subtask.title.clone(),
                status: subtask.status,
                opens: BoardItem::Task(task.id),
            });
            std::iter::once(parent).chain(children)
        })
        .collect()
}

fn index_tasks(snapshot: &BoardSnapshot) -> HashMap<i64, LinkedTask> {
    linked_tasks(snapshot)
        .into_iter()
        .map(|task| (task.id, task))
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CardLinks {
    pub relation_count: usize,
    pub waits_on: Vec<String>,
    pub duplicate_of: Option<String>,
}

impl CardLinks {
    pub fn is_blocked(&self) -> bool {
        !self.waits_on.is_empty()
    }
}

pub fn build_card_links(snapshot: &BoardSnapshot) -> HashMap<i64, CardLinks> {
    let tasks = index_tasks(snapshot);
    let mut links: HashMap<i64, CardLinks> = HashMap::new();
    for relation in &snapshot.task_relations {
        links.entry(relation.to_task_id).or_default().relation_count += 1;
        let source = links.entry(relation.from_task_id).or_default();
        source.relation_count += 1;
        let target = tasks.get(&relation.to_task_id);
        match relation.kind {
            TaskRelationKindWire::DependsOn => {
                source.waits_on.extend(
                    target
                        .filter(|task| task.is_unfinished())
                        .map(|task| task.key.clone()),
                );
            }
            TaskRelationKindWire::Duplicates if source.duplicate_of.is_none() => {
                source.duplicate_of = target.map(|task| task.key.clone());
            }
            TaskRelationKindWire::Duplicates
            | TaskRelationKindWire::RelatedTo
            | TaskRelationKindWire::Unknown => {}
        }
    }
    links
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationRow {
    pub relation_id: i64,
    pub label: &'static str,
    pub other: LinkedTask,
}

pub fn relation_rows(snapshot: &BoardSnapshot, task_id: i64) -> Vec<RelationRow> {
    let tasks = index_tasks(snapshot);
    let outgoing = snapshot
        .task_relations
        .iter()
        .filter(|relation| relation.from_task_id == task_id)
        .map(|relation| {
            (
                relation.id,
                outgoing_label(relation.kind),
                relation.to_task_id,
            )
        });
    let incoming = snapshot
        .task_relations
        .iter()
        .filter(|relation| relation.to_task_id == task_id)
        .map(|relation| {
            (
                relation.id,
                incoming_label(relation.kind),
                relation.from_task_id,
            )
        });
    outgoing
        .chain(incoming)
        .filter_map(|(relation_id, label, other_id)| {
            tasks.get(&other_id).map(|other| RelationRow {
                relation_id,
                label,
                other: other.clone(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedMilestone {
    pub dependency_id: i64,
    pub milestone_id: i64,
    pub key: String,
    pub title: String,
    pub done: bool,
}

fn milestone_is_done(snapshot: &BoardSnapshot, milestone_id: i64) -> bool {
    snapshot
        .milestones
        .iter()
        .find(|lane| lane.milestone.id == milestone_id)
        .is_some_and(|lane| {
            let buckets = &lane.buckets;
            let open = buckets.recorded.len() + buckets.ready.len() + buckets.in_progress.len();
            open == 0 && !buckets.done.is_empty()
        })
}

fn linked_milestones(
    snapshot: &BoardSnapshot,
    pairs: impl Iterator<Item = (i64, i64)>,
) -> Vec<LinkedMilestone> {
    let mut linked: Vec<LinkedMilestone> = pairs
        .filter_map(|(dependency_id, milestone_id)| {
            snapshot
                .milestones
                .iter()
                .find(|lane| lane.milestone.id == milestone_id)
                .map(|lane| LinkedMilestone {
                    dependency_id,
                    milestone_id,
                    key: lane.milestone.key.clone(),
                    title: lane.milestone.title.clone(),
                    done: milestone_is_done(snapshot, milestone_id),
                })
        })
        .collect();
    linked.sort_by_key(|milestone| milestone.milestone_id);
    linked
}

pub fn upstream_milestones(snapshot: &BoardSnapshot, milestone_id: i64) -> Vec<LinkedMilestone> {
    linked_milestones(
        snapshot,
        snapshot
            .milestone_dependencies
            .iter()
            .filter(|dependency| dependency.milestone_id == milestone_id)
            .map(|dependency| (dependency.id, dependency.depends_on_milestone_id)),
    )
}

pub fn downstream_milestones(snapshot: &BoardSnapshot, milestone_id: i64) -> Vec<LinkedMilestone> {
    linked_milestones(
        snapshot,
        snapshot
            .milestone_dependencies
            .iter()
            .filter(|dependency| dependency.depends_on_milestone_id == milestone_id)
            .map(|dependency| (dependency.id, dependency.milestone_id)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaneDependency {
    WaitsOn(Vec<String>),
    UpstreamDone(Vec<String>),
    Blocks(Vec<String>),
}

impl LaneDependency {
    pub fn keys(&self) -> String {
        match self {
            Self::WaitsOn(keys) | Self::UpstreamDone(keys) | Self::Blocks(keys) => keys.join(", "),
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::WaitsOn(_) => format!("Waits on {}", self.keys()),
            Self::UpstreamDone(_) => format!("{} done", self.keys()),
            Self::Blocks(_) => format!("Blocks {}", self.keys()),
        }
    }
}

pub fn lane_dependency(snapshot: &BoardSnapshot, milestone_id: i64) -> Option<LaneDependency> {
    let upstream = upstream_milestones(snapshot, milestone_id);
    if !upstream.is_empty() {
        let waiting: Vec<String> = upstream
            .iter()
            .filter(|milestone| !milestone.done)
            .map(|milestone| milestone.key.clone())
            .collect();
        return Some(if waiting.is_empty() {
            LaneDependency::UpstreamDone(
                upstream
                    .into_iter()
                    .map(|milestone| milestone.key)
                    .collect(),
            )
        } else {
            LaneDependency::WaitsOn(waiting)
        });
    }
    if milestone_is_done(snapshot, milestone_id) {
        return None;
    }
    let downstream: Vec<String> = downstream_milestones(snapshot, milestone_id)
        .into_iter()
        .map(|milestone| milestone.key)
        .collect();
    (!downstream.is_empty()).then_some(LaneDependency::Blocks(downstream))
}
