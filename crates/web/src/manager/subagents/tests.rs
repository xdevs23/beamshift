// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, InvalidHarnessId, ManagerSubagentDetailResponse, ManagerSubagentDto,
    ManagerSubagentStatus, ManagerToolKind, ReasoningEffortLevel,
};

use crate::manager::tool_view::{ToolExecution, ToolRunStatus};

use super::drawer_state::{DrawerLoaderState, DrawerLoaderStatus, should_refetch_open_subagent};
use super::{
    extract_spawned_subagent_id, find_subagent_by_id, format_subagent_model_badge,
    format_subagent_status_label, format_subagent_subtitle, subagent_status_text_class,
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
        review: None,
    })
}

fn sample_detail(subagent: ManagerSubagentDto) -> ManagerSubagentDetailResponse {
    ManagerSubagentDetailResponse {
        subagent,
        task_prompt: String::from("Inspect routes"),
        invocation: None,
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
    Ok(())
}

#[test]
fn formats_subagent_subtitles_and_badges() -> Result<(), InvalidHarnessId> {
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

    assert_eq!(
        format_subagent_subtitle(&running_a),
        "Read crates/server/src/routes.rs"
    );
    assert_eq!(format_subagent_subtitle(&running_b), "Running\u{2026}");
    assert_eq!(format_subagent_subtitle(&completed), "Found 3 endpoints");
    assert_eq!(format_subagent_subtitle(&failed), "VM disconnected");
    assert_eq!(format_subagent_subtitle(&stopped), "Stopped");
    assert_eq!(format_subagent_status_label(running_a.status), "Running");
    assert!(
        subagent_status_text_class(ManagerSubagentStatus::Running, false)
            .contains("bs-shimmer-live")
    );
    assert!(
        !subagent_status_text_class(ManagerSubagentStatus::Running, true)
            .contains("bs-shimmer-live")
    );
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

#[test]
fn code_review_seed_parsing_and_lens_labels() -> Result<(), Box<dyn std::error::Error>> {
    use super::code_review_lens::is_code_review_tool;
    use super::code_review_model::{
        format_skipped_lenses_summary, lens_display_info, parse_code_review_tool_seed,
    };

    let review_tool = ToolExecution {
        block_id: 77,
        call_id: String::from("call-review"),
        kind: ManagerToolKind::BoardWrite,
        name: String::from("code_review"),
        label: String::from("Started code review"),
        summary: String::new(),
        input: String::from(
            r#"{"workspace_subdir":"crates/web","base_ref":"main","previous_findings":"prior"}"#,
        ),
        output: Some(String::from(
            r##"{"review_group_id":19,"board_task_key":"#372","touched_file_count":14,"skipped_lenses":[{"id":"ui-copy","title":"UI, UX & Copywriting","reason":"no UI files"}]}"##,
        )),
        status: ToolRunStatus::Done,
        task_id: None,
        draft_id: None,
        draft_kind: None,
        draft_path: None,
        status_label: None,
        description: None,
        quotes: Vec::new(),
    };
    assert!(is_code_review_tool(&review_tool));
    let seed = parse_code_review_tool_seed(&review_tool).ok_or("expected seed")?;
    assert_eq!(seed.review_group_id, Some(19));
    assert_eq!(seed.workspace_subdir, "crates/web");
    assert_eq!(seed.base_ref.as_deref(), Some("main"));
    assert_eq!(seed.board_task_key.as_deref(), Some("#372"));
    assert_eq!(seed.touched_file_count, 14);
    assert!(seed.is_rereview);
    assert_eq!(
        format_skipped_lenses_summary(&seed.skipped_lenses),
        "1 skipped \u{00b7} UI & Copy"
    );
    assert_eq!(
        lens_display_info("scope-hygiene", "Scope, Rules & Hygiene").full_name,
        "Scope & Hygiene"
    );
    assert_eq!(
        lens_display_info("security-privacy", "Security & Privacy").tab_name,
        "Security"
    );
    Ok(())
}

fn sample_review_lens(
    id: i64,
    lens_id: &str,
    status: ManagerSubagentStatus,
    verdict: beamshift_contracts::CodeReviewVerdictDto,
) -> Result<ManagerSubagentDto, InvalidHarnessId> {
    use beamshift_contracts::{CodeReviewSkippedLensDto, ManagerSubagentReviewDto};

    let mut sub = sample_subagent(id, status, Some("Reading diff"), Some("Done"), None)?;
    sub.review = Some(ManagerSubagentReviewDto {
        review_group_id: 19,
        lens_id: lens_id.to_owned(),
        lens_title: lens_id.to_owned(),
        base_ref: Some(String::from("main")),
        workspace_subdir: String::from("crates/web"),
        board_task_key: Some(String::from("#372")),
        touched_file_count: 14,
        is_rereview: false,
        skipped_lenses: vec![CodeReviewSkippedLensDto {
            id: String::from("derived-values"),
            title: String::from("Derived Values & Anti-Limits"),
            reason: String::from("no tunables touched"),
        }],
        verdict,
    });
    Ok(sub)
}

#[test]
fn code_review_grouping_verdicts_and_sibling_navigation() -> Result<(), Box<dyn std::error::Error>>
{
    use beamshift_contracts::{CodeReviewVerdictDto, CodeReviewVerdictKind};

    use super::code_review_model::{
        CodeReviewAggregateStatus, LensVisualState, build_code_review_group_summary,
        sibling_review_group_for_subagent, step_sibling_lens_id,
    };

    let mixed = vec![
        sample_review_lens(
            102,
            "security-privacy",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictDto {
                kind: CodeReviewVerdictKind::Findings,
                finding_count: 2,
            },
        )?,
        sample_review_lens(
            101,
            "correctness",
            ManagerSubagentStatus::Running,
            CodeReviewVerdictDto {
                kind: CodeReviewVerdictKind::Pending,
                finding_count: 0,
            },
        )?,
        sample_review_lens(
            103,
            "quality",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictDto {
                kind: CodeReviewVerdictKind::Clean,
                finding_count: 0,
            },
        )?,
    ];
    let summary =
        build_code_review_group_summary(&mixed, 19, &[], &|_| String::from("Pi")).ok_or("group")?;
    assert_eq!(summary.aggregate, CodeReviewAggregateStatus::Running);
    assert!(summary.default_open);
    assert_eq!(summary.done_count, 2);
    assert_eq!(summary.running_count, 1);
    assert_eq!(summary.total_findings, 2);
    assert_eq!(
        summary
            .lenses
            .iter()
            .map(|lens| lens.lens_id.as_str())
            .collect::<Vec<_>>(),
        vec!["correctness", "security-privacy", "quality"]
    );
    assert_eq!(summary.lenses[1].visual_state, LensVisualState::Findings);
    assert_eq!(summary.lenses[1].pill_label(), "2 findings");
    assert_eq!(summary.lenses[2].visual_state, LensVisualState::Clean);

    let sibling = sibling_review_group_for_subagent(&mixed, 102, &|_| String::from("Pi"))
        .ok_or("siblings")?;
    assert_eq!(
        step_sibling_lens_id(&sibling.lenses, 101, "ArrowLeft"),
        Some(103)
    );
    assert_eq!(
        step_sibling_lens_id(&sibling.lenses, 103, "ArrowRight"),
        Some(101)
    );
    assert_eq!(
        step_sibling_lens_id(&sibling.lenses, 102, "ArrowRight"),
        Some(103)
    );
    assert_eq!(
        step_sibling_lens_id(&sibling.lenses, 102, "Home"),
        Some(101)
    );
    assert_eq!(step_sibling_lens_id(&sibling.lenses, 101, "End"), Some(103));
    assert_eq!(step_sibling_lens_id(&sibling.lenses, 101, "Home"), None);
    assert_eq!(step_sibling_lens_id(&sibling.lenses, 103, "End"), None);

    let all_clean = vec![
        sample_review_lens(
            201,
            "correctness",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictDto {
                kind: CodeReviewVerdictKind::Clean,
                finding_count: 0,
            },
        )?,
        sample_review_lens(
            202,
            "architecture",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictDto {
                kind: CodeReviewVerdictKind::Clean,
                finding_count: 0,
            },
        )?,
    ];
    let clean_summary =
        build_code_review_group_summary(&all_clean, 19, &[], &|_| String::from("Pi"))
            .ok_or("clean")?;
    assert_eq!(clean_summary.aggregate, CodeReviewAggregateStatus::Clean);
    assert!(!clean_summary.default_open);
    Ok(())
}

#[test]
fn failed_to_spawn_lens_prevents_false_all_clean_and_renders_all_rows()
-> Result<(), Box<dyn std::error::Error>> {
    use beamshift_contracts::{CodeReviewVerdictDto, CodeReviewVerdictKind};

    use super::code_review_model::{
        CodeReviewAggregateStatus, LensVisualState, build_code_review_group_summary,
        parse_code_review_tool_seed,
    };

    let review_tool = sample_tool(
        "code_review",
        ToolRunStatus::Done,
        Some(
            r#"{
                "review_group_id": 19,
                "reviewers": [
                    {"lens_id": "correctness", "title": "Correctness", "subagent_id": 301, "status": "running"},
                    {"lens_id": "architecture", "title": "Architecture", "subagent_id": 302, "status": "running"},
                    {"lens_id": "security-privacy", "title": "Security & Privacy", "error": "Security model role unavailable"},
                    {"lens_id": "quality", "title": "Code Quality", "subagent_id": 304, "status": "running"},
                    {"lens_id": "scope-hygiene", "title": "Scope & Hygiene", "subagent_id": 305, "status": "running"}
                ]
            }"#,
        ),
    );
    let seed = parse_code_review_tool_seed(&review_tool).ok_or("seed")?;
    assert_eq!(seed.failed_spawns.len(), 1);
    assert_eq!(seed.failed_spawns[0].lens_id, "security-privacy");
    assert_eq!(
        seed.failed_spawns[0].error,
        "Security model role unavailable"
    );

    let clean_verdict = CodeReviewVerdictDto {
        kind: CodeReviewVerdictKind::Clean,
        finding_count: 0,
    };
    let four_clean = vec![
        sample_review_lens(
            301,
            "correctness",
            ManagerSubagentStatus::Completed,
            clean_verdict,
        )?,
        sample_review_lens(
            302,
            "architecture",
            ManagerSubagentStatus::Completed,
            clean_verdict,
        )?,
        sample_review_lens(
            304,
            "quality",
            ManagerSubagentStatus::Completed,
            clean_verdict,
        )?,
        sample_review_lens(
            305,
            "scope-hygiene",
            ManagerSubagentStatus::Completed,
            clean_verdict,
        )?,
    ];
    let summary = build_code_review_group_summary(&four_clean, 19, &seed.failed_spawns, &|_| {
        String::from("Pi")
    })
    .ok_or("summary")?;

    assert_eq!(summary.lenses.len(), 5);
    assert_eq!(summary.failed_count, 1);
    assert_eq!(summary.done_count, 5);
    assert_eq!(
        summary.aggregate,
        CodeReviewAggregateStatus::Failed {
            failed_count: 1,
            total_findings: 0,
        }
    );
    assert!(summary.default_open);
    let failed_row = summary
        .lenses
        .iter()
        .find(|lens| lens.lens_id == "security-privacy")
        .ok_or("failed row")?;
    assert_eq!(failed_row.subagent_id, None);
    assert_eq!(failed_row.visual_state, LensVisualState::Failed);
    assert_eq!(failed_row.summary, "Security model role unavailable");
    Ok(())
}

#[test]
fn explicit_code_review_card_intent_survives_running_to_clean_transition() {
    use std::collections::HashSet;

    use crate::manager::tool_view::ExpandKey;

    use super::code_review_model::{is_code_review_card_open, set_code_review_card_open};

    let mut expanded = HashSet::<ExpandKey>::new();
    assert!(is_code_review_card_open(&expanded, 19, true));

    set_code_review_card_open(&mut expanded, 19, false);
    assert!(expanded.contains(&ExpandKey::CodeReviewClosed(19)));
    assert!(!expanded.contains(&ExpandKey::CodeReviewOpen(19)));
    assert!(!is_code_review_card_open(&expanded, 19, true));

    assert!(!is_code_review_card_open(&expanded, 19, false));

    set_code_review_card_open(&mut expanded, 19, true);
    assert!(expanded.contains(&ExpandKey::CodeReviewOpen(19)));
    assert!(!expanded.contains(&ExpandKey::CodeReviewClosed(19)));
    assert!(is_code_review_card_open(&expanded, 19, false));
}

fn sample_spawn_invocation_dto()
-> Result<beamshift_contracts::ManagerSubagentInvocationDto, InvalidHarnessId> {
    use beamshift_contracts::{
        ManagerSubagentInvocationDto, ParameterOriginWire, ParameterProvenanceWire,
        SubagentEffortSourceWire, SubagentInvocationSourceWire, SubagentModelSourceWire,
    };

    Ok(ManagerSubagentInvocationDto {
        source_tool: SubagentInvocationSourceWire::SubagentSpawn,
        raw_arguments_json: String::from(
            r#"{"role":"designer","skill_role":"designer","model":"claude-opus-4-6","scoped_task_id":373,"allow_nested_subagents":false,"prompt":"Polish draft"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: Some(String::from("claude-opus-4-6")),
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSourceWire::ExplicitOverride,
        reasoning_effort: ReasoningEffortLevel::High,
        reasoning_effort_source: SubagentEffortSourceWire::ModelDefault,
        requested_reasoning_effort: None,
        skill_role: String::from("designer"),
        skill_role_origin: ParameterOriginWire::Explicit,
        actions: vec![String::from("design_ui")],
        explicit_actions: vec![String::from("design_ui")],
        workspace_subdir: String::new(),
        workspace_subdir_origin: ParameterOriginWire::Defaulted,
        read_only: false,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenanceWire::Explicit,
        scoped_task_id: Some(373),
        scoped_task_id_origin: ParameterOriginWire::Explicit,
        allowed_permissions: Some(vec![String::from("board:tasks:read")]),
        allowed_permissions_provenance: ParameterProvenanceWire::Explicit,
        allowed_tracks: None,
        allowed_target_statuses: None,
        allowed_subtask_target_statuses: None,
        code_review: None,
    })
}

fn sample_review_invocation_dto()
-> Result<beamshift_contracts::ManagerSubagentInvocationDto, InvalidHarnessId> {
    use beamshift_contracts::{
        CodeReviewTaskSourceWire, ManagerSubagentCodeReviewInvocationDto,
        ManagerSubagentInvocationDto, ModelRoleWire, ParameterOriginWire, ParameterProvenanceWire,
        SubagentEffortSourceWire, SubagentInvocationSourceWire, SubagentModelSourceWire,
    };

    Ok(ManagerSubagentInvocationDto {
        source_tool: SubagentInvocationSourceWire::CodeReview,
        raw_arguments_json: String::from(
            r#"{"base_ref":"main","task_id":356,"focus":"Check sync"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: None,
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSourceWire::RoleDefault {
            role: ModelRoleWire::CodeReviewer,
        },
        reasoning_effort: ReasoningEffortLevel::High,
        reasoning_effort_source: SubagentEffortSourceWire::RoleDefault,
        requested_reasoning_effort: None,
        skill_role: String::from("reviewer"),
        skill_role_origin: ParameterOriginWire::Defaulted,
        actions: vec![String::from("writing_rust")],
        explicit_actions: Vec::new(),
        workspace_subdir: String::from("crates/web"),
        workspace_subdir_origin: ParameterOriginWire::Explicit,
        read_only: true,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenanceWire::EnforcedReadOnly,
        scoped_task_id: None,
        scoped_task_id_origin: ParameterOriginWire::Defaulted,
        allowed_permissions: Some(vec![
            String::from("git:read"),
            String::from("subagent:submit_result"),
        ]),
        allowed_permissions_provenance: ParameterProvenanceWire::EnforcedReadOnly,
        allowed_tracks: None,
        allowed_target_statuses: None,
        allowed_subtask_target_statuses: None,
        code_review: Some(ManagerSubagentCodeReviewInvocationDto {
            lens_id: String::from("correctness"),
            lens_title: String::from("Correctness, Completeness & Performance"),
            base_ref: Some(String::from("main")),
            task_id: Some(356),
            task_id_source: Some(CodeReviewTaskSourceWire::Explicit),
            requested_lenses: None,
            author_model: Some(String::from("gemini-4-neon")),
            author_model_origin: ParameterOriginWire::Defaulted,
            focus: Some(String::from("Check sync")),
            has_author_summary: false,
            has_previous_findings: false,
        }),
    })
}

#[test]
fn invocation_view_model_handles_spawn_code_review_and_legacy_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    use super::invocation_model::{InvocationParamValue, build_invocation_view_model};
    use super::json_tokens::{JsonTokenKind, tokenize_json};

    let sub = sample_subagent(
        499,
        ManagerSubagentStatus::Completed,
        None,
        Some("Done"),
        None,
    )?;

    let legacy_vm = build_invocation_view_model(&sample_detail(sub.clone()));
    assert_eq!(legacy_vm.source_tool_label, None);
    assert_eq!(legacy_vm.raw_json_pretty, None);
    assert!(legacy_vm.defaults.is_empty());
    assert!(legacy_vm.params.iter().any(|row| row.key == "role"));
    assert!(legacy_vm.params.iter().any(|row| row.key == "model"));
    assert_eq!(legacy_vm.prompt.as_deref(), Some("Inspect routes"));

    let mut spawn_detail = sample_detail(sub.clone());
    spawn_detail.invocation = Some(sample_spawn_invocation_dto()?);
    let spawn_vm = build_invocation_view_model(&spawn_detail);
    assert_eq!(spawn_vm.source_tool_label, Some("subagent_spawn"));
    assert!(spawn_vm.raw_json_pretty.is_some());
    assert!(spawn_vm.params.iter().any(|row| {
        row.key == "scoped_task_id" && row.value == InvocationParamValue::TaskLink(373)
    }));
    assert!(
        spawn_vm
            .params
            .iter()
            .any(|row| { row.key == "model" && row.note.as_deref() == Some("explicit override") })
    );
    assert!(
        spawn_vm
            .defaults
            .iter()
            .any(|row| row.key == "workspace_subdir")
    );
    assert!(spawn_vm.defaults.iter().any(|row| {
        row.key == "reasoning_effort" && row.note.as_deref() == Some("model default")
    }));

    let mut review_detail = sample_detail(sub);
    review_detail.invocation = Some(sample_review_invocation_dto()?);
    let review_vm = build_invocation_view_model(&review_detail);
    assert_eq!(review_vm.source_tool_label, Some("code_review"));
    assert!(
        review_vm
            .params
            .iter()
            .any(|row| { row.key == "read_only" && row.value == InvocationParamValue::LockTrue })
    );
    assert!(review_vm.params.iter().any(|row| {
        row.key == "model" && row.note.as_deref() == Some("via Code Reviewer role default")
    }));
    assert!(
        !review_vm
            .params
            .iter()
            .any(|row| row.key == "reasoning_effort")
    );
    assert!(review_vm.defaults.iter().any(|row| {
        row.key == "reasoning_effort" && row.note.as_deref() == Some("role default")
    }));
    assert!(
        review_vm.params.iter().any(|row| {
            row.key == "task_id" && row.value == InvocationParamValue::TaskLink(356)
        })
    );
    assert!(
        review_vm
            .defaults
            .iter()
            .any(|row| row.key == "author_model")
    );

    let tokens =
        tokenize_json("{\n  \"task_id\": 373,\n  \"read_only\": true,\n  \"note\": null\n}");
    assert!(
        tokens
            .iter()
            .any(|t| t.kind == JsonTokenKind::Key && t.text == "\"task_id\"")
    );
    assert!(
        tokens
            .iter()
            .any(|t| t.kind == JsonTokenKind::Number && t.text == "373")
    );
    assert!(
        tokens
            .iter()
            .any(|t| t.kind == JsonTokenKind::Bool && t.text == "true")
    );
    assert!(
        tokens
            .iter()
            .any(|t| t.kind == JsonTokenKind::Null && t.text == "null")
    );
    Ok(())
}

#[test]
fn invocation_view_model_shows_fallback_read_only_overrides_inferred_actions_and_empty_lists()
-> Result<(), Box<dyn std::error::Error>> {
    use beamshift_contracts::{
        CodeReviewTaskSourceWire, ParameterOriginWire, ParameterProvenanceWire,
        SubagentEffortSourceWire,
    };

    use super::invocation_model::{
        InvocationParamValue, build_invocation_view_model, empty_chips_placeholder,
    };

    let sub = sample_subagent(
        501,
        ManagerSubagentStatus::Completed,
        None,
        Some("Done"),
        None,
    )?;

    let mut inv = sample_spawn_invocation_dto()?;
    inv.resolved_model = String::from("claude-sonnet-4-6");
    inv.initial_resolved_model = Some(String::from("claude-opus-4-6"));
    inv.reasoning_effort = ReasoningEffortLevel::Medium;
    inv.reasoning_effort_source = SubagentEffortSourceWire::AdjustedForModel;
    inv.requested_reasoning_effort = Some(ReasoningEffortLevel::XHigh);
    inv.read_only = true;
    inv.allow_nested_subagents = false;
    inv.allow_nested_subagents_provenance = ParameterProvenanceWire::OverriddenReadOnly;
    inv.allowed_permissions = Some(Vec::new());
    inv.allowed_permissions_provenance = ParameterProvenanceWire::OverriddenReadOnly;
    inv.scoped_task_id = Some(42);
    inv.scoped_task_id_origin = ParameterOriginWire::Defaulted;
    inv.explicit_actions = vec![String::from("writing_rust")];
    inv.actions = vec![
        String::from("security_and_privacy"),
        String::from("writing_rust"),
    ];

    let mut detail = sample_detail(sub.clone());
    detail.invocation = Some(inv);
    let vm = build_invocation_view_model(&detail);

    assert!(vm.params.iter().any(|row| {
        row.key == "model"
            && row.value == InvocationParamValue::Text(String::from("claude-sonnet-4-6"))
            && row.note.as_deref() == Some("explicit override, fell back from claude-opus-4-6")
    }));
    assert!(vm.params.iter().any(|row| {
        row.key == "reasoning_effort"
            && row.value == InvocationParamValue::Chip(String::from("medium"))
            && row.note.as_deref() == Some("adjusted for model, requested xhigh")
    }));
    assert!(vm.params.iter().any(|row| {
        row.key == "allow_nested_subagents"
            && row.value == InvocationParamValue::Bool(false)
            && row.note.as_deref() == Some("enforced read-only, requested true")
    }));
    assert!(vm.params.iter().any(|row| {
        row.key == "allowed_permissions"
            && row.value == InvocationParamValue::Chips(Vec::new())
            && row.note.as_deref() == Some("filtered for read-only")
    }));
    assert_eq!(empty_chips_placeholder(&[]), Some("[]"));
    assert_eq!(empty_chips_placeholder(&[String::from("git:read")]), None);

    assert!(vm.defaults.iter().any(|row| {
        row.key == "scoped_task_id"
            && row.value == InvocationParamValue::TaskLink(42)
            && row.note.as_deref() == Some("inherited from parent")
    }));
    assert!(vm.params.iter().any(|row| {
        row.key == "actions"
            && row.value == InvocationParamValue::Chips(vec![String::from("writing_rust")])
    }));
    assert!(vm.defaults.iter().any(|row| {
        row.key == "actions"
            && row.value == InvocationParamValue::Chips(vec![String::from("security_and_privacy")])
            && row.note.as_deref() == Some("inferred from role")
    }));

    let mut review_inv = sample_review_invocation_dto()?;
    review_inv.reasoning_effort_source = SubagentEffortSourceWire::InheritedFromParent;
    if let Some(ref mut cr) = review_inv.code_review {
        cr.task_id_source = Some(CodeReviewTaskSourceWire::ParentScopedTask);
    }
    let mut review_detail = sample_detail(sub);
    review_detail.invocation = Some(review_inv);
    let review_vm = build_invocation_view_model(&review_detail);
    assert!(review_vm.defaults.iter().any(|row| {
        row.key == "task_id"
            && row.value == InvocationParamValue::TaskLink(356)
            && row.note.as_deref() == Some("from parent scoped task")
    }));
    assert!(review_vm.defaults.iter().any(|row| {
        row.key == "reasoning_effort" && row.note.as_deref() == Some("inherited from parent")
    }));
    Ok(())
}

#[test]
fn invocation_url_state_helpers_toggle_open_raw_json_and_defaults() {
    use std::collections::HashSet;

    use crate::manager::tool_view::ExpandKey;

    use super::invocation_section::{
        is_invocation_defaults_open, is_invocation_open, is_invocation_raw_json,
        set_invocation_open, set_invocation_raw_json, toggle_invocation_defaults,
    };

    let mut expanded = HashSet::<ExpandKey>::new();
    assert!(is_invocation_open(&expanded, 501));
    assert!(!is_invocation_raw_json(&expanded, 501));
    assert!(!is_invocation_defaults_open(&expanded, 501));

    set_invocation_open(&mut expanded, 501, false);
    assert!(!is_invocation_open(&expanded, 501));
    assert!(expanded.contains(&ExpandKey::InvocationClosed(501)));

    set_invocation_raw_json(&mut expanded, 501, true);
    assert!(is_invocation_open(&expanded, 501));
    assert!(is_invocation_raw_json(&expanded, 501));
    assert!(expanded.contains(&ExpandKey::InvocationRawJson(501)));
    assert!(!expanded.contains(&ExpandKey::InvocationClosed(501)));

    toggle_invocation_defaults(&mut expanded, 501);
    assert!(is_invocation_defaults_open(&expanded, 501));
    assert!(expanded.contains(&ExpandKey::InvocationDefaults(501)));
    toggle_invocation_defaults(&mut expanded, 501);
    assert!(!is_invocation_defaults_open(&expanded, 501));
}
