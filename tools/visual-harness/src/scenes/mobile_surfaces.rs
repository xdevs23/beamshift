// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    AgentSessionStatusWire, BoardSnapshot, ClaimIsolationModeWire, ClaimJumpTargetWire,
    ClaimLivenessWire, CuratedModelEntryDto, GetServerDraftResponse, GitHeadState, GitRepoSnapshot,
    GitRepoStatus, GitStatusResponse, HarnessId, HeadlessSessionSummary, HostCommandSnapshotRecord,
    ManagerBlockDto, ManagerBlockPayloadDto, ManagerBlocksTailResponse, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHistoryWindowDto,
    ManagerOwningVmDto, ManagerOwningVmState, ManagerRole, ManagerTailDeltaDto, ManagerToolKind,
    ManagerToolPresentationDto, MilestoneLane, MilestoneRecord, ModelEntrySourceWire,
    ModelsSettingsHarnessDto, ModelsSettingsResponse, ProjectBranchesResponse,
    ProjectSessionMutexDto, ProjectSessionMutexModeWire, ProjectWorktreeRecord,
    ReasoningEffortLevel, ScratchSummary, StatusBuckets, SubTaskRecord, TaskCheckoutDto,
    TaskClaimDto, TaskRecord, TaskStatusWire, TaskTrackWire, TaskTypeWire,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{HarnessError, HarnessResult};
use crate::png_codec::synthetic_card_png;
use crate::receipt::{
    FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, ThemeChoice, VariantConfig,
};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, base_shell_fixtures, clean_git_status, default_catalog, default_dashboard_snapshot,
    harness_id, settings_access_fixtures,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "mobile-surfaces",
    purpose: "Audit mobile UI geometry, wrapping, overlap, and viewport bounds across Sessions running multi-clause chains, mobile chat drawer, worktree selector popover, Board task inspector, Settings > Models, and Scratch headless chat.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/mobile_surfaces.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: mobile_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

const WORKTREE_TASK_266_ID: &str = "wt-task-266";
const WORKTREE_TASK_266_BRANCH: &str = "task/266-unified-sessions";
const WORKTREE_TASK_266_PATH: &str = "/workspace/beamshift/.worktrees/wt-task-266";
const ATTACHED_SHOT_FILENAME: &str = "attached-shot.png";
const ATTACHED_SHOT_PATH: &str =
    "/home/simao/.local/share/beamshift/manager-workspaces/conv-301/attachments/attached-shot.png";

fn mobile_variants() -> Vec<VariantConfig> {
    vec![
        VariantConfig {
            name: String::from("mobile-dark"),
            width: 390,
            height: 844,
            locale: String::from("en-US"),
            theme: ThemeChoice::Dark,
        },
        VariantConfig {
            name: String::from("mobile-light"),
            width: 390,
            height: 844,
            locale: String::from("en-US"),
            theme: ThemeChoice::Light,
        },
        VariantConfig {
            name: String::from("mobile-narrow"),
            width: 360,
            height: 800,
            locale: String::from("en-US"),
            theme: ThemeChoice::Dark,
        },
    ]
}

fn active_session_mutex() -> ProjectSessionMutexDto {
    ProjectSessionMutexDto {
        mode: ProjectSessionMutexModeWire::ManagedActive,
        blocking_labels: vec![String::from("Session #301")],
    }
}

fn fixture_worktrees() -> Vec<ProjectWorktreeRecord> {
    vec![
        ProjectWorktreeRecord {
            id: String::from("wt-primary"),
            project_id: String::from(PROJECT_ID),
            name: String::from("main"),
            branch: Some(String::from("main")),
            current_branch: Some(String::from("main")),
            dirty: false,
            exists: true,
            path: String::from("/workspace/beamshift"),
            is_primary: true,
            task_id: None,
            created_at: FIXED_CLOCK_START_MS - 86_400_000,
            updated_at: FIXED_CLOCK_START_MS - 120_000,
        },
        ProjectWorktreeRecord {
            id: String::from(WORKTREE_TASK_266_ID),
            project_id: String::from(PROJECT_ID),
            name: String::from(WORKTREE_TASK_266_BRANCH),
            branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
            current_branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
            dirty: true,
            exists: true,
            path: String::from(WORKTREE_TASK_266_PATH),
            is_primary: false,
            task_id: Some(266),
            created_at: FIXED_CLOCK_START_MS - 43_200_000,
            updated_at: FIXED_CLOCK_START_MS - 15_000,
        },
        ProjectWorktreeRecord {
            id: String::from("wt-task-267"),
            project_id: String::from(PROJECT_ID),
            name: String::from("task/267-checkout-resume"),
            branch: Some(String::from("task/267-checkout-resume")),
            current_branch: Some(String::from("task/267-checkout-resume")),
            dirty: true,
            exists: true,
            path: String::from("/workspace/beamshift/.worktrees/wt-task-267"),
            is_primary: false,
            task_id: Some(267),
            created_at: FIXED_CLOCK_START_MS - 21_600_000,
            updated_at: FIXED_CLOCK_START_MS - 60_000,
        },
    ]
}

fn task_worktree_git_status() -> GitStatusResponse {
    GitStatusResponse {
        is_primary_worktree: false,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Branch {
                name: String::from(WORKTREE_TASK_266_BRANCH),
                upstream: Some(format!("origin/{WORKTREE_TASK_266_BRANCH}")),
                ahead: 62,
                behind: 0,
            },
            has_remote: true,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            total_additions: 48,
            total_deletions: 19,
        }),
    }
}

struct ToolPairSpec<'a> {
    ts: i64,
    call_id: &'a str,
    name: &'a str,
    input: String,
    kind: ManagerToolKind,
    label: &'a str,
    summary: &'a str,
    output: &'a str,
}

fn push_tool_pair(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64, spec: ToolPairSpec<'_>) {
    let call_block_id = *next_id;
    *next_id += 1;
    let result_block_id = *next_id;
    *next_id += 1;

    blocks.push(ManagerBlockDto {
        id: call_block_id,
        created_at: spec.ts,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: spec.call_id.to_owned(),
            name: spec.name.to_owned(),
            input: spec.input,
            interactive: false,
            presentation: ManagerToolPresentationDto {
                kind: spec.kind,
                label: spec.label.to_owned(),
                summary: spec.summary.to_owned(),
                task_id: None,
                draft_id: None,
                draft_kind: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        },
    });
    blocks.push(ManagerBlockDto {
        id: result_block_id,
        created_at: spec.ts + 400,
        payload: ManagerBlockPayloadDto::ToolResult {
            call_id: spec.call_id.to_owned(),
            source_block_id: call_block_id,
            content: spec.output.to_owned(),
            render_version: 1,
            task_id: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        },
    });
}

fn push_thought(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64, ts: i64, text: &str) {
    let id = *next_id;
    *next_id += 1;
    blocks.push(ManagerBlockDto {
        id,
        created_at: ts,
        payload: ManagerBlockPayloadDto::Thinking {
            content: text.to_owned(),
        },
    });
}

fn append_read_and_edit_steps(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64, base: i64) {
    push_thought(
        blocks,
        next_id,
        base,
        "Checking how running multi-clause chains render on 360px and 390px viewports.",
    );
    for (idx, path) in [
        "crates/web/src/manager/exploration.rs",
        "crates/web/src/manager/railbar/stage_bar.rs",
        "crates/web/src/manager/session_controls.rs",
    ]
    .iter()
    .enumerate()
    {
        let offset = i64::try_from(idx).unwrap_or(0) * 2_000;
        let label = format!("Read {path}");
        push_tool_pair(
            blocks,
            next_id,
            ToolPairSpec {
                ts: base + 1_000 + offset,
                call_id: &format!("call-read-{idx}"),
                name: "read_file",
                input: json!({ "path": path }).to_string(),
                kind: ManagerToolKind::FileRead,
                label: &label,
                summary: path,
                output: "ok",
            },
        );
    }
    push_thought(
        blocks,
        next_id,
        base + 8_000,
        "Found running_pace branch using single-line ShimmerLine instead of wrapped clauses.",
    );
    push_tool_pair(
        blocks,
        next_id,
        ToolPairSpec {
            ts: base + 9_000,
            call_id: "call-edit-0",
            name: "edit_file",
            input: json!({ "path": "crates/web/src/manager/exploration.rs" }).to_string(),
            kind: ManagerToolKind::Edit,
            label: "Edited crates/web/src/manager/exploration.rs",
            summary: "crates/web/src/manager/exploration.rs",
            output: "updated",
        },
    );
}

fn append_attached_shot_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64, base: i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: base - 20_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from("Inspect the attached mobile screenshot first."),
            queued_from: None,
        },
    });
    *next_id += 1;
    push_tool_pair(
        blocks,
        next_id,
        ToolPairSpec {
            ts: base - 18_000,
            call_id: "call-read-attached-shot",
            name: "read_file",
            input: json!({ "path": ATTACHED_SHOT_PATH }).to_string(),
            kind: ManagerToolKind::FileRead,
            label: "Read attached-shot.png",
            summary: ATTACHED_SHOT_PATH,
            output: "Showing binary file of type image/png",
        },
    );
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: base - 15_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from(
                "Reviewed the attached screenshot; checking the live multi-clause chain next.",
            ),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn running_chain_blocks() -> Vec<ManagerBlockDto> {
    let mut blocks = Vec::new();
    let mut next_id = 1_i64;
    let base = FIXED_CLOCK_START_MS - 115_000;

    append_attached_shot_turn(&mut blocks, &mut next_id, base);

    blocks.push(ManagerBlockDto {
        id: next_id,
        created_at: FIXED_CLOCK_START_MS - 120_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from(
                "Audit mobile wrapping on running multi-clause chains and stage utility controls.",
            ),
            queued_from: None,
        },
    });
    next_id += 1;

    append_read_and_edit_steps(&mut blocks, &mut next_id, base);
    push_thought(
        &mut blocks,
        &mut next_id,
        base + 11_000,
        "Running format, clippy, and unit test verification across beamshift-web.",
    );
    for (idx, cmd) in [
        "cargo fmt --check",
        "cargo check -p beamshift-web",
        "cargo test -p beamshift-web chain_summary",
        "cargo clippy -p beamshift-web -- -D warnings",
    ]
    .iter()
    .enumerate()
    {
        let offset = i64::try_from(idx).unwrap_or(0) * 2_000;
        push_tool_pair(
            &mut blocks,
            &mut next_id,
            ToolPairSpec {
                ts: base + 12_000 + offset,
                call_id: &format!("call-cmd-{idx}"),
                name: "run_command",
                input: json!({ "command": cmd }).to_string(),
                kind: ManagerToolKind::Command,
                label: cmd,
                summary: cmd,
                output: "exit 0",
            },
        );
    }
    push_thought(
        &mut blocks,
        &mut next_id,
        base + 22_000,
        "Confirming wrapped clause heights and overflow bounds on narrow phone widths.",
    );
    push_thought(
        &mut blocks,
        &mut next_id,
        base + 23_000,
        "Executing final live mobile verification command.",
    );
    blocks.push(ManagerBlockDto {
        id: next_id,
        created_at: base + 24_000,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: String::from("call-cmd-live"),
            name: String::from("run_command"),
            input: json!({ "command": "cargo test -p beamshift-web" }).to_string(),
            interactive: false,
            presentation: ManagerToolPresentationDto {
                kind: ManagerToolKind::Command,
                label: String::from("cargo test"),
                summary: String::from("cargo test -p beamshift-web"),
                task_id: None,
                draft_id: None,
                draft_kind: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        },
    });
    blocks
}

