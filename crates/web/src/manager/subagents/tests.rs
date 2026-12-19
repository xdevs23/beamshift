// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    HarnessId, InvalidHarnessId, ManagerSubagentDetailResponse, ManagerSubagentDto,
    ManagerSubagentStatus, ManagerToolKind, ReasoningEffortLevel,
};

use crate::manager::tool_view::{ToolExecution, ToolRunStatus};

use super::drawer_state::{DrawerLoaderState, DrawerLoaderStatus, should_refetch_open_subagent};
use super::{
    extract_spawned_subagent_id, find_subagent_by_id, format_background_work_label,
    format_subagent_model_badge, format_subagent_status_label, format_subagent_subtitle,
    unlinked_running_subagents,
};

fn sample_subagent(
    id: i64,
    status: ManagerSubagentStatus,
    latest_activity: Option<&str>,
    summary: Option<&str>,
    error_message: Option<&str>,
) -> Result<ManagerSubagentDto, InvalidHarnessId> {
    Ok(ManagerSubagentDto {
        id,
        parent_conversation_id: 10,
        parent_subagent_id: None,
        role: String::from("researcher"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("test-model"),
        reasoning_effort: ReasoningEffortLevel::High,
        status,
        depth: 1,
        nudge_count: 0,
        summary: summary.map(str::to_owned),
        error_message: error_message.map(str::to_owned),
        has_result: summary.is_some(),
        latest_activity: latest_activity.map(str::to_owned),
        created_at: 100,
        updated_at: 120,
        finished_at: (status != ManagerSubagentStatus::Running).then_some(120),
    })
}

fn sample_detail(subagent: ManagerSubagentDto) -> ManagerSubagentDetailResponse {
    ManagerSubagentDetailResponse {
        subagent,
        task_prompt: String::from("Inspect routes"),
        blocks: Vec::new(),
        streaming_tails: Vec::new(),
        result_summary: None,
        result_content: None,
        result_submitted_at: None,
    }
}

fn sample_tool(name: &str, status: ToolRunStatus, output: Option<&str>) -> ToolExecution {
    ToolExecution {
        block_id: 1,
        call_id: String::from("call-1"),
        kind: ManagerToolKind::BoardWrite,
        name: name.to_owned(),
        label: String::from("Spawned subagent"),
        summary: String::new(),
        input: String::from("{}"),
        output: output.map(str::to_owned),
        status,
        task_id: None,
        draft_id: None,
        draft_kind: None,
        draft_path: None,
        status_label: None,
        description: None,
        quotes: Vec::new(),
    }
}

#[test]
fn extracts_spawned_subagent_id_only_from_successful_spawn_results() {
    let full_summary_output = r#"{
        "subagent_id": 42,
        "role": "researcher",
        "status": "running",
        "harness": "pi",
        "model": "test-model",
        "reasoning_effort": "high",
        "workspace_subdir": "analysis",
        "depth": 1,
        "nudge_count": 0,
        "summary": null,
        "error_message": null,
        "has_result": false,
        "created_at": 100,
        "updated_at": 100,
        "finished_at": null
    }"#;
    let ok = sample_tool(
        "subagent_spawn",
        ToolRunStatus::Done,
        Some(full_summary_output),
    );
    assert_eq!(extract_spawned_subagent_id(&ok), Some(42));

    let failed = sample_tool(
        "subagent_spawn",
        ToolRunStatus::Error,
        Some(r#"{"subagent_id":42}"#),
    );
    assert_eq!(extract_spawned_subagent_id(&failed), None);

    let other_tool = sample_tool(
        "subagent_stop",
        ToolRunStatus::Done,
        Some(r#"{"subagent_id":42}"#),
    );
    assert_eq!(extract_spawned_subagent_id(&other_tool), None);

    let malformed = sample_tool("subagent_spawn", ToolRunStatus::Done, Some("not-json"));
    assert_eq!(extract_spawned_subagent_id(&malformed), None);

    let missing_output = sample_tool("subagent_spawn", ToolRunStatus::Running, None);
    assert_eq!(extract_spawned_subagent_id(&missing_output), None);
}

#[test]
fn includes_unlinked_top_level_running_subagents_and_skips_linked_or_terminal()
-> Result<(), InvalidHarnessId> {
    let linked_top = sample_subagent(
        1,
        ManagerSubagentStatus::Running,
        Some("Read routes.rs"),
        None,
        None,
    )?;
    let unlinked_top = sample_subagent(
        2,
        ManagerSubagentStatus::Running,
        Some("Thinking"),
        None,
        None,
    )?;
    let completed_top = sample_subagent(
        3,
        ManagerSubagentStatus::Completed,
        None,
        Some("Done"),
        None,
    )?;
    let list = vec![linked_top, unlinked_top, completed_top];

    assert_eq!(find_subagent_by_id(&list, 2).map(|item| item.id), Some(2));
    assert!(find_subagent_by_id(&list, 99).is_none());

    let mut linked = HashSet::new();
    assert!(linked.insert(1));
    let unlinked = unlinked_running_subagents(&list, &linked);
    assert_eq!(unlinked.len(), 1);
    assert_eq!(unlinked[0].id, 2);
    assert_eq!(unlinked[0].parent_subagent_id, None);
    assert_eq!(unlinked[0].depth, 1);
    Ok(())
}

#[test]
fn excludes_nested_child_subagents_from_unlinked_running_strip() -> Result<(), InvalidHarnessId> {
    let parent = sample_subagent(
        1,
        ManagerSubagentStatus::Running,
        Some("Coordinating"),
        None,
        None,
    )?;
    let mut nested_child = sample_subagent(
        2,
        ManagerSubagentStatus::Running,
        Some("Checking files"),
        None,
        None,
    )?;
    nested_child.parent_subagent_id = Some(parent.id);
    nested_child.depth = 2;

    let list = vec![parent, nested_child];
    let mut linked = HashSet::new();
    assert!(linked.insert(1));

    let unlinked = unlinked_running_subagents(&list, &linked);
    assert!(unlinked.is_empty());

    let unlinked_none_linked = unlinked_running_subagents(&list, &HashSet::new());
    assert_eq!(unlinked_none_linked.len(), 1);
    assert_eq!(unlinked_none_linked[0].id, 1);
    Ok(())
}

#[test]
fn formats_background_work_labels_and_subagent_subtitles() -> Result<(), InvalidHarnessId> {
    let running_a = sample_subagent(
        1,
        ManagerSubagentStatus::Running,
        Some("Read crates/server/src/routes.rs\nsecond line"),
        None,
        None,
    )?;
    let running_b = sample_subagent(2, ManagerSubagentStatus::Running, None, None, None)?;
    let completed = sample_subagent(
        3,
        ManagerSubagentStatus::Completed,
        None,
        Some("Found 3 endpoints"),
        None,
    )?;
    let failed = sample_subagent(
        4,
        ManagerSubagentStatus::Failed,
        None,
        None,
        Some("VM disconnected"),
    )?;
    let stopped = sample_subagent(5, ManagerSubagentStatus::Stopped, None, None, None)?;

    assert_eq!(format_background_work_label(&[], false), None);
    assert_eq!(
        format_background_work_label(&[], true).as_deref(),
        Some("Subagent running\u{2026}")
    );
    assert_eq!(
        format_background_work_label(&[running_a.clone(), completed.clone()], true).as_deref(),
        Some("1 subagent running\u{2026}")
    );
    assert_eq!(
        format_background_work_label(&[running_a.clone(), running_b.clone()], true).as_deref(),
        Some("2 subagents running\u{2026}")
    );

    assert_eq!(
        format_subagent_subtitle(&running_a),
        "Read crates/server/src/routes.rs"
    );
    assert_eq!(format_subagent_subtitle(&running_b), "Running\u{2026}");
    assert_eq!(format_subagent_subtitle(&completed), "Found 3 endpoints");
    assert_eq!(format_subagent_subtitle(&failed), "VM disconnected");
    assert_eq!(format_subagent_subtitle(&stopped), "Stopped");
    assert_eq!(format_subagent_status_label(running_a.status), "Running");
    assert_eq!(
        format_subagent_model_badge(&running_a, |_| String::from("Pi")),
        "Pi \u{00b7} test-model \u{00b7} High"
    );
    Ok(())
}

#[test]
fn drawer_loader_state_coalesces_ticks_guards_generations_and_resets() {
    let mut loader = DrawerLoaderState::new();
    assert_eq!(loader.generation, 0);
    assert_eq!(loader.status, DrawerLoaderStatus::Idle);

    let first_gen = loader.begin_or_mark_dirty(true);
    assert_eq!(first_gen, Some(1));
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: false });

    assert_eq!(loader.begin_or_mark_dirty(false), None);
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: true });
    assert_eq!(loader.begin_or_mark_dirty(false), None);
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: true });

    assert!(loader.take_dirty_or_idle(1));
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: false });

    assert!(!loader.take_dirty_or_idle(1));
    assert_eq!(loader.status, DrawerLoaderStatus::Idle);

    let same_ctx_gen = loader.begin_or_mark_dirty(false);
    assert_eq!(same_ctx_gen, Some(1));

    let switched_gen = loader.begin_or_mark_dirty(true);
    assert_eq!(switched_gen, Some(2));
    assert!(!loader.take_dirty_or_idle(1));
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: false });

    loader.mark_idle_if_generation(1);
    assert_eq!(loader.status, DrawerLoaderStatus::InFlight { dirty: false });

    loader.reset();
    assert_eq!(loader.generation, 3);
    assert_eq!(loader.status, DrawerLoaderStatus::Idle);
    assert!(!loader.take_dirty_or_idle(2));

    let post_reset_gen = loader.begin_or_mark_dirty(false);
    assert_eq!(post_reset_gen, Some(3));
    loader.mark_idle_if_generation(3);
    assert_eq!(loader.status, DrawerLoaderStatus::Idle);
}