fn session_301_dto(last_block_id: i64) -> ManagerConversationDto {
    ManagerConversationDto {
        id: 301,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: last_block_id,
        created_at: FIXED_CLOCK_START_MS - 120_000,
        board_notifications_enabled: false,
        title: Some(String::from("Unified sessions mobile audit")),
        preview: String::from("Running live verification suite on task/266-unified-sessions."),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 4_000),
        is_running: true,
        worktree_id: Some(String::from(WORKTREE_TASK_266_ID)),
        worktree_branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
        checkout_pruned: false,
        task_id: Some(266),
        task_key: Some(String::from("#266")),
        imported_origin: None,
    }
}

fn session_302_dto() -> ManagerConversationDto {
    ManagerConversationDto {
        id: 302,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: 2,
        created_at: FIXED_CLOCK_START_MS - 360_000,
        board_notifications_enabled: false,
        title: Some(String::from("Verify worktree switcher popover")),
        preview: String::from("Worktree popover anchors below the mobile utility bar."),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 60_000),
        is_running: false,
        worktree_id: Some(String::from(WORKTREE_TASK_266_ID)),
        worktree_branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: None,
    }
}

fn session_302_blocks() -> Vec<ManagerBlockDto> {
    vec![
        ManagerBlockDto {
            id: 1,
            created_at: FIXED_CLOCK_START_MS - 90_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: String::from("Check the mobile worktree selector popover anchor."),
                queued_from: None,
            },
        },
        ManagerBlockDto {
            id: 2,
            created_at: FIXED_CLOCK_START_MS - 60_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: String::from(
                    "Ready to verify the worktree selector sits cleanly below the stage utility bar.",
                ),
                queued_from: None,
            },
        },
    ]
}

fn build_sessions_responses(
    agy: &HarnessId,
    cc: &HarnessId,
) -> HarnessResult<(ManagerConversationResponse, ManagerConversationResponse)> {
    let blocks_301 = running_chain_blocks();
    let last_301 = blocks_301
        .last()
        .ok_or_else(|| HarnessError::fixture("running chain blocks must not be empty"))?
        .id;
    let conv_301 = session_301_dto(last_301);
    let conv_302 = session_302_dto();
    let list = vec![conv_301.clone(), conv_302.clone()];

    let resp_301 = ManagerConversationResponse {
        conversations: list.clone(),
        active_conversation: Some(conv_301),
        blocks: blocks_301,
        history: ManagerHistoryWindowDto::default(),
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("gemini-neon"),
            reasoning_effort: ReasoningEffortLevel::High,
        }),
        latest_project_settings: None,
        is_running: true,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: Some(ManagerOwningVmDto {
            vm_id: String::from("vm-session-301"),
            state: ManagerOwningVmState::Running,
        }),
        available_commands: Vec::new(),
    };

    let resp_302 = ManagerConversationResponse {
        conversations: list,
        active_conversation: Some(conv_302),
        blocks: session_302_blocks(),
        history: ManagerHistoryWindowDto::default(),
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: cc.clone(),
            model: String::from("claude-opus-5-5"),
            reasoning_effort: ReasoningEffortLevel::High,
        }),
        latest_project_settings: None,
        is_running: false,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: Some(ManagerOwningVmDto {
            vm_id: String::from("vm-session-302"),
            state: ManagerOwningVmState::Idle,
        }),
        available_commands: Vec::new(),
    };

    Ok((resp_301, resp_302))
}

fn task_266_record() -> TaskRecord {
    TaskRecord {
        id: 266,
        key: String::from("#266"),
        project_id: String::from(PROJECT_ID),
        parent_task_id: None,
        milestone_id: Some(10),
        title: String::from("Unify mobile sessions bar and running chain layout"),
        description: String::from(
            "Verify that running multi-clause activity chains wrap cleanly on mobile and that the stage utility bar, drawer, and worktree popover never overlap.",
        ),
        status: TaskStatusWire::InProgress,
        stored_status: Some(TaskStatusWire::InProgress),
        paused_by_parent: false,
        track: TaskTrackWire::Manual,
        task_type: TaskTypeWire::Feature,
        claim: Some(TaskClaimDto {
            task_id: 266,
            isolation_mode: ClaimIsolationModeWire::Worktree,
            canonical_path: Some(String::from(WORKTREE_TASK_266_PATH)),
            owner_subject: String::from("session:301"),
            owner_label: String::from("Session #301"),
            jump_target: Some(ClaimJumpTargetWire::SessionChat {
                conversation_id: 301,
            }),
            owner_alive: true,
            liveness: ClaimLivenessWire::Alive,
            claimed_at: FIXED_CLOCK_START_MS - 90_000,
        }),
        checkout: Some(TaskCheckoutDto {
            task_id: 266,
            worktree_id: String::from(WORKTREE_TASK_266_ID),
            branch: String::from(WORKTREE_TASK_266_BRANCH),
            path: String::from(WORKTREE_TASK_266_PATH),
            conversation_id: Some(301),
            exists: true,
            dirty: true,
        }),
        created_at: FIXED_CLOCK_START_MS - 86_400_000,
        updated_at: FIXED_CLOCK_START_MS - 12_000,
        subtasks: vec![
            SubTaskRecord {
                id: 2661,
                key: String::from("#266.1"),
                parent_task_id: 266,
                project_id: String::from(PROJECT_ID),
                milestone_id: Some(10),
                title: String::from("Unify running multi-clause chain wrapping"),
                description: String::from("Render running clauses with flex-wrap parity."),
                status: TaskStatusWire::Done,
                stored_status: Some(TaskStatusWire::Done),
                paused_by_parent: false,
                track: TaskTrackWire::Manual,
                task_type: TaskTypeWire::Feature,
                claim: None,
                checkout: None,
                created_at: FIXED_CLOCK_START_MS - 43_200_000,
                updated_at: FIXED_CLOCK_START_MS - 24_000,
            },
            SubTaskRecord {
                id: 2662,
                key: String::from("#266.2"),
                parent_task_id: 266,
                project_id: String::from(PROJECT_ID),
                milestone_id: Some(10),
                title: String::from("Audit mobile board inspector and settings models"),
                description: String::from("Confirm zero overlap on 360px and 390px viewports."),
                status: TaskStatusWire::Ready,
                stored_status: Some(TaskStatusWire::Ready),
                paused_by_parent: false,
                track: TaskTrackWire::Manual,
                task_type: TaskTypeWire::Todo,
                claim: None,
                checkout: None,
                created_at: FIXED_CLOCK_START_MS - 36_000_000,
                updated_at: FIXED_CLOCK_START_MS - 18_000,
            },
        ],
    }
}

fn task_267_record() -> TaskRecord {
    TaskRecord {
        id: 267,
        key: String::from("#267"),
        project_id: String::from(PROJECT_ID),
        parent_task_id: None,
        milestone_id: Some(10),
        title: String::from("Preserve dirty checkout takeover flow on mobile"),
        description: String::from(
            "Verify stopped checkouts surface Take over & resume checkout without clipping.",
        ),
        status: TaskStatusWire::Ready,
        stored_status: Some(TaskStatusWire::Ready),
        paused_by_parent: false,
        track: TaskTrackWire::Manual,
        task_type: TaskTypeWire::Bug,
        claim: Some(TaskClaimDto {
            task_id: 267,
            isolation_mode: ClaimIsolationModeWire::Worktree,
            canonical_path: Some(String::from("/workspace/beamshift/.worktrees/wt-task-267")),
            owner_subject: String::from("session:298"),
            owner_label: String::from("Session #298"),
            jump_target: Some(ClaimJumpTargetWire::SessionChat {
                conversation_id: 298,
            }),
            owner_alive: false,
            liveness: ClaimLivenessWire::Dead,
            claimed_at: FIXED_CLOCK_START_MS - 600_000,
        }),
        checkout: Some(TaskCheckoutDto {
            task_id: 267,
            worktree_id: String::from("wt-task-267"),
            branch: String::from("task/267-checkout-resume"),
            path: String::from("/workspace/beamshift/.worktrees/wt-task-267"),
            conversation_id: Some(298),
            exists: true,
            dirty: true,
        }),
        created_at: FIXED_CLOCK_START_MS - 72_000_000,
        updated_at: FIXED_CLOCK_START_MS - 50_000,
        subtasks: Vec::new(),
    }
}

fn rich_board_snapshot() -> BoardSnapshot {
    let milestone = MilestoneRecord {
        id: 10,
        key: String::from("M10"),
        project_id: String::from(PROJECT_ID),
        title: String::from("Mobile Surface Reliability"),
        description: String::from("Protect mobile viewports from overlap and clipping."),
        created_at: FIXED_CLOCK_START_MS - 172_800_000,
        updated_at: FIXED_CLOCK_START_MS - 10_000,
    };
    BoardSnapshot {
        project_id: String::from(PROJECT_ID),
        milestones: vec![MilestoneLane {
            milestone,
            buckets: StatusBuckets {
                recorded: Vec::new(),
                ready: vec![task_267_record()],
                in_progress: vec![task_266_record()],
                in_review: Vec::new(),
                done: Vec::new(),
            },
        }],
        unassigned: StatusBuckets::default(),
        task_relations: Vec::new(),
        milestone_dependencies: Vec::new(),
        task_snippets: Vec::new(),
        drafts: Vec::new(),
        comments: Vec::new(),
        evidence: Vec::new(),
        requests: Vec::new(),
        session_mutex: active_session_mutex(),
    }
}

fn models_settings_fixture(
    agy: &HarnessId,
    cc: &HarnessId,
    codex: &HarnessId,
    pi: &HarnessId,
) -> ModelsSettingsResponse {
    ModelsSettingsResponse {
        enforce_allowlist: false,
        harnesses: vec![
            ModelsSettingsHarnessDto {
                id: agy.clone(),
                display_name: String::from("Antigravity"),
                short_label: String::from("AGY"),
                allowed: true,
            },
            ModelsSettingsHarnessDto {
                id: cc.clone(),
                display_name: String::from("Claude Code"),
                short_label: String::from("CC"),
                allowed: true,
            },
            ModelsSettingsHarnessDto {
                id: codex.clone(),
                display_name: String::from("Codex"),
                short_label: String::from("CDX"),
                allowed: true,
            },
            ModelsSettingsHarnessDto {
                id: pi.clone(),
                display_name: String::from("Pi"),
                short_label: String::from("PI"),
                allowed: true,
            },
        ],
        models: vec![
            CuratedModelEntryDto {
                harness: agy.clone(),
                id: String::from("gemini-neon"),
                name: String::from("Gemini Neon"),
                discovered_name: Some(String::from("Gemini Neon")),
                display_name_override: None,
                provider: Some(String::from("Google")),
                context: Some(String::from("1M")),
                provider_override: None,
                context_override: None,
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                ],
                source: ModelEntrySourceWire::Discovered,
                enabled: true,
                enabled_override: None,
                has_override: false,
                undiscovered: false,
            },
            CuratedModelEntryDto {
                harness: cc.clone(),
                id: String::from("claude-opus-5-5"),
                name: String::from("Claude Opus 5.5"),
                discovered_name: Some(String::from("Claude Opus 5.5")),
                display_name_override: None,
                provider: Some(String::from("Anthropic")),
                context: Some(String::from("200K")),
                provider_override: None,
                context_override: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
                source: ModelEntrySourceWire::Discovered,
                enabled: true,
                enabled_override: Some(true),
                has_override: true,
                undiscovered: false,
            },
            CuratedModelEntryDto {
                harness: pi.clone(),
                id: String::from("openrouter/qwen-3-coder-480b"),
                name: String::from("Qwen 3 Coder Custom"),
                discovered_name: None,
                display_name_override: Some(String::from("Qwen 3 Coder Custom")),
                provider: Some(String::from("openrouter")),
                context: Some(String::from("256K")),
                provider_override: Some(String::from("openrouter")),
                context_override: Some(String::from("256K")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
                source: ModelEntrySourceWire::Custom,
                enabled: true,
                enabled_override: Some(true),
                has_override: true,
                undiscovered: false,
            },
        ],
        role_defaults: Vec::new(),
    }
}

fn scratch_401_response(pi: &HarnessId) -> ManagerConversationResponse {
    let scratch = ScratchSummary {
        name: String::from("scratch-mobile-lab"),
        path: String::from("/tmp/beamshift-scratch/scratch-mobile-lab"),
    };
    let conv = ManagerConversationDto {
        id: 401,
        project_id: None,
        scratch: Some(scratch),
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: 2,
        created_at: FIXED_CLOCK_START_MS - 100_000,
        board_notifications_enabled: false,
        title: Some(String::from("Scratch mobile harness probe")),
        preview: String::from("Isolated scratch sandbox is active and ready for experiments."),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 8_000),
        is_running: false,
        worktree_id: None,
        worktree_branch: None,
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: None,
    };
    ManagerConversationResponse {
        conversations: vec![conv.clone()],
        active_conversation: Some(conv),
        blocks: vec![
            ManagerBlockDto {
                id: 1,
                created_at: FIXED_CLOCK_START_MS - 60_000,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from(
                        "Spin up a quick isolated scratch probe and verify header controls on mobile.",
                    ),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: FIXED_CLOCK_START_MS - 10_000,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from(
                        "Scratch VM `vm-scratch-401` is running in `/tmp/beamshift-scratch/scratch-mobile-lab`.",
                    ),
                    queued_from: None,
                },
            },
        ],
        history: ManagerHistoryWindowDto {
            has_more_before: false,
            oldest_loaded_block_id: Some(1),
            newest_loaded_block_id: Some(2),
        },
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: pi.clone(),
            model: String::from("pi-compact"),
            reasoning_effort: ReasoningEffortLevel::Medium,
        }),
        latest_project_settings: None,
        is_running: false,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: Some(ManagerOwningVmDto {
            vm_id: String::from("vm-scratch-401"),
            state: ManagerOwningVmState::Running,
        }),
        available_commands: Vec::new(),
    }
}

fn push_draft_fixtures(fixtures: &mut Vec<ResponseFixture>) -> HarnessResult<()> {
    let empty_draft = GetServerDraftResponse {
        draft: None,
        revision: None,
    };
    for (key, scope_kind, target_id) in [
        ("draft.coding_301", "coding_chat", "301"),
        ("draft.coding_302", "coding_chat", "302"),
        ("draft.coding_new", "coding_chat", "new"),
        ("draft.board_266_title", "board_task", "task:266:title"),
        ("draft.board_266_desc", "board_task", "task:266:description"),
        ("draft.board_266_comment", "board_comment", "task:266"),
    ] {
        fixtures.push(
            ResponseFixture::get_json(
                key,
                format!("/api/projects/{PROJECT_ID}/drafts"),
                FixturePolicy::Repeat,
                &empty_draft,
            )?
            .with_query(&[("scope_kind", scope_kind), ("target_id", target_id)])
            .with_optional(),
        );
    }
    for (key, target_id) in [("draft.scratch_401", "401"), ("draft.scratch_new", "new")] {
        fixtures.push(
            ResponseFixture::get_json(
                key,
                "/api/scratch/drafts",
                FixturePolicy::Repeat,
                &empty_draft,
            )?
            .with_query(&[("scope_kind", "scratch_chat"), ("target_id", target_id)])
            .with_optional(),
        );
    }
    Ok(())
}

fn push_git_status_fixtures(fixtures: &mut Vec<ResponseFixture>) -> HarnessResult<()> {
    let task_git = task_worktree_git_status();
    let primary_git = clean_git_status();
    fixtures.push(
        ResponseFixture::get_json(
            "project.git_status.default",
            format!("/api/projects/{PROJECT_ID}/git/status"),
            FixturePolicy::Repeat,
            &primary_git,
        )?
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "project.git_status.primary",
            format!("/api/projects/{PROJECT_ID}/git/status"),
            FixturePolicy::Repeat,
            &primary_git,
        )?
        .with_query(&[("worktree_id", "wt-primary")])
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "project.git_status.task_266",
            format!("/api/projects/{PROJECT_ID}/git/status"),
            FixturePolicy::Repeat,
            &task_git,
        )?
        .with_query(&[("worktree_id", WORKTREE_TASK_266_ID)]),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "project.git_status.task_267",
            format!("/api/projects/{PROJECT_ID}/git/status"),
            FixturePolicy::Repeat,
            &primary_git,
        )?
        .with_query(&[("worktree_id", "wt-task-267")])
        .with_optional(),
    );
    Ok(())
}

fn push_project_and_session_fixtures(
    fixtures: &mut Vec<ResponseFixture>,
    agy: &HarnessId,
    cc: &HarnessId,
) -> HarnessResult<()> {
    let board = rich_board_snapshot();
    let mutex = active_session_mutex();
    let worktrees = fixture_worktrees();
    let branches = ProjectBranchesResponse {
        git_backed: true,
        default_branch: Some(String::from("main")),
        branches: vec![
            String::from("main"),
            String::from(WORKTREE_TASK_266_BRANCH),
            String::from("task/267-checkout-resume"),
        ],
    };
    let (resp_301, resp_302) = build_sessions_responses(agy, cc)?;

    fixtures.push(ResponseFixture::get_json(
        "project.board",
        format!("/api/projects/{PROJECT_ID}/board"),
        FixturePolicy::Repeat,
        &board,
    )?);
    fixtures.push(
        ResponseFixture::get_json(
            "project.sessions_mutex",
            format!("/api/projects/{PROJECT_ID}/sessions/mutex"),
            FixturePolicy::Repeat,
            &mutex,
        )?
        .with_optional(),
    );
    fixtures.push(ResponseFixture::get_json(
        "project.worktrees",
        format!("/api/projects/{PROJECT_ID}/worktrees"),
        FixturePolicy::Repeat,
        &worktrees,
    )?);
    push_git_status_fixtures(fixtures)?;
    fixtures.push(
        ResponseFixture::get_json(
            "project.branches",
            format!("/api/projects/{PROJECT_ID}/branches"),
            FixturePolicy::Repeat,
            &branches,
        )?
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "sessions.conv_301",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            &resp_301,
        )?
        .with_query(&[("conversation_id", "301")]),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "sessions.conv_302",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            &resp_302,
        )?
        .with_query(&[("conversation_id", "302")])
        .with_optional(),
    );
    let attached_png = synthetic_card_png(300, 200, [44, 56, 78, 255], [140, 205, 255, 255])?;
    fixtures.push(ResponseFixture::get_bytes(
        "sessions.conv_301.attached_shot",
        format!(
            "/api/projects/{PROJECT_ID}/sessions/conversations/301/attachments/{ATTACHED_SHOT_FILENAME}"
        ),
        "image/png",
        attached_png,
        FixturePolicy::Repeat,
    ));

    fixtures.push(
        ResponseFixture::get_json(
            "sessions.conv_default",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            &resp_301,
        )?
        .with_optional(),
    );
    Ok(())
}