#[test]
fn should_refetch_open_subagent_only_when_missing_running_or_stale() -> Result<(), InvalidHarnessId>
{
    let running = sample_subagent(1, ManagerSubagentStatus::Running, None, None, None)?;
    let completed = sample_subagent(
        1,
        ManagerSubagentStatus::Completed,
        None,
        Some("Done"),
        None,
    )?;
    let mut newer_completed = completed.clone();
    newer_completed.updated_at = completed.updated_at + 10;
    let stopped = sample_subagent(1, ManagerSubagentStatus::Stopped, None, None, None)?;

    assert!(should_refetch_open_subagent(None, None));
    assert!(should_refetch_open_subagent(None, Some(&completed)));

    let running_detail = sample_detail(running.clone());
    assert!(should_refetch_open_subagent(Some(&running_detail), None));
    assert!(should_refetch_open_subagent(
        Some(&running_detail),
        Some(&completed)
    ));

    let completed_detail = sample_detail(completed.clone());
    assert!(!should_refetch_open_subagent(Some(&completed_detail), None));
    assert!(!should_refetch_open_subagent(
        Some(&completed_detail),
        Some(&completed)
    ));
    assert!(should_refetch_open_subagent(
        Some(&completed_detail),
        Some(&newer_completed)
    ));
    assert!(should_refetch_open_subagent(
        Some(&completed_detail),
        Some(&stopped)
    ));
    assert!(should_refetch_open_subagent(
        Some(&completed_detail),
        Some(&running)
    ));
    Ok(())
}