fn headless_session_summaries(
    agy: &HarnessId,
    cc: &HarnessId,
    pi: &HarnessId,
) -> Vec<HeadlessSessionSummary> {
    vec![
        HeadlessSessionSummary {
            conversation_id: 301,
            project_id: Some(String::from(PROJECT_ID)),
            scratch: None,
            title: Some(String::from("Unified sessions mobile audit")),
            harness: Some(agy.clone()),
            worktree_branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
            task_id: Some(266),
            task_key: Some(String::from("#266")),
            status: AgentSessionStatusWire::Running,
            uptime_secs: Some(420),
            updated_at: FIXED_CLOCK_START_MS - 4_000,
        },
        HeadlessSessionSummary {
            conversation_id: 302,
            project_id: Some(String::from(PROJECT_ID)),
            scratch: None,
            title: Some(String::from("Verify worktree switcher popover")),
            harness: Some(cc.clone()),
            worktree_branch: Some(String::from(WORKTREE_TASK_266_BRANCH)),
            task_id: None,
            task_key: None,
            status: AgentSessionStatusWire::Idle,
            uptime_secs: Some(900),
            updated_at: FIXED_CLOCK_START_MS - 60_000,
        },
        HeadlessSessionSummary {
            conversation_id: 401,
            project_id: None,
            scratch: Some(ScratchSummary {
                name: String::from("scratch-mobile-lab"),
                path: String::from("/tmp/beamshift-scratch/scratch-mobile-lab"),
            }),
            title: Some(String::from("Scratch mobile harness probe")),
            harness: Some(pi.clone()),
            worktree_branch: None,
            task_id: None,
            task_key: None,
            status: AgentSessionStatusWire::Running,
            uptime_secs: Some(95),
            updated_at: FIXED_CLOCK_START_MS - 8_000,
        },
    ]
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let agy = harness_id("agy")?;
    let cc = harness_id("cc")?;
    let codex = harness_id("codex")?;
    let pi = harness_id("pi")?;
    let headless = headless_session_summaries(&agy, &cc, &pi);

    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &headless)?;
    for fixture in settings_access_fixtures()? {
        fixtures.push(fixture.with_optional());
    }
    fixtures.push(
        ResponseFixture::get_json(
            "dashboard.snapshot",
            "/api/dashboard",
            FixturePolicy::Repeat,
            &default_dashboard_snapshot(),
        )?
        .with_optional(),
    );
    fixtures.push(ResponseFixture::held_ws("dashboard.ws", "/ws/dashboard").with_optional());
    fixtures.push(ResponseFixture::get_json(
        "manager.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &default_catalog()?,
    )?);
    fixtures.push(
        ResponseFixture::get_json(
            "settings.models",
            "/api/settings/models",
            FixturePolicy::Repeat,
            &models_settings_fixture(&agy, &cc, &codex, &pi),
        )?
        .with_optional(),
    );

    push_scratch_fixtures(&mut fixtures, &pi)?;
    push_project_and_session_fixtures(&mut fixtures, &agy, &cc)?;
    push_draft_fixtures(&mut fixtures)?;

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

fn push_scratch_fixtures(fixtures: &mut Vec<ResponseFixture>, pi: &HarnessId) -> HarnessResult<()> {
    let scratch_resp = scratch_401_response(pi);
    fixtures.push(
        ResponseFixture::get_json(
            "scratch.conv_401",
            "/api/scratch/conversation",
            FixturePolicy::Repeat,
            &scratch_resp,
        )?
        .with_query(&[("conversation_id", "401")])
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scratch.conv_default",
            "/api/scratch/conversation",
            FixturePolicy::Repeat,
            &scratch_resp,
        )?
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scratch.conversations",
            "/api/scratch/conversations",
            FixturePolicy::Repeat,
            &scratch_resp.conversations,
        )?
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scratch.conv_401_tail",
            "/api/scratch/conversations/401/tail",
            FixturePolicy::Repeat,
            &ManagerBlocksTailResponse {
                conversation_id: 401,
                conversations: scratch_resp.conversations.clone(),
                active_conversation: scratch_resp.active_conversation.clone(),
                delta: ManagerTailDeltaDto {
                    reset_required: false,
                    blocks: Vec::new(),
                    updated_blocks: Vec::new(),
                    removed_block_ids: Vec::new(),
                    newest_loaded_block_id: Some(2),
                },
                streaming_tails: Vec::new(),
                queued_messages: Vec::new(),
                queued_parked_by_stop: false,
                settings: scratch_resp.settings.clone(),
                latest_project_settings: None,
                is_running: false,
                has_background_work: false,
                run_status: None,
                subagents: Vec::new(),
                recovery: None,
                owning_vm: scratch_resp.owning_vm.clone(),
                available_commands: Vec::new(),
            },
        )?
        .with_query(&[("after_block_id", "2")])
        .with_optional(),
    );
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct InteractiveOutOfBounds {
    tag: String,
    label: String,
    left: f64,
    right: f64,
    width: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct OverlapPair {
    container: String,
    a: String,
    b: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewportAuditPayload {
    viewport_width: f64,
    doc_scroll_width: f64,
    body_scroll_width: f64,
    checked_interactive: usize,
    out_of_bounds: Vec<InteractiveOutOfBounds>,
    overlaps: Vec<OverlapPair>,
}

const VIEWPORT_AUDIT_FN_JS: &str = r#"((containerSels) => {
    const vw = window.innerWidth;
    const docScrollWidth = document.documentElement.scrollWidth;
    const bodyScrollWidth = document.body ? document.body.scrollWidth : 0;
    const isHidden = (el) => {
        if (el.closest('[inert], [aria-hidden="true"]')) return true;
        const cs = getComputedStyle(el);
        if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) return true;
        const r = el.getBoundingClientRect();
        return r.width <= 0.5 || r.height <= 0.5;
    };
    const labelOf = (el) => (
        el.getAttribute('aria-label')
        || el.getAttribute('title')
        || (el.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 48)
        || el.tagName.toLowerCase()
    );
    const hasBoundedHScrollAncestor = (el) => {
        let p = el.parentElement;
        while (p && p !== document.documentElement) {
            const cs = getComputedStyle(p);
            if (cs.overflowX === 'auto' || cs.overflowX === 'scroll') {
                const pr = p.getBoundingClientRect();
                if (pr.left >= -1 && pr.right <= vw + 1) return true;
            }
            p = p.parentElement;
        }
        return false;
    };
    const interactiveSel = 'button, a[href], input, textarea, select, [role="button"], [role="tab"], [role="radio"], [role="switch"]';
    const controls = Array.from(document.querySelectorAll(interactiveSel)).filter(el => !isHidden(el));
    const outOfBounds = [];
    for (const el of controls) {
        const r = el.getBoundingClientRect();
        if ((r.left < -1 || r.right > vw + 1) && !hasBoundedHScrollAncestor(el)) {
            outOfBounds.push({
                tag: el.tagName.toLowerCase(),
                label: labelOf(el),
                left: r.left,
                right: r.right,
                width: r.width,
            });
        }
    }
    const overlaps = [];
    for (const sel of containerSels) {
        const roots = Array.from(document.querySelectorAll(sel));
        for (const root of roots) {
            if (isHidden(root)) continue;
            const btns = Array.from(root.querySelectorAll('button, [role="button"], [role="tab"], [role="radio"], [role="switch"]'))
                .filter(el => !isHidden(el));
            for (let i = 0; i < btns.length; i++) {
                for (let j = i + 1; j < btns.length; j++) {
                    const aEl = btns[i];
                    const bEl = btns[j];
                    if (aEl.contains(bEl) || bEl.contains(aEl)) continue;
                    const a = aEl.getBoundingClientRect();
                    const b = bEl.getBoundingClientRect();
                    const hit = a.right > b.left + 0.5 && a.left < b.right - 0.5
                        && a.bottom > b.top + 0.5 && a.top < b.bottom - 0.5;
                    if (hit) {
                        overlaps.push({ container: sel, a: labelOf(aEl), b: labelOf(bEl) });
                    }
                }
            }
        }
    }
    return {
        viewportWidth: vw,
        docScrollWidth,
        bodyScrollWidth,
        checkedInteractive: controls.length,
        outOfBounds,
        overlaps,
    };
})"#;

async fn audit_mobile_viewport(
    ctx: &mut SceneRunContext<'_>,
    label: &str,
    overlap_containers: &[&str],
) -> HarnessResult<()> {
    let containers_json = serde_json::to_string(overlap_containers)
        .map_err(|err| HarnessError::json("encode overlap containers", err))?;
    let script = format!("{VIEWPORT_AUDIT_FN_JS}({containers_json})");
    let raw = ctx.page.eval_json(&script).await?;
    let audit: ViewportAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode viewport audit payload", err))?;

    let no_page_overflow = audit.doc_scroll_width <= audit.viewport_width + 1.0;
    ctx.check(MeasurementRecord {
        predicate: format!(
            "{label}: zero horizontal page overflow (scrollWidth <= innerWidth + 1)"
        ),
        passed: no_page_overflow,
        actual: json!({
            "viewportWidth": audit.viewport_width,
            "docScrollWidth": audit.doc_scroll_width,
            "bodyScrollWidth": audit.body_scroll_width,
        }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: format!(
            "{label}: every visible interactive control stays inside [0, innerWidth] with zero button overlap"
        ),
        passed: audit.checked_interactive > 0
            && audit.out_of_bounds.is_empty()
            && audit.overlaps.is_empty(),
        actual: json!({
            "checkedInteractive": audit.checked_interactive,
            "outOfBounds": audit.out_of_bounds,
            "overlaps": audit.overlaps,
        }),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunningChainAuditPayload {
    found: bool,
    has_shimmer: bool,
    height: f64,
    width: f64,
    text: String,
    tooltip: String,
    has_more_suffix: bool,
    overflow_issues: Vec<String>,
}

async fn check_running_chain_single_line(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const buttons = Array.from(document.querySelectorAll('main button[aria-expanded="false"]'));
                const btn = buttons.find(b => {
                    const t = (b.textContent || '').trim();
                    return t.includes('Explored 3 files') && /·\s*\d+\s+more/.test(t);
                });
                if (!btn) {
                    return {
                        found: false,
                        hasShimmer: false,
                        height: 0,
                        width: 0,
                        text: '',
                        tooltip: '',
                        hasMoreSuffix: false,
                        overflowIssues: ['running single-line chain button not found'],
                    };
                }
                const rect = btn.getBoundingClientRect();
                const shimmerEl = btn.querySelector('.bs-shimmer-live, [class*="animate-shimmer-"]');
                const text = (btn.textContent || '').trim().replace(/\s+/g, ' ');
                const tooltip = shimmerEl ? (shimmerEl.getAttribute('title') || '') : '';
                const overflowIssues = [];
                if (btn.clientWidth > 0 && btn.scrollWidth > btn.clientWidth + 1) {
                    overflowIssues.push('button horizontal overflow');
                }
                if (shimmerEl && shimmerEl.clientWidth > 0 && shimmerEl.scrollWidth > shimmerEl.clientWidth + 1) {
                    overflowIssues.push(`shimmer text clipped (${shimmerEl.scrollWidth} > ${shimmerEl.clientWidth})`);
                }
                return {
                    found: true,
                    hasShimmer: Boolean(shimmerEl),
                    height: rect.height,
                    width: rect.width,
                    text,
                    tooltip,
                    hasMoreSuffix: /·\s*\d+\s+more/.test(text),
                    overflowIssues,
                };
            })()"#,
        )
        .await?;

    let chain: RunningChainAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode running chain audit", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-chain: running multi-clause header stays single-line (height <= 38px), renders active shimmer with '· <N> more', preserves full tooltip, and has zero horizontal clipping",
        ),
        passed: chain.found
            && chain.has_shimmer
            && chain.height <= 38.0
            && chain.has_more_suffix
            && chain.tooltip.contains("5 thoughts")
            && chain.overflow_issues.is_empty(),
        actual: json!(chain),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AttachedThumbAuditPayload {
    found: bool,
    src: String,
    decoded: bool,
    width: f64,
    height: f64,
}

async fn check_attached_read_file_thumbnail(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const imgs = Array.from(document.querySelectorAll('[data-chain-image-thumbs="true"] img'));
                const target = imgs.find(img => (img.getAttribute('src') || '').includes('attached-shot.png'));
                if (!target) {
                    return { found: false, src: '', decoded: false, width: 0, height: 0 };
                }
                const r = target.getBoundingClientRect();
                return {
                    found: true,
                    src: target.getAttribute('src') || '',
                    decoded: target.complete && target.naturalWidth > 0 && target.naturalHeight > 0,
                    width: r.width,
                    height: r.height,
                };
            })()"#,
        )
        .await?;

    let thumb: AttachedThumbAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode attached thumbnail audit", err))?;

    let expected_url = format!(
        "/api/projects/{PROJECT_ID}/sessions/conversations/301/attachments/{ATTACHED_SHOT_FILENAME}"
    );
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-chain: standalone read_file on conversation attachment renders decoded thumbnail via conversation attachments API",
        ),
        passed: thumb.found
            && thumb.decoded
            && thumb.src == expected_url
            && thumb.width >= 20.0
            && thumb.height >= 20.0,
        actual: json!(thumb),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct TopNavAuditPayload {
    nav_found: bool,
    sessions_found: bool,
    sessions_text: String,
    sessions_scroll_width: f64,
    sessions_client_width: f64,
    sessions_right: f64,
    nav_right: f64,
    right_cluster_min_left: Option<f64>,
    clipped_tabs: Vec<String>,
    collides_with_right_icons: bool,
}

async fn check_mobile_top_nav_bar(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const navs = Array.from(document.querySelectorAll('nav[aria-label="Workspace views"]'));
                const nav = navs.find(n => {
                    const r = n.getBoundingClientRect();
                    return r.width > 0.5 && r.height > 0.5;
                });
                if (!nav) {
                    return {
                        navFound: false,
                        sessionsFound: false,
                        sessionsText: '',
                        sessionsScrollWidth: 0,
                        sessionsClientWidth: 0,
                        sessionsRight: 0,
                        navRight: 0,
                        rightClusterMinLeft: null,
                        clippedTabs: ['nav not found'],
                        collidesWithRightIcons: false,
                    };
                }
                const navRect = nav.getBoundingClientRect();
                const bar = nav.parentElement;
                const siblings = bar ? Array.from(bar.children) : [];
                const navIdx = siblings.indexOf(nav);
                const rightEls = siblings.slice(navIdx + 1).filter(el => {
                    const r = el.getBoundingClientRect();
                    return r.width > 0.5 && r.height > 0.5;
                });
                const settingsBtn = document.querySelector('button.settings-corner-btn, button[aria-label="Settings"]');
                if (settingsBtn && settingsBtn.getBoundingClientRect().width > 0.5) {
                    rightEls.push(settingsBtn);
                }
                const rightClusterMinLeft = rightEls.length > 0
                    ? Math.min(...rightEls.map(el => el.getBoundingClientRect().left))
                    : null;
                const buttons = Array.from(nav.querySelectorAll('button'));
                const clippedTabs = [];
                for (const label of ['Manager', 'Board', 'Sessions']) {
                    const tab = buttons.find(b => (b.textContent || '').includes(label));
                    if (!tab) {
                        clippedTabs.push(`missing ${label}`);
                        continue;
                    }
                    const tr = tab.getBoundingClientRect();
                    if (tab.scrollWidth > tab.clientWidth + 1 || tr.right > navRect.right + 1 || tr.left < navRect.left - 1) {
                        clippedTabs.push(`${label} clipped (tab.right=${tr.right.toFixed(1)}, nav.right=${navRect.right.toFixed(1)})`);
                    }
                }
                const sessionsBtn = buttons.find(b => (b.textContent || '').includes('Sessions'));
                const sRect = sessionsBtn ? sessionsBtn.getBoundingClientRect() : null;
                const collidesWithRightIcons = Boolean(
                    sRect && rightClusterMinLeft !== null && sRect.right > rightClusterMinLeft + 0.5
                );
                return {
                    navFound: true,
                    sessionsFound: Boolean(sessionsBtn),
                    sessionsText: sessionsBtn ? (sessionsBtn.textContent || '').trim() : '',
                    sessionsScrollWidth: sessionsBtn ? sessionsBtn.scrollWidth : 0,
                    sessionsClientWidth: sessionsBtn ? sessionsBtn.clientWidth : 0,
                    sessionsRight: sRect ? sRect.right : 0,
                    navRight: navRect.right,
                    rightClusterMinLeft,
                    clippedTabs,
                    collidesWithRightIcons,
                };
            })()"#,
        )
        .await?;

    let nav: TopNavAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode mobile top nav audit", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-chain: mobile top nav bar shows Manager, Board, and Sessions unclipped (scrollWidth <= clientWidth + 1) without colliding with right-side utility icons",
        ),
        passed: nav.nav_found
            && nav.sessions_found
            && nav.sessions_scroll_width <= nav.sessions_client_width + 1.0
            && nav.sessions_right <= nav.nav_right + 1.0
            && nav.clipped_tabs.is_empty()
            && !nav.collides_with_right_icons,
        actual: json!(nav),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StageBarButtonMetric {
    label: String,
    text: String,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StageBarAuditPayload {
    found: bool,
    viewport_width: f64,
    open_chats_width: Option<f64>,
    missing_controls: Vec<String>,
    overlap_pairs: Vec<(String, String)>,
    out_of_bounds: Vec<String>,
    buttons: Vec<StageBarButtonMetric>,
}

async fn check_sessions_stage_bar(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                if (!bar) {
                    return {
                        found: false,
                        viewportWidth: window.innerWidth,
                        openChatsWidth: null,
                        missingControls: ['stage utility bar'],
                        overlapPairs: [],
                        outOfBounds: [],
                        buttons: [],
                    };
                }
                const visible = Array.from(bar.querySelectorAll('button'))
                    .map(btn => {
                        const r = btn.getBoundingClientRect();
                        return {
                            label: btn.getAttribute('aria-label') || '',
                            text: (btn.textContent || '').trim().replace(/\s+/g, ' '),
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                            width: r.width,
                            height: r.height,
                        };
                    })
                    .filter(b => b.width > 0.5 && b.height > 0.5);
                const overlapPairs = [];
                for (let i = 0; i < visible.length; i++) {
                    for (let j = i + 1; j < visible.length; j++) {
                        const a = visible[i];
                        const b = visible[j];
                        if (a.right > b.left + 0.5 && a.left < b.right - 0.5 && a.bottom > b.top + 0.5 && a.top < b.bottom - 0.5) {
                            overlapPairs.push([a.label || a.text, b.label || b.text]);
                        }
                    }
                }
                const outOfBounds = visible
                    .filter(b => b.left < -0.5 || b.right > window.innerWidth + 0.5)
                    .map(b => b.label || b.text);
                const openChats = visible.find(b => b.label === 'Open chats');
                const missingControls = [];
                if (!visible.some(b => b.text.includes('#266'))) missingControls.push('#266 task pill');
                if (!openChats) missingControls.push('Open chats');
                if (!visible.some(b => b.label === 'Rename chat')) missingControls.push('Rename chat');
                if (!visible.some(b => b.label === 'Regenerate chat title')) missingControls.push('Regenerate chat title');
                if (!visible.some(b => b.label === 'Select worktree' && b.text.includes('task/266-unified-sessions'))) missingControls.push('Select worktree');
                if (!visible.some(b => b.text.includes('62'))) missingControls.push('git ahead 62');
                if (!visible.some(b => b.label === 'Stop VM')) missingControls.push('Stop VM');
                if (!visible.some(b => b.label.toLowerCase().includes('terminal') || b.label.toLowerCase().includes('chat'))) missingControls.push('mode switcher');
                return {
                    found: true,
                    viewportWidth: window.innerWidth,
                    openChatsWidth: openChats ? openChats.width : null,
                    missingControls,
                    overlapPairs,
                    outOfBounds,
                    buttons: visible,
                };
            })()"#,
        )
        .await?;

    let bar: StageBarAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode stage bar audit", err))?;

    let open_chats_ok = bar.open_chats_width.is_some_and(|w| w >= 100.0);

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-chain: stage utility bar displays #266, Open chats (>= 100px), Rename, Regenerate, worktree, ↑62, Stop VM, and mode switcher with zero overlap or out-of-bounds controls",
        ),
        passed: bar.found
            && bar.missing_controls.is_empty()
            && open_chats_ok
            && bar.overlap_pairs.is_empty()
            && bar.out_of_bounds.is_empty(),
        actual: json!(bar),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ComposerToolbarAuditPayload {
    found: bool,
    model_button_width: Option<f64>,
    effort_button_width: Option<f64>,
    stop_button_width: Option<f64>,
    queue_button_width: Option<f64>,
    steer_button_width: Option<f64>,
    min_button_height_px: Option<f64>,
    footer_top_spread_px: Option<f64>,
    textarea_overflow_px: Option<f64>,
    actions_beside_textarea: bool,
    overlap_pairs: Vec<(String, String)>,
}

async fn eval_composer_toolbar_audit(
    ctx: &mut SceneRunContext<'_>,
) -> HarnessResult<ComposerToolbarAuditPayload> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const shell = document.querySelector('[data-manager-composer-shell="true"]');
                if (!shell) {
                    return {
                        found: false,
                        modelButtonWidth: null,
                        effortButtonWidth: null,
                        stopButtonWidth: null,
                        queueButtonWidth: null,
                        steerButtonWidth: null,
                        minButtonHeightPx: null,
                        footerTopSpreadPx: null,
                        textareaOverflowPx: null,
                        actionsBesideTextarea: false,
                        overlapPairs: [],
                    };
                }
                const textarea = shell.querySelector('textarea[data-manager-composer-input="true"]');
                const taRect = textarea ? textarea.getBoundingClientRect() : null;
                const btns = Array.from(shell.querySelectorAll('button'))
                    .map(b => {
                        const r = b.getBoundingClientRect();
                        return {
                            label: b.getAttribute('aria-label') || (b.textContent || '').trim().replace(/\s+/g, ' '),
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                            width: r.width,
                            height: r.height,
                        };
                    })
                    .filter(b => b.width > 0.5 && b.height > 0.5);
                const overlapPairs = [];
                for (let i = 0; i < btns.length; i++) {
                    for (let j = i + 1; j < btns.length; j++) {
                        const a = btns[i];
                        const b = btns[j];
                        if (a.right > b.left + 0.5 && a.left < b.right - 0.5 && a.bottom > b.top + 0.5 && a.top < b.bottom - 0.5) {
                            overlapPairs.push([a.label, b.label]);
                        }
                    }
                }
                const modelBtn = btns.find(b => b.label.startsWith('Select model:'));
                const effortBtn = btns.find(b => b.label.startsWith('Reasoning effort:'));
                const stopBtn = btns.find(b => b.label.toLowerCase().includes('stop'));
                const queueBtn = btns.find(b => b.label.toLowerCase().includes('queue'));
                const steerBtn = btns.find(b => b.label.toLowerCase().includes('steer'));
                const footerBtns = [modelBtn, effortBtn, stopBtn].filter(Boolean);
                const footerTopSpreadPx = footerBtns.length === 3
                    ? Math.max(...footerBtns.map(b => b.top)) - Math.min(...footerBtns.map(b => b.top))
                    : null;
                const minButtonHeightPx = btns.length > 0
                    ? Math.min(...btns.map(b => b.height))
                    : null;
                const actionsBesideTextarea = Boolean(
                    taRect
                    && queueBtn
                    && steerBtn
                    && Math.abs(queueBtn.top - steerBtn.top) <= 2
                    && steerBtn.left >= queueBtn.right - 1
                    && queueBtn.left >= taRect.right - 2
                    && Math.abs(queueBtn.bottom - taRect.bottom) <= 4
                    && Math.abs(steerBtn.bottom - taRect.bottom) <= 4
                    && queueBtn.bottom <= (modelBtn ? modelBtn.top + 2 : Infinity)
                    && queueBtn.bottom <= (stopBtn ? stopBtn.top + 2 : Infinity)
                );
                const textareaOverflowPx = textarea
                    ? Math.max(0, textarea.scrollHeight - textarea.clientHeight)
                    : null;
                return {
                    found: true,
                    modelButtonWidth: modelBtn ? modelBtn.width : null,
                    effortButtonWidth: effortBtn ? effortBtn.width : null,
                    stopButtonWidth: stopBtn ? stopBtn.width : null,
                    queueButtonWidth: queueBtn ? queueBtn.width : null,
                    steerButtonWidth: steerBtn ? steerBtn.width : null,
                    minButtonHeightPx,
                    footerTopSpreadPx,
                    textareaOverflowPx,
                    actionsBesideTextarea,
                    overlapPairs,
                };
            })()"#,
        )
        .await?;

    serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode composer toolbar audit", err))
}

async fn check_running_composer_toolbar(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let composer = eval_composer_toolbar_audit(ctx).await?;
    let model_readable = composer.model_button_width.is_some_and(|w| w >= 80.0);
    let footer_single_row = composer.footer_top_spread_px.is_some_and(|s| s <= 4.0);
    let touch_targets_ok = composer.min_button_height_px.is_some_and(|h| h >= 43.5);
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-chain: empty running composer hides Queue/Steer, keeps footer on one row with >=44px touch targets, zero overlaps, and model selector >= 80px",
        ),
        passed: composer.found
            && composer.queue_button_width.is_none()
            && composer.steer_button_width.is_none()
            && footer_single_row
            && touch_targets_ok
            && composer.overlap_pairs.is_empty()
            && model_readable,
        actual: json!(composer),
        diagnostic: false,
    });
    Ok(())
}

async fn set_composer_draft_text(ctx: &mut SceneRunContext<'_>, value: &str) -> HarnessResult<()> {
    let encoded = serde_json::to_string(value)
        .map_err(|err| HarnessError::json("encode composer draft value", err))?;
    let script = format!(
        r#"(() => {{
            const ta = document.querySelector('textarea[data-manager-composer-input="true"]');
            if (!ta) return false;
            const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, 'value').set;
            setter.call(ta, {encoded});
            ta.dispatchEvent(new Event('input', {{ bubbles: true }}));
            return true;
        }})()"#
    );
    let updated = ctx.page.eval_json(&script).await?;
    if updated != serde_json::Value::Bool(true) {
        return Err(HarnessError::cdp(
            "set composer draft",
            "composer textarea not found while setting draft text",
        ));
    }
    Ok(())
}

async fn check_running_composer_typed_stack(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    set_composer_draft_text(
        ctx,
        "Also verify the upper queue and steer icon actions on mobile.",
    )
    .await?;

    ctx.page
        .wait_for_condition(
            "Queue and Steer icon buttons appeared bottom-aligned beside the textarea after typing",
            r#"(() => {
                const shell = document.querySelector('[data-manager-composer-shell="true"]');
                if (!shell) return false;
                const btns = Array.from(shell.querySelectorAll('button')).filter(b => {
                    const r = b.getBoundingClientRect();
                    return r.width > 0.5 && r.height > 0.5;
                });
                const hasQueue = btns.some(b => (b.getAttribute('aria-label') || '').toLowerCase().includes('queue'));
                const hasSteer = btns.some(b => (b.getAttribute('aria-label') || '').toLowerCase().includes('steer'));
                return hasQueue && hasSteer;
            })()"#,
            Duration::from_secs(5),
        )
        .await?;

    let composer = eval_composer_toolbar_audit(ctx).await?;
    let model_readable = composer.model_button_width.is_some_and(|w| w >= 80.0);
    let footer_single_row = composer.footer_top_spread_px.is_some_and(|s| s <= 4.0);
    let textarea_unclipped = composer.textarea_overflow_px.is_some_and(|o| o <= 2.0);
    let touch_targets_ok = composer.min_button_height_px.is_some_and(|h| h >= 43.5);
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-running-composer-typed: typing reveals Queue/Steer side-by-side bottom-aligned beside unclipped textarea with Stop isolated on single-row footer, >=44px touch targets, and zero overlaps",
        ),
        passed: composer.found
            && composer.queue_button_width.is_some()
            && composer.steer_button_width.is_some()
            && footer_single_row
            && textarea_unclipped
            && touch_targets_ok
            && composer.actions_beside_textarea
            && composer.overlap_pairs.is_empty()
            && model_readable,
        actual: json!(composer),
        diagnostic: false,
    });
    audit_mobile_viewport(
        ctx,
        "sessions-running-composer-typed",
        &["[data-manager-composer-shell=\"true\"]"],
    )
    .await?;
    ctx.capture(
        "sessions-running-composer-typed",
        Some(r#"[data-manager-composer-shell="true"]"#),
    )
    .await?;

    set_composer_draft_text(ctx, "").await?;
    Ok(())
}

async fn run_sessions_running_chain(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page
        .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/sessions/chat/301")))
        .await?;

    ctx.page
        .wait_for_condition(
            "sessions running chain, attached image thumbnail, and task-linked utility bar mounted",
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                const chain = Array.from(document.querySelectorAll('main button[aria-expanded="false"]'))
                    .find(b => {
                        const t = (b.textContent || '').trim();
                        return t.includes('Explored 3 files') && /·\s*\d+\s+more/.test(t);
                    });
                const imgs = Array.from(document.querySelectorAll('[data-chain-image-thumbs="true"] img'));
                for (const img of imgs) {
                    if (img.loading === 'lazy') img.loading = 'eager';
                }
                const thumbReady = imgs.some(img =>
                    (img.getAttribute('src') || '').includes('attached-shot.png')
                    && img.complete
                    && img.naturalWidth > 0
                    && img.naturalHeight > 0
                );
                const gitReady = bar && (bar.textContent || '').includes('62');
                return Boolean(bar && chain && thumbReady && gitReady);
            })()"#,
            Duration::from_secs(15),
        )
        .await?;

    check_mobile_top_nav_bar(ctx).await?;
    check_running_chain_single_line(ctx).await?;
    check_attached_read_file_thumbnail(ctx).await?;
    check_sessions_stage_bar(ctx).await?;
    check_running_composer_toolbar(ctx).await?;
    audit_mobile_viewport(
        ctx,
        "sessions-running-chain",
        &[
            "[data-stage-utility-bar=\"true\"]",
            "[data-manager-composer-shell=\"true\"]",
        ],
    )
    .await?;
    ctx.capture("sessions-running-chain", None).await?;
    check_running_composer_typed_stack(ctx).await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DrawerAuditPayload {
    open: bool,
    inside_viewport: bool,
    clipped_x: bool,
    missing_items: Vec<String>,
    forbidden_items: Vec<String>,
    drawer_rect: Option<serde_json::Value>,
}

async fn run_sessions_mobile_drawer(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page
        .click_selector(r#"[data-stage-utility-bar="true"] button[aria-label="Open chats"]"#)
        .await?;

    ctx.page
        .wait_for_condition(
            "mobile chats drawer opened with New chat and Import",
            r#"(() => {
                const drawer = document.querySelector('aside[aria-label="Chats"][aria-hidden="false"]');
                if (!drawer) return false;
                const r = drawer.getBoundingClientRect();
                const text = drawer.textContent || '';
                return r.left >= 0 && r.left <= 24 && r.width > 180 && text.includes('New chat') && text.includes('Import');
            })()"#,
            Duration::from_secs(10),
        )
        .await?;

    let raw_drawer = ctx
        .page
        .eval_json(
            r#"(() => {
                const drawer = document.querySelector('aside[aria-label="Chats"][aria-hidden="false"]');
                if (!drawer) {
                    return {
                        open: false,
                        insideViewport: false,
                        clippedX: false,
                        missingItems: ['mobile chats drawer'],
                        forbiddenItems: [],
                        drawerRect: null,
                    };
                }
                const r = drawer.getBoundingClientRect();
                const text = drawer.textContent || '';
                const insideViewport = r.left >= -1 && r.top >= -1
                    && r.right <= window.innerWidth + 1 && r.bottom <= window.innerHeight + 1;
                const missingItems = [];
                if (!text.includes('New chat')) missingItems.push('New chat');
                if (!text.includes('Import')) missingItems.push('Import');
                if (!text.includes('#266')) missingItems.push('#266 badge');
                const forbiddenItems = [];
                if (text.includes('Branch checkout')) forbiddenItems.push('Branch checkout');
                if (text.includes('Manual checkout')) forbiddenItems.push('Manual checkout');
                if (text.includes('Manual checkout locked while managed sessions are active')) forbiddenItems.push('mutex notice');
                if (drawer.querySelector('.text-warn')) forbiddenItems.push('yellow mutex notice');
                return {
                    open: true,
                    insideViewport,
                    clippedX: drawer.scrollWidth > drawer.clientWidth + 1,
                    missingItems,
                    forbiddenItems,
                    drawerRect: { x: r.x, y: r.y, width: r.width, height: r.height, right: r.right, bottom: r.bottom },
                };
            })()"#,
        )
        .await?;

    let drawer: DrawerAuditPayload = serde_json::from_value(raw_drawer)
        .map_err(|err| HarnessError::json("decode mobile drawer audit", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-mobile-drawer: mobile drawer fits inside viewport with New chat, Import, #266 badge, zero clipping, and without Branch checkout, Manual checkout, or mutex notice",
        ),
        passed: drawer.open
            && drawer.inside_viewport
            && !drawer.clipped_x
            && drawer.missing_items.is_empty()
            && drawer.forbidden_items.is_empty(),
        actual: json!(drawer),
        diagnostic: false,
    });
    audit_mobile_viewport(
        ctx,
        "sessions-mobile-drawer",
        &[r#"aside[aria-label="Chats"]"#],
    )
    .await?;
    ctx.capture("sessions-mobile-drawer", None).await
}

async fn run_sessions_worktree_popover(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page
        .click_by_selector_and_text(
            r#"aside[aria-label="Chats"] button"#,
            "Verify worktree switcher popover",
        )
        .await?;

    ctx.page
        .wait_for_condition(
            "switched to idle session 302 with enabled worktree selector",
            r#"(() => {
                const drawerClosed = Boolean(document.querySelector('aside[aria-label="Chats"][aria-hidden="true"]'));
                const wtBtn = document.querySelector('[data-stage-utility-bar="true"] button[aria-label="Select worktree"]');
                return drawerClosed && Boolean(wtBtn) && !wtBtn.disabled;
            })()"#,
            Duration::from_secs(10),
        )
        .await?;

    ctx.page
        .click_selector(r#"[data-stage-utility-bar="true"] button[aria-label="Select worktree"]"#)
        .await?;

    ctx.page
        .wait_for_condition(
            "worktree selector popover visible",
            r#"Boolean(document.querySelector('[role="dialog"][aria-label="Worktree selector"]'))"#,
            Duration::from_secs(10),
        )
        .await?;

    check_worktree_popover_geometry(ctx).await?;
    audit_mobile_viewport(
        ctx,
        "sessions-worktree-popover",
        &[
            "[data-stage-utility-bar=\"true\"]",
            r#"[role="dialog"][aria-label="Worktree selector"]"#,
        ],
    )
    .await?;
    ctx.capture("sessions-worktree-popover", None).await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorktreePopoverAuditPayload {
    found: bool,
    bar_bottom: f64,
    popover_top: f64,
    popover_left: f64,
    popover_right: f64,
    popover_bottom: f64,
    viewport_width: f64,
    viewport_height: f64,
    scroll_width: f64,
    client_width: f64,
}

async fn check_worktree_popover_geometry(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                const pop = document.querySelector('[role="dialog"][aria-label="Worktree selector"]');
                if (!bar || !pop) {
                    return {
                        found: false,
                        barBottom: 0,
                        popoverTop: 0,
                        popoverLeft: 0,
                        popoverRight: 0,
                        popoverBottom: 0,
                        viewportWidth: window.innerWidth,
                        viewportHeight: window.innerHeight,
                        scrollWidth: 0,
                        clientWidth: 0,
                    };
                }
                const br = bar.getBoundingClientRect();
                const pr = pop.getBoundingClientRect();
                return {
                    found: true,
                    barBottom: br.bottom,
                    popoverTop: pr.top,
                    popoverLeft: pr.left,
                    popoverRight: pr.right,
                    popoverBottom: pr.bottom,
                    viewportWidth: window.innerWidth,
                    viewportHeight: window.innerHeight,
                    scrollWidth: pop.scrollWidth,
                    clientWidth: pop.clientWidth,
                };
            })()"#,
        )
        .await?;

    let pop: WorktreePopoverAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode worktree popover audit", err))?;

    let below_bar = pop.popover_top >= pop.bar_bottom - 1.0;
    let in_bounds = pop.popover_left >= -1.0
        && pop.popover_right <= pop.viewport_width + 1.0
        && pop.popover_bottom <= pop.viewport_height + 1.0;
    let no_overflow = pop.scroll_width <= pop.client_width + 1.0;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "sessions-worktree-popover: Worktree selector sits strictly below stage utility bar (popover.top >= bar.bottom - 1), fits in viewport, and has zero horizontal overflow",
        ),
        passed: pop.found && below_bar && in_bounds && no_overflow,
        actual: json!(pop),
        diagnostic: false,
    });
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BoardInspectorAuditPayload {
    open: bool,
    inside_viewport: bool,
    clipped_x: bool,
    bg_alpha: f64,
    backdrop_filter: String,
    missing_items: Vec<String>,
}

const BOARD_INSPECTOR_WAIT_JS: &str = r#"(() => {
    const pane = document.querySelector('aside[aria-label="Global workspace sidepane"]');
    if (!pane) return false;
    const cs = getComputedStyle(pane);
    if (cs.display === 'none' || pane.getBoundingClientRect().width <= 0.5) return false;
    const text = pane.textContent || '';
    return text.includes('Agent session for task')
        && text.includes('Open Session #301')
        && text.includes('#266.1')
        && text.includes('#266.2');
})()"#;

async fn run_board_inspector(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page
        .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/board/task/266")))
        .await?;

    ctx.page
        .wait_for_condition(
            "board task inspector opened for task #266",
            BOARD_INSPECTOR_WAIT_JS,
            Duration::from_secs(15),
        )
        .await?;

    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const pane = document.querySelector('aside[aria-label="Global workspace sidepane"]');
                const isOpen = pane
                    && getComputedStyle(pane).display !== 'none'
                    && pane.getBoundingClientRect().width > 0.5;
                if (!isOpen) {
                    return {
                        open: false,
                        insideViewport: false,
                        clippedX: false,
                        bgAlpha: 0,
                        backdropFilter: '',
                        missingItems: ['board sidepane'],
                    };
                }
                const r = pane.getBoundingClientRect();
                const cs = getComputedStyle(pane);
                const canvas = document.createElement('canvas');
                canvas.width = 1;
                canvas.height = 1;
                const c2d = canvas.getContext('2d');
                let bgAlpha = 0;
                if (c2d) {
                    c2d.clearRect(0, 0, 1, 1);
                    c2d.fillStyle = cs.backgroundColor;
                    c2d.fillRect(0, 0, 1, 1);
                    bgAlpha = c2d.getImageData(0, 0, 1, 1).data[3] / 255;
                }
                const text = pane.textContent || '';
                const hasTitleField = Array.from(pane.querySelectorAll('input, textarea')).some(el => {
                    const val = el.value || '';
                    return val.includes('Unify mobile sessions bar');
                });
                const hasDescriptionField = Array.from(pane.querySelectorAll('textarea')).some(el => {
                    const val = el.value || '';
                    return val.includes('running multi-clause activity chains');
                });
                const missingItems = [];
                if (!pane.querySelector('section[aria-label="Agent session for task"]')) missingItems.push('Agent session for task');
                if (!Array.from(pane.querySelectorAll('button')).some(b => (b.textContent || '').includes('Open Session #301'))) missingItems.push('Open Session #301');
                if (!hasTitleField) missingItems.push('title field');
                if (!hasDescriptionField) missingItems.push('description field');
                if (!(text.includes('#266.1') && text.includes('#266.2'))) missingItems.push('subtasks');
                return {
                    open: true,
                    insideViewport: r.left >= -1 && r.right <= window.innerWidth + 1,
                    clippedX: pane.scrollWidth > pane.clientWidth + 1,
                    bgAlpha,
                    backdropFilter: cs.backdropFilter || '',
                    missingItems,
                };
            })()"#,
        )
        .await?;

    let inspector: BoardInspectorAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode board inspector audit", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "board-task-inspector: renders opaque mobile surface (alpha >= 0.98) with Agent session for task, Open Session #301, editable title/description, subtasks #266.1/#266.2 inside viewport without horizontal overflow",
        ),
        passed: inspector.open
            && inspector.inside_viewport
            && !inspector.clipped_x
            && inspector.bg_alpha >= 0.98
            && inspector.missing_items.is_empty(),
        actual: json!(inspector),
        diagnostic: false,
    });
    audit_mobile_viewport(
        ctx,
        "board-task-inspector",
        &[
            r#"aside[aria-label="Global workspace sidepane"] header"#,
            r#"aside[aria-label="Global workspace sidepane"] section[aria-label="Agent session for task"]"#,
            r#"aside[aria-label="Global workspace sidepane"] [role="tablist"]"#,
        ],
    )
    .await?;
    ctx.capture("board-task-inspector", None).await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClippedRowMetric {
    heading: String,
    client_height: f64,
    scroll_height: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsModelsAuditPayload {
    open: bool,
    full_screen: bool,
    rect: Option<serde_json::Value>,
    clipped_x: bool,
    policy_row_height: Option<f64>,
    custom_form_height: Option<f64>,
    missing_items: Vec<String>,
    clipped_y_rows: Vec<ClippedRowMetric>,
}

const SETTINGS_MODELS_AUDIT_JS: &str = r#"(() => {
    const dlg = document.querySelector('aside[role="dialog"][aria-label="Settings"]');
    if (!dlg) {
        return {
            open: false,
            fullScreen: false,
            rect: null,
            clippedX: false,
            policyRowHeight: null,
            customFormHeight: null,
            missingItems: ['settings modal'],
            clippedYRows: [],
        };
    }
    const r = dlg.getBoundingClientRect();
    const fullScreen = r.top <= 1 && r.left <= 1
        && r.width >= window.innerWidth - 1
        && r.height >= window.innerHeight - 1;
    const text = dlg.textContent || '';
    const missingItems = [];
    if (dlg.querySelectorAll('div[role="radiogroup"][aria-label="Model allowlist policy"] button[role="radio"]').length !== 2) missingItems.push('policy controls');
    if (dlg.querySelectorAll('div[role="tablist"][aria-label="Filter models by harness"] button[role="tab"]').length < 4) missingItems.push('harness filter tabs');
    if (!(text.includes('Gemini Neon') && text.includes('Claude Opus 5.5') && text.includes('Qwen 3 Coder Custom'))) missingItems.push('model rows');
    if (dlg.querySelectorAll('div[role="group"][aria-label="Supported reasoning efforts"] button').length < 4) missingItems.push('effort toggles');
    if (!dlg.querySelector('#bs-custom-model-slug') || !dlg.querySelector('button[aria-label="Edit custom model"]')) missingItems.push('custom model controls');
    const legacyRows = Array.from(dlg.querySelectorAll('.bs-settings-row'));
    const policyGroup = dlg.querySelector('div[role="radiogroup"][aria-label="Model allowlist policy"]');
    const policyRow = legacyRows.find(row => (row.textContent || '').includes('Restrict to enabled models'))
        || (policyGroup ? policyGroup.parentElement : null);
    const slugInput = dlg.querySelector('#bs-custom-model-slug');
    const findCustomForm = (node) => {
        let cur = node ? node.parentElement : null;
        while (cur && cur !== dlg) {
            if (cur.querySelector('div[role="group"][aria-label="Supported reasoning efforts"]')) {
                return cur;
            }
            cur = cur.parentElement;
        }
        return null;
    };
    const customFormRow = legacyRows.find(row => Boolean(row.querySelector('#bs-custom-model-slug')))
        || findCustomForm(slugInput);
    const rows = legacyRows.length > 0
        ? legacyRows
        : [policyRow, customFormRow].filter(Boolean);
    const clippedYRows = [];
    for (const row of rows) {
        const cs = getComputedStyle(row);
        if ((cs.overflowY !== 'visible' && row.scrollHeight > row.clientHeight + 2) || row.clientHeight < 40) {
            clippedYRows.push({
                heading: (row.textContent || '').trim().replace(/\s+/g, ' ').slice(0, 48),
                clientHeight: row.clientHeight,
                scrollHeight: row.scrollHeight,
            });
        }
    }
    return {
        open: true,
        fullScreen,
        rect: { top: r.top, left: r.left, width: r.width, height: r.height, innerWidth: window.innerWidth, innerHeight: window.innerHeight },
        clippedX: dlg.scrollWidth > dlg.clientWidth + 1,
        policyRowHeight: policyRow ? policyRow.clientHeight : null,
        customFormHeight: customFormRow ? customFormRow.clientHeight : null,
        missingItems,
        clippedYRows,
    };
})()"#;

async fn run_settings_models(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page.navigate(&ctx.url("/?settings=models")).await?;

    ctx.page
        .wait_for_condition(
            "Settings > Models panel mounted with policy controls and model rows",
            r#"(() => {
                const dlg = document.querySelector('aside[role="dialog"][aria-label="Settings"]');
                if (!dlg) return false;
                const policy = dlg.querySelector('div[role="radiogroup"][aria-label="Model allowlist policy"]');
                const text = dlg.textContent || '';
                return Boolean(policy && text.includes('Gemini Neon') && text.includes('Qwen 3 Coder Custom'));
            })()"#,
            Duration::from_secs(15),
        )
        .await?;

    ctx.page
        .click_by_selector_and_text(
            r#"aside[role="dialog"][aria-label="Settings"] button"#,
            "Add model",
        )
        .await?;

    ctx.page
        .wait_for_condition(
            "Custom model form and effort toggles rendered",
            r#"Boolean(document.querySelector('div[role="group"][aria-label="Supported reasoning efforts"]'))"#,
            Duration::from_secs(10),
        )
        .await?;

    let raw = ctx.page.eval_json(SETTINGS_MODELS_AUDIT_JS).await?;

    let models: SettingsModelsAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode settings models audit", err))?;

    let rows_uncrushed = models.policy_row_height.is_some_and(|h| h >= 50.0)
        && models.custom_form_height.is_some_and(|h| h >= 120.0);

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "settings-models: renders 100% full-screen on mobile with uncrushed Restrict to enabled models row and Add custom model form, policy controls, harness filters, model rows, and effort toggles without clipping",
        ),
        passed: models.open
            && models.full_screen
            && !models.clipped_x
            && rows_uncrushed
            && models.missing_items.is_empty()
            && models.clipped_y_rows.is_empty(),
        actual: json!(models),
        diagnostic: false,
    });
    audit_mobile_viewport(
        ctx,
        "settings-models",
        &[
            r#"aside[role="dialog"][aria-label="Settings"] .bs-settings-inspector-head"#,
            r#"aside[role="dialog"][aria-label="Settings"] .bs-settings-row"#,
            r#"aside[role="dialog"][aria-label="Settings"] [aria-label="Settings sections"]"#,
        ],
    )
    .await?;
    ctx.capture("settings-models", None).await
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScratchChatAuditPayload {
    bar_found: bool,
    missing_items: Vec<String>,
    out_of_bounds_items: Vec<String>,
}

async fn run_scratch_chat(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page.navigate(&ctx.url("/scratch/chat/401")).await?;

    ctx.page
        .wait_for_condition(
            "scratch headless chat header, Stop VM button, and composer mounted",
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                const stopVm = document.querySelector('button[aria-label="Stop VM"]');
                const composer = document.querySelector('textarea[data-manager-composer-input="true"]');
                const text = (document.body && document.body.textContent) || '';
                return Boolean(bar && stopVm && composer && text.includes('vm-scratch-401'));
            })()"#,
            Duration::from_secs(15),
        )
        .await?;

    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                const openChats = bar ? bar.querySelector('button[aria-label="Open chats"]') : null;
                const stopVm = document.querySelector('button[aria-label="Stop VM"]');
                const composer = document.querySelector('div:has(> textarea[data-manager-composer-input="true"])');
                const vw = window.innerWidth;
                const stopRect = stopVm ? stopVm.getBoundingClientRect() : null;
                const compRect = composer ? composer.getBoundingClientRect() : null;
                const missingItems = [];
                const outOfBoundsItems = [];
                if (!openChats || openChats.getBoundingClientRect().width <= 0.5) missingItems.push('Open chats');
                if (!stopRect || stopRect.width <= 0.5 || stopRect.height <= 0.5) missingItems.push('Stop VM');
                if (!compRect || compRect.width <= 0.5 || compRect.height <= 0.5) missingItems.push('composer');
                if (stopRect && (stopRect.left < -1 || stopRect.right > vw + 1)) outOfBoundsItems.push('Stop VM');
                if (compRect && (compRect.left < -1 || compRect.right > vw + 1)) outOfBoundsItems.push('composer');
                return {
                    barFound: Boolean(bar),
                    missingItems,
                    outOfBoundsItems,
                };
            })()"#,
        )
        .await?;

    let scratch: ScratchChatAuditPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode scratch chat audit", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "scratch-chat: mobile Scratch header, Stop VM button, and composer render cleanly inside viewport",
        ),
        passed: scratch.bar_found
            && scratch.missing_items.is_empty()
            && scratch.out_of_bounds_items.is_empty(),
        actual: json!(scratch),
        diagnostic: false,
    });
    audit_mobile_viewport(
        ctx,
        "scratch-chat",
        &[
            "[data-stage-utility-bar=\"true\"]",
            "[data-manager-composer-shell=\"true\"]",
        ],
    )
    .await?;
    ctx.capture("scratch-chat", None).await
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        run_sessions_running_chain(ctx).await?;
        run_sessions_mobile_drawer(ctx).await?;
        run_sessions_worktree_popover(ctx).await?;
        run_board_inspector(ctx).await?;
        run_settings_models(ctx).await?;
        run_scratch_chat(ctx).await?;
        Ok(())
    })
}
