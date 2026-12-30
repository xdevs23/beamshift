// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    AgentSessionStatusWire, GetServerDraftResponse, GitHeadState, GitRepoStatus,
    HeadlessSessionSummary, HostCommandSnapshotRecord, ImportedSessionOriginDto, ManagerBlockDto,
    ManagerBlockPayloadDto, ManagerConversationDto, ManagerConversationResponse,
    ManagerConversationSettingsDto, ManagerHistoryWindowDto, ManagerOwningVmDto,
    ManagerOwningVmState, ManagerRole, ManagerToolKind, ManagerToolPresentationDto,
    ReasoningEffortLevel, TerminalSessionImportModeWire,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{HarnessError, HarnessResult};
use crate::measure::{box_of, check_inside, check_no_horizontal_clipping};
use crate::png_codec::synthetic_card_png;
use crate::receipt::{FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, base_shell_fixtures, clean_git_status, default_catalog, harness_id,
    project_stage_fixtures, standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "imported-chat-spine",
    purpose: "Verify an imported Antigravity session displays its imported banner, normalized Gemini Neon + High effort composer controls, collapsed thinking/tool spine with inline image thumbnails (standalone, 1-line, 2-line capped with +1 overflow, broken-image promotion, disambiguated tooltips), zero height regression against 1-line and 2-line baselines, and thumbnail strip removal on expand.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/imported_chat_spine.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

struct ShotFixtureSpec {
    rel_path: &'static str,
    width: u32,
    height: u32,
    bg: [u8; 4],
    accent: [u8; 4],
    optional: bool,
}

const STANDALONE_SHOT_FIXTURE: ShotFixtureSpec = ShotFixtureSpec {
    rel_path: "shots/standalone-preview.png",
    width: 300,
    height: 200,
    bg: [44, 52, 68, 255],
    accent: [155, 200, 255, 255],
    optional: false,
};

const ONE_LINE_SHOT_FIXTURES: &[ShotFixtureSpec] = &[
    ShotFixtureSpec {
        rel_path: "shots/a.png",
        width: 320,
        height: 220,
        bg: [34, 48, 70, 255],
        accent: [110, 185, 255, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/b.png",
        width: 260,
        height: 320,
        bg: [40, 62, 52, 255],
        accent: [125, 225, 170, 255],
        optional: false,
    },
];

const TWO_LINE_NO_IMG_FILES: &[&str] = &[
    "docs/settings-header-dark-spec.css",
    "docs/settings-header-light-spec.css",
    "docs/popover-stacking-dark-spec.css",
    "docs/popover-stacking-light-spec.css",
];

const MULTI_LINE_SHOT_FIXTURES: &[ShotFixtureSpec] = &[
    ShotFixtureSpec {
        rel_path: "shots/settings-header-dark-capture.png",
        width: 320,
        height: 220,
        bg: [34, 48, 70, 255],
        accent: [110, 185, 255, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/settings-header-light-capture.png",
        width: 260,
        height: 320,
        bg: [40, 62, 52, 255],
        accent: [125, 225, 170, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/popover-stacking-dark-capture.png",
        width: 340,
        height: 200,
        bg: [62, 46, 42, 255],
        accent: [245, 170, 115, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/popover-stacking-light.png",
        width: 280,
        height: 280,
        bg: [56, 44, 72, 255],
        accent: [195, 145, 255, 255],
        optional: true,
    },
];

const BROKEN_SHOT_REL_PATH: &str = "shots/broken/missing.png";

const PROMOTED_SHOT_FIXTURES: &[ShotFixtureSpec] = &[
    ShotFixtureSpec {
        rel_path: "shots/dark/card.png",
        width: 300,
        height: 220,
        bg: [36, 42, 62, 255],
        accent: [130, 175, 255, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/light/card.png",
        width: 300,
        height: 220,
        bg: [66, 62, 48, 255],
        accent: [245, 210, 120, 255],
        optional: false,
    },
    ShotFixtureSpec {
        rel_path: "shots/promo/promoted.png",
        width: 300,
        height: 220,
        bg: [44, 62, 58, 255],
        accent: [125, 235, 200, 255],
        optional: false,
    },
];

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

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpineButtonMetric {
    aria_expanded: Option<String>,
    text: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ControlsAndSpinePayload {
    banner_text: Option<String>,
    model_text: Option<String>,
    effort_text: Option<String>,
    spine_buttons: Vec<SpineButtonMetric>,
    raw_tool_result_visible: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThumbImgMetric {
    src: String,
    alt: String,
    title: String,
    decoded: bool,
    width: f64,
    height: f64,
    inside_button: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ThumbStripMetric {
    aria_hidden: Option<String>,
    strip_inside_button: bool,
    chevron_gap_px: Option<f64>,
    overlaps_header: bool,
    inside_main: bool,
    badge_texts: Vec<String>,
    nested_interactive: usize,
    imgs: Vec<ThumbImgMetric>,
}

impl ThumbStripMetric {
    fn all_decoded(&self) -> bool {
        !self.imgs.is_empty() && self.imgs.iter().all(|img| img.decoded)
    }

    fn all_imgs_inside_button(&self) -> bool {
        !self.imgs.is_empty() && self.imgs.iter().all(|img| img.inside_button)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SpineRowMetric {
    text: String,
    aria_expanded: Option<String>,
    height: f64,
    width: f64,
    has_strip: bool,
    strip: Option<ThumbStripMetric>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChainThumbsMetricsPayload {
    rows: Vec<SpineRowMetric>,
    viewport_overflow_px: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpandChainStatePayload {
    aria_expanded: Option<String>,
    target_strip_count: usize,
    remaining_page_strips: usize,
    step_thumb_count: usize,
    step_thumbs_decoded: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExpandStepStatePayload {
    clicked_step_expanded: Option<String>,
    clicked_step_thumb_count: usize,
    remaining_step_thumbs: usize,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StageBarButtonBox {
    label: String,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StageBarGeometryPayload {
    bar_found: bool,
    viewport_width: f64,
    button_count: usize,
    overlap_pairs: Vec<(String, String)>,
    out_of_bounds_labels: Vec<String>,
    open_chats_width: Option<f64>,
    buttons: Vec<StageBarButtonBox>,
}

fn push_read_file_pair(
    blocks: &mut Vec<ManagerBlockDto>,
    next_id: &mut i64,
    ts: i64,
    call_id: &str,
    input_path: &str,
    summary_path: &str,
    output: &str,
) {
    let label = format!("Read {summary_path}");
    push_tool_pair(
        blocks,
        next_id,
        ToolPairSpec {
            ts,
            call_id,
            name: "read_file",
            input: json!({ "path": input_path }).to_string(),
            kind: ManagerToolKind::FileRead,
            label: &label,
            summary: summary_path,
            output,
        },
    );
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
        created_at: spec.ts + 500,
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

fn imported_spine_blocks() -> Vec<ManagerBlockDto> {
    let mut blocks = vec![
        ManagerBlockDto {
            id: 1,
            created_at: FIXED_CLOCK_START_MS - 180_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: String::from(
                    "Audit the settings popover stacking context and check CSS overflow rules.",
                ),
                queued_from: None,
            },
        },
        ManagerBlockDto {
            id: 2,
            created_at: FIXED_CLOCK_START_MS - 175_000,
            payload: ManagerBlockPayloadDto::Thinking {
                content: String::from(
                    "Inspecting crates/web/style.css for .bs-rim-row overflow and isolate declarations.",
                ),
            },
        },
        ManagerBlockDto {
            id: 3,
            created_at: FIXED_CLOCK_START_MS - 170_000,
            payload: ManagerBlockPayloadDto::ToolCall {
                call_id: String::from("call-read-1"),
                name: String::from("read_file"),
                input: String::from(r#"{"path":"crates/web/style.css","start":1230,"end":1245}"#),
                interactive: false,
                presentation: ManagerToolPresentationDto {
                    kind: ManagerToolKind::FileRead,
                    label: String::from("Read crates/web/style.css"),
                    summary: String::from("lines 1230-1245"),
                    task_id: None,
                    draft_id: None,
                    draft_kind: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
        },
        ManagerBlockDto {
            id: 4,
            created_at: FIXED_CLOCK_START_MS - 168_000,
            payload: ManagerBlockPayloadDto::ToolResult {
                call_id: String::from("call-read-1"),
                source_block_id: 3,
                content: String::from(
                    ".bs-rim-row { @apply relative isolate overflow-hidden rounded-lg bg-transparent; }",
                ),
                render_version: 1,
                task_id: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        },
        ManagerBlockDto {
            id: 5,
            created_at: FIXED_CLOCK_START_MS - 160_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: String::from(
                    "Found `.bs-rim-row` applying `overflow-hidden` and `isolate`, which clips dropdown menus rendered inside settings rows.",
                ),
                queued_from: None,
            },
        },
    ];

    let mut next_id = 6_i64;
    append_standalone_image_turn(&mut blocks, &mut next_id);
    append_one_line_image_chain_turn(&mut blocks, &mut next_id);
    append_two_line_no_image_baseline_turn(&mut blocks, &mut next_id);
    append_multi_line_image_chain_turn(&mut blocks, &mut next_id);
    append_broken_image_promotion_turn(&mut blocks, &mut next_id);
    blocks
}

fn append_standalone_image_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 150_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from("Inspect the standalone preview capture."),
            queued_from: None,
        },
    });
    *next_id += 1;

    push_read_file_pair(
        blocks,
        next_id,
        FIXED_CLOCK_START_MS - 148_000,
        "call-standalone-img",
        STANDALONE_SHOT_FIXTURE.rel_path,
        STANDALONE_SHOT_FIXTURE.rel_path,
        "Showing binary file of type image/png",
    );

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 144_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from("Standalone preview matches the expected layout."),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn append_one_line_image_chain_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 130_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from("Compare the dark and light header captures."),
            queued_from: None,
        },
    });
    *next_id += 1;

    push_read_file_pair(
        blocks,
        next_id,
        FIXED_CLOCK_START_MS - 128_000,
        "call-img-1",
        "shots/a.png",
        "shots/a.png",
        "Showing binary file of type image/png",
    );
    push_read_file_pair(
        blocks,
        next_id,
        FIXED_CLOCK_START_MS - 127_000,
        "call-img-2",
        "shots/b.png",
        "shots/b.png",
        "Showing binary file of type image/png",
    );
    push_read_file_pair(
        blocks,
        next_id,
        FIXED_CLOCK_START_MS - 126_000,
        "call-img-3-dup",
        "/workspace/beamshift/shots/a.png",
        "shots/a.png",
        "Showing binary file of type image/png",
    );

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 124_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from("Both header captures align cleanly across themes."),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn append_two_line_no_image_baseline_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 110_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from("Check all four stylesheet specifications for popover clipping."),
            queued_from: None,
        },
    });
    *next_id += 1;

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 109_000,
        payload: ManagerBlockPayloadDto::Thinking {
            content: String::from(
                "Reviewing the four stylesheet specifications before checking popover clipping.",
            ),
        },
    });
    *next_id += 1;

    for (rel_path, offset) in TWO_LINE_NO_IMG_FILES.iter().zip(0_i64..) {
        let call_id = format!("call-twoline-base-{offset}");
        let ts = FIXED_CLOCK_START_MS - 108_000 + offset * 1_000;
        push_read_file_pair(
            blocks,
            next_id,
            ts,
            &call_id,
            rel_path,
            rel_path,
            "/* css */",
        );
    }

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 98_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from("Stylesheet specifications confirm the expected stacking rules."),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn append_multi_line_image_chain_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 90_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from(
                "Review all four regression captures and verify popover stacking.",
            ),
            queued_from: None,
        },
    });
    *next_id += 1;

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 89_000,
        payload: ManagerBlockPayloadDto::Thinking {
            content: String::from(
                "Checking all four visual regression captures before patching .bs-rim-row.",
            ),
        },
    });
    *next_id += 1;

    for (spec, offset) in MULTI_LINE_SHOT_FIXTURES.iter().zip(0_i64..) {
        let call_id = format!("call-multi-img-{offset}");
        let ts = FIXED_CLOCK_START_MS - 88_000 + offset * 1_000;
        push_read_file_pair(
            blocks,
            next_id,
            ts,
            &call_id,
            spec.rel_path,
            spec.rel_path,
            "Showing binary file of type image/png",
        );
    }

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 78_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from(
                "Patched `.bs-rim-row` and verified all four captures render cleanly.",
            ),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn append_broken_image_promotion_turn(blocks: &mut Vec<ManagerBlockDto>, next_id: &mut i64) {
    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 68_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: String::from("Verify fallback promotion when an archived capture is missing."),
            queued_from: None,
        },
    });
    *next_id += 1;

    push_read_file_pair(
        blocks,
        next_id,
        FIXED_CLOCK_START_MS - 66_000,
        "call-broken-img-0",
        BROKEN_SHOT_REL_PATH,
        BROKEN_SHOT_REL_PATH,
        "Showing binary file of type image/png",
    );

    for (spec, offset) in PROMOTED_SHOT_FIXTURES.iter().zip(1_i64..) {
        let call_id = format!("call-broken-img-{offset}");
        let ts = FIXED_CLOCK_START_MS - 66_000 + offset * 1_000;
        push_read_file_pair(
            blocks,
            next_id,
            ts,
            &call_id,
            spec.rel_path,
            spec.rel_path,
            "Showing binary file of type image/png",
        );
    }

    blocks.push(ManagerBlockDto {
        id: *next_id,
        created_at: FIXED_CLOCK_START_MS - 55_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: String::from(
                "Promoted the next available capture after skipping the missing image.",
            ),
            queued_from: None,
        },
    });
    *next_id += 1;
}

fn append_shot_fixtures(fixtures: &mut Vec<ResponseFixture>) -> HarnessResult<()> {
    for spec in std::iter::once(&STANDALONE_SHOT_FIXTURE)
        .chain(ONE_LINE_SHOT_FIXTURES.iter())
        .chain(MULTI_LINE_SHOT_FIXTURES.iter())
        .chain(PROMOTED_SHOT_FIXTURES.iter())
    {
        let png_bytes = synthetic_card_png(spec.width, spec.height, spec.bg, spec.accent)?;
        let mut fixture = ResponseFixture::get_bytes(
            format!("imported.file.{}", spec.rel_path),
            format!("/api/projects/{PROJECT_ID}/files/{}", spec.rel_path),
            "image/png",
            png_bytes,
            FixturePolicy::Repeat,
        );
        if spec.optional {
            fixture = fixture.with_optional();
        }
        fixtures.push(fixture);
    }

    fixtures.push(
        ResponseFixture::get_bytes(
            format!("imported.file.{BROKEN_SHOT_REL_PATH}"),
            format!("/api/projects/{PROJECT_ID}/files/{BROKEN_SHOT_REL_PATH}"),
            "text/plain",
            b"not found".to_vec(),
            FixturePolicy::Repeat,
        )
        .with_status(404),
    );
    Ok(())
}

fn imported_conversation_response(
    agy: beamshift_contracts::HarnessId,
    blocks: Vec<ManagerBlockDto>,
    last_block_id: i64,
) -> ManagerConversationResponse {
    let conv = ManagerConversationDto {
        id: 102,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: last_block_id,
        created_at: FIXED_CLOCK_START_MS - 180_000,
        board_notifications_enabled: false,
        title: Some(String::from("Imported Antigravity refactor")),
        preview: String::from(
            "Promoted the next available capture after skipping the missing image.",
        ),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 55_000),
        is_running: false,
        worktree_id: None,
        worktree_branch: None,
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: Some(ImportedSessionOriginDto {
            harness: agy.clone(),
            harness_label: String::from("Antigravity"),
            source_session_id: String::from("55d8054a-conv"),
            mode: TerminalSessionImportModeWire::Resume,
            history_truncated: false,
            imported_turn_count: 6,
        }),
    };

    ManagerConversationResponse {
        conversations: vec![conv.clone()],
        active_conversation: Some(conv),
        blocks,
        history: ManagerHistoryWindowDto::default(),
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: agy,
            model: String::from("gemini-neon"),
            reasoning_effort: ReasoningEffortLevel::High,
        }),
        latest_project_settings: None,
        is_running: false,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: Some(ManagerOwningVmDto {
            vm_id: String::from("vm-imported-102"),
            state: ManagerOwningVmState::Idle,
        }),
        available_commands: Vec::new(),
    }
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let agy = harness_id("agy")?;
    let headless = vec![HeadlessSessionSummary {
        conversation_id: 102,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        title: Some(String::from("Imported Antigravity refactor")),
        harness: Some(agy.clone()),
        worktree_branch: None,
        task_id: None,
        task_key: None,
        status: AgentSessionStatusWire::Idle,
        uptime_secs: None,
        updated_at: FIXED_CLOCK_START_MS - 30_000,
    }];

    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &headless)?;
    let mut stage_fixtures = project_stage_fixtures(PROJECT_ID)?;
    stage_fixtures.retain(|item| item.key != "project.git_status");
    let mut ahead_git = clean_git_status();
    if let GitRepoStatus::Repo(ref mut snapshot) = ahead_git.repo
        && let GitHeadState::Branch { ref mut ahead, .. } = snapshot.head
    {
        *ahead = 62;
    }
    stage_fixtures.push(
        ResponseFixture::get_json(
            "project.git_status",
            format!("/api/projects/{PROJECT_ID}/git/status"),
            FixturePolicy::Repeat,
            &ahead_git,
        )?
        .with_optional(),
    );
    fixtures.extend(stage_fixtures);
    fixtures.push(ResponseFixture::get_json(
        "imported.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &default_catalog()?,
    )?);
    let empty_draft = GetServerDraftResponse {
        draft: None,
        revision: None,
    };
    fixtures.push(
        ResponseFixture::get_json(
            "imported.draft_102",
            format!("/api/projects/{PROJECT_ID}/drafts"),
            FixturePolicy::Repeat,
            &empty_draft,
        )?
        .with_query(&[("scope_kind", "coding_chat"), ("target_id", "102")])
        .with_optional(),
    );
    append_shot_fixtures(&mut fixtures)?;

    let blocks = imported_spine_blocks();
    let last_block_id = blocks
        .last()
        .ok_or_else(|| HarnessError::fixture("imported spine blocks must not be empty"))?
        .id;
    let response = imported_conversation_response(agy, blocks, last_block_id);

    fixtures.push(
        ResponseFixture::get_json(
            "imported.conversation_102",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            &response,
        )?
        .with_query(&[("conversation_id", "102")]),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "imported.conversation_default",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            &response,
        )?
        .with_optional(),
    );

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

async fn check_imported_controls_and_spine(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const banner = document.querySelector('.imported-banner, main .bs-rim-left[data-tone="info"]');
                const modelBtn = document.querySelector('button[aria-label="Select model: Gemini Neon"]');
                const effortBtn = document.querySelector('button[aria-label="Reasoning effort: High"]');
                const spineButtons = Array.from(document.querySelectorAll('main button[aria-expanded]'))
                    .filter(btn => !btn.closest('div:has(> textarea[data-manager-composer-input="true"])'))
                    .map(btn => ({
                        ariaExpanded: btn.getAttribute('aria-expanded'),
                        text: (btn.textContent || '').trim(),
                    }));
                const bodyText = (document.body && document.body.textContent) || '';
                return {
                    bannerText: banner ? (banner.textContent || '').trim() : null,
                    modelText: modelBtn ? (modelBtn.textContent || '').trim() : null,
                    effortText: effortBtn ? (effortBtn.textContent || '').trim() : null,
                    spineButtons,
                    rawToolResultVisible: bodyText.includes('@apply relative isolate'),
                };
            })()"#,
        )
        .await?;

    let controls: ControlsAndSpinePayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode imported controls and spine payload", err))?;

    let banner_ok = controls
        .banner_text
        .as_deref()
        .is_some_and(|t| t.contains("Antigravity"));
    let model_ok = controls
        .model_text
        .as_deref()
        .is_some_and(|t| t.contains("Gemini Neon"));
    let effort_ok = controls
        .effort_text
        .as_deref()
        .is_some_and(|t| t.contains("High"));

    let all_collapsed = !controls.spine_buttons.is_empty()
        && controls
            .spine_buttons
            .iter()
            .all(|b| b.aria_expanded.as_deref() == Some("false"));
    let has_spine_summary = controls.spine_buttons.iter().any(|b| {
        b.text.contains("Thought")
            || b.text.contains("Read")
            || b.text.contains("style.css")
            || b.text.contains("Inspecting")
    });

    ctx.check(MeasurementRecord {
        predicate: String::from("Imported banner displays Antigravity origin"),
        passed: banner_ok,
        actual: json!({ "bannerText": controls.banner_text }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Composer renders normalized model label 'Gemini Neon' and effort 'High'",
        ),
        passed: model_ok && effort_ok,
        actual: json!({
            "modelText": controls.model_text,
            "effortText": controls.effort_text
        }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Thinking/tool spine renders collapsed (aria-expanded=\"false\") with summary text and hides raw tool output",
        ),
        passed: all_collapsed && has_spine_summary && !controls.raw_tool_result_visible,
        actual: json!({
            "spineButtons": controls.spine_buttons,
            "rawToolResultVisible": controls.raw_tool_result_visible
        }),
        diagnostic: false,
    });
    Ok(())
}

const CHAIN_THUMBS_METRICS_JS: &str = r#"(() => {
    const spineButtons = Array.from(document.querySelectorAll('main button[aria-expanded]'))
        .filter(btn => !btn.closest('div:has(> textarea[data-manager-composer-input="true"])'));
    const mainRect = document.querySelector('main')?.getBoundingClientRect() || null;
    const rectsOverlap = (a, b) =>
        a.right > b.left + 0.5
        && a.left < b.right - 0.5
        && a.bottom > b.top + 0.5
        && a.top < b.bottom - 0.5;
    const rows = spineButtons.map(btn => {
        const text = (btn.textContent || '').trim();
        const btnRect = btn.getBoundingClientRect();
        const strip = btn.querySelector('[data-chain-image-thumbs="true"]');
        const chevron = btn.lastElementChild;
        const chevronRect = chevron ? chevron.getBoundingClientRect() : null;
        if (!strip) {
            return {
                text,
                ariaExpanded: btn.getAttribute('aria-expanded'),
                height: btnRect.height,
                width: btnRect.width,
                hasStrip: false,
                strip: null,
            };
        }
        const stripRect = strip.getBoundingClientRect();
        const headerSiblings = Array.from(btn.children).filter(el => el !== strip && el !== chevron);
        const headerNodes = [];
        for (const el of headerSiblings) {
            headerNodes.push(el);
            for (const desc of el.querySelectorAll('span')) {
                headerNodes.push(desc);
            }
        }
        const overlapsHeader = headerNodes.some(el => {
            const r = el.getBoundingClientRect();
            return r.width > 0 && r.height > 0 && rectsOverlap(r, stripRect);
        });
        const imgs = Array.from(strip.querySelectorAll('img')).map(img => {
            const r = img.getBoundingClientRect();
            const holder = img.parentElement;
            return {
                src: img.getAttribute('src') || '',
                alt: img.alt,
                title: holder ? (holder.getAttribute('title') || '') : '',
                decoded: img.complete && img.naturalWidth > 0 && img.naturalHeight > 0,
                width: r.width,
                height: r.height,
                insideButton: r.left >= btnRect.left - 0.5
                    && r.top >= btnRect.top - 0.5
                    && r.right <= btnRect.right + 0.5
                    && r.bottom <= btnRect.bottom + 0.5,
            };
        });
        const badgeTexts = Array.from(strip.children)
            .filter(el => !el.querySelector('img'))
            .map(el => (el.textContent || '').trim())
            .filter(Boolean);
        const nestedInteractive = strip.querySelectorAll('button, a').length;
        return {
            text,
            ariaExpanded: btn.getAttribute('aria-expanded'),
            height: btnRect.height,
            width: btnRect.width,
            hasStrip: true,
            strip: {
                ariaHidden: strip.getAttribute('aria-hidden'),
                stripInsideButton: stripRect.left >= btnRect.left - 0.5
                    && stripRect.top >= btnRect.top - 0.5
                    && stripRect.right <= btnRect.right + 0.5
                    && stripRect.bottom <= btnRect.bottom + 0.5,
                chevronGapPx: chevronRect ? (chevronRect.left - stripRect.right) : null,
                overlapsHeader,
                insideMain: Boolean(mainRect && btnRect.left >= mainRect.left - 1 && btnRect.right <= mainRect.right + 1),
                badgeTexts,
                nestedInteractive,
                imgs,
            },
        };
    });
    const viewportOverflowPx = document.documentElement.scrollWidth - window.innerWidth;
    return { rows, viewportOverflowPx };
})()"#;

async fn wait_for_collapsed_chain_thumbnails_decoded(
    ctx: &mut SceneRunContext<'_>,
) -> HarnessResult<()> {
    ctx.page
        .wait_for_condition(
            "collapsed chain thumbnail images decoded and broken image promoted",
            r#"(() => {
                const imgs = Array.from(document.querySelectorAll('[data-chain-image-thumbs="true"] img'));
                for (const img of imgs) {
                    if (img.loading === 'lazy') {
                        img.loading = 'eager';
                    }
                }
                const hasBroken = imgs.some(img => (img.getAttribute('src') || '').includes('shots/broken/missing.png'));
                const hasPromoted = imgs.some(img => (img.getAttribute('src') || '').includes('shots/promo/promoted.png'));
                return imgs.length === 9
                    && !hasBroken
                    && hasPromoted
                    && imgs.every(img => img.complete && img.naturalWidth > 0 && img.naturalHeight > 0);
            })()"#,
            Duration::from_secs(15),
        )
        .await?;
    ctx.page.verify_visible_images_decoded().await
}

fn thumb_rows_decoded_capped_and_promoted(
    thumb_rows: &[&SpineRowMetric],
    standalone_img: Option<&SpineRowMetric>,
    one_line_with_thumbs: Option<&SpineRowMetric>,
    two_line_with_thumbs: Option<&SpineRowMetric>,
    broken_promotion_row: Option<&SpineRowMetric>,
) -> bool {
    let standalone_ok = standalone_img
        .and_then(|r| r.strip.as_ref())
        .is_some_and(|s| {
            s.imgs.len() == 1
                && s.all_decoded()
                && s.badge_texts.is_empty()
                && s.imgs
                    .first()
                    .is_some_and(|img| img.title == "standalone-preview.png")
        });
    let one_line_ok = one_line_with_thumbs
        .and_then(|r| r.strip.as_ref())
        .is_some_and(|s| s.imgs.len() == 2 && s.all_decoded() && s.badge_texts.is_empty());
    let two_line_ok = two_line_with_thumbs
        .and_then(|r| r.strip.as_ref())
        .is_some_and(|s| {
            s.imgs.len() == 3
                && s.all_decoded()
                && s.badge_texts.len() == 1
                && s.badge_texts[0] == "+1"
        });
    let promotion_ok = broken_promotion_row
        .and_then(|r| r.strip.as_ref())
        .is_some_and(|s| {
            let titles: Vec<&str> = s.imgs.iter().map(|img| img.title.as_str()).collect();
            s.imgs.len() == 3
                && s.all_decoded()
                && s.badge_texts.is_empty()
                && !s
                    .imgs
                    .iter()
                    .any(|img| img.src.contains(BROKEN_SHOT_REL_PATH))
                && s.imgs
                    .iter()
                    .any(|img| img.src.contains("shots/promo/promoted.png"))
                && titles == ["dark/card.png", "light/card.png", "promoted.png"]
        });

    thumb_rows.len() == 4 && standalone_ok && one_line_ok && two_line_ok && promotion_ok
}

fn thumb_rows_geometry_and_a11y_ok(
    thumb_rows: &[&SpineRowMetric],
    viewport_overflow_px: f64,
) -> bool {
    !thumb_rows.is_empty()
        && viewport_overflow_px <= 1.0
        && thumb_rows.iter().all(|row| {
            row.strip.as_ref().is_some_and(|strip| {
                strip.aria_hidden.as_deref() == Some("true")
                    && strip.imgs.iter().all(|img| img.alt.is_empty())
                    && strip.all_imgs_inside_button()
                    && strip.strip_inside_button
                    && strip
                        .chevron_gap_px
                        .is_some_and(|gap| (0.0..=16.0).contains(&gap))
                    && !strip.overlaps_header
                    && strip.inside_main
                    && strip.nested_interactive == 0
            })
        })
}

fn record_height_parity_checks(
    ctx: &mut SceneRunContext<'_>,
    one_line_no_img: Option<&SpineRowMetric>,
    standalone_img: Option<&SpineRowMetric>,
    one_line_with_thumbs: Option<&SpineRowMetric>,
    two_line_no_img: Option<&SpineRowMetric>,
    two_line_with_thumbs: Option<&SpineRowMetric>,
) {
    let one_line_height_ok = match (one_line_no_img, standalone_img, one_line_with_thumbs) {
        (Some(base), Some(standalone), Some(chain)) => {
            standalone.height <= 35.0
                && (standalone.height - base.height).abs() <= 1.0
                && chain.height <= 35.0
                && (chain.height - base.height).abs() <= 1.0
        }
        _ => false,
    };

    let two_line_height_ok = match (one_line_no_img, two_line_no_img, two_line_with_thumbs) {
        (Some(one_line_base), Some(two_line_base), Some(two_line_thumbs)) => {
            two_line_base.height > one_line_base.height
                && (two_line_thumbs.height - two_line_base.height).abs() <= 1.0
        }
        _ => false,
    };

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Standalone and 1-line collapsed rows with image thumbnails add 0px height (<= 35px, within 1px of 1-line no-image baseline)",
        ),
        passed: one_line_height_ok,
        actual: json!({
            "oneLineNoImageHeightPx": one_line_no_img.map(|r| r.height),
            "standaloneImgHeightPx": standalone_img.map(|r| r.height),
            "oneLineWithThumbsHeightPx": one_line_with_thumbs.map(|r| r.height)
        }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "2-line collapsed chain with 4 images adds 0px height (within 1px of 2-line no-image baseline)",
        ),
        passed: two_line_height_ok,
        actual: json!({
            "twoLineNoImageHeightPx": two_line_no_img.map(|r| r.height),
            "twoLineWithThumbsHeightPx": two_line_with_thumbs.map(|r| r.height)
        }),
        diagnostic: false,
    });
}

async fn check_collapsed_chain_thumbnails(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    wait_for_collapsed_chain_thumbnails_decoded(ctx).await?;

    let raw = ctx.page.eval_json(CHAIN_THUMBS_METRICS_JS).await?;
    let metrics: ChainThumbsMetricsPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode chain thumbs metrics payload", err))?;

    let thumb_rows: Vec<&SpineRowMetric> = metrics.rows.iter().filter(|r| r.has_strip).collect();
    let one_line_no_img = metrics
        .rows
        .iter()
        .find(|r| !r.has_strip && r.text.contains("style.css"));
    let standalone_img = thumb_rows
        .iter()
        .copied()
        .find(|r| r.text.contains("standalone-preview.png"));
    let one_line_with_thumbs = thumb_rows
        .iter()
        .copied()
        .find(|r| r.text.contains("Explored 2 files"));
    let two_line_no_img = metrics
        .rows
        .iter()
        .find(|r| !r.has_strip && r.text.contains("settings-header-dark-spec.css"));
    let two_line_with_thumbs = thumb_rows
        .iter()
        .copied()
        .find(|r| r.text.contains("settings-header-dark-capture.png"));
    let broken_promotion_row = thumb_rows
        .iter()
        .copied()
        .find(|r| r.text.contains("missing.png"));

    let all_decoded_capped_and_promoted = thumb_rows_decoded_capped_and_promoted(
        &thumb_rows,
        standalone_img,
        one_line_with_thumbs,
        two_line_with_thumbs,
        broken_promotion_row,
    );
    let geometry_ok = thumb_rows_geometry_and_a11y_ok(&thumb_rows, metrics.viewport_overflow_px);

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Collapsed image rows render decoded thumbnails (standalone, 1-line deduped, 2-line capped at 3 + '+1', broken-image promotion with disambiguated tooltips)",
        ),
        passed: all_decoded_capped_and_promoted,
        actual: json!({
            "thumbRowCount": thumb_rows.len(),
            "standaloneImg": standalone_img,
            "oneLineWithThumbs": one_line_with_thumbs,
            "twoLineWithThumbs": two_line_with_thumbs,
            "brokenPromotionRow": broken_promotion_row
        }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Collapsed thumbnail strips are decorative (aria-hidden=\"true\", alt=\"\"), right-adjacent to chevron (0..=16px gap), non-overlapping with header text/chips, strictly inside parent button, non-interactive, and without viewport overflow",
        ),
        passed: geometry_ok,
        actual: json!({
            "viewportOverflowPx": metrics.viewport_overflow_px,
            "thumbRows": thumb_rows
        }),
        diagnostic: false,
    });
    record_height_parity_checks(
        ctx,
        one_line_no_img,
        standalone_img,
        one_line_with_thumbs,
        two_line_no_img,
        two_line_with_thumbs,
    );
    Ok(())
}

async fn check_expand_removes_chain_thumbnails(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    ctx.page
        .click_by_selector_and_text(r#"main button[aria-expanded="false"]"#, "Explored 2 files")
        .await?;

    ctx.page
        .wait_for_condition(
            "clicked image chain expanded, hid its header strip, and decoded inline step thumbnails",
            r#"(() => {
                const buttons = Array.from(document.querySelectorAll('main button[aria-expanded]'));
                const target = buttons.find(btn => (btn.textContent || '').includes('Explored 2 files'));
                const stepImgs = Array.from(document.querySelectorAll('[data-step-image-thumb="true"] img'));
                return Boolean(
                    target
                    && target.getAttribute('aria-expanded') === 'true'
                    && !target.querySelector('[data-chain-image-thumbs="true"]')
                    && stepImgs.length >= 2
                    && stepImgs.every(img => img.complete && img.naturalWidth > 0)
                );
            })()"#,
            Duration::from_secs(10),
        )
        .await?;

    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const buttons = Array.from(document.querySelectorAll('main button[aria-expanded]'));
                const target = buttons.find(btn => (btn.textContent || '').includes('Explored 2 files'));
                const stepThumbs = Array.from(document.querySelectorAll('[data-step-image-thumb="true"]'));
                const stepImgs = Array.from(document.querySelectorAll('[data-step-image-thumb="true"] img'));
                return {
                    ariaExpanded: target ? target.getAttribute('aria-expanded') : null,
                    targetStripCount: target ? target.querySelectorAll('[data-chain-image-thumbs="true"]').length : 0,
                    remainingPageStrips: document.querySelectorAll('[data-chain-image-thumbs="true"]').length,
                    stepThumbCount: stepThumbs.length,
                    stepThumbsDecoded: stepImgs.filter(img => img.complete && img.naturalWidth > 0).length,
                };
            })()"#,
        )
        .await?;

    let state: ExpandChainStatePayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode expand chain state payload", err))?;

    let passed = state.aria_expanded.as_deref() == Some("true")
        && state.target_strip_count == 0
        && state.remaining_page_strips == 3;
    let step_thumbs_ok = state.step_thumb_count == 3 && state.step_thumbs_decoded == 3;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Expanding a collapsed image chain removes [data-chain-image-thumbs=\"true\"] from that row",
        ),
        passed,
        actual: json!(state),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Expanded image chain single-line step rows render decoded inline [data-step-image-thumb=\"true\"] thumbnails",
        ),
        passed: step_thumbs_ok,
        actual: json!(state),
        diagnostic: false,
    });

    check_expand_single_step_hides_inline_thumb(ctx).await
}

async fn check_expand_single_step_hides_inline_thumb(
    ctx: &mut SceneRunContext<'_>,
) -> HarnessResult<()> {
    ctx.page
        .click_by_selector_and_text(r#"main button[aria-expanded="false"]"#, "shots/b.png")
        .await?;

    ctx.page
        .wait_for_condition(
            "clicked single step expanded and hid its inline thumbnail while keeping sibling step thumbnails",
            r#"(() => {
                const buttons = Array.from(document.querySelectorAll('main button[aria-expanded]'));
                const step = buttons.find(btn => (btn.textContent || '').includes('shots/b.png'));
                return Boolean(
                    step
                    && step.getAttribute('aria-expanded') === 'true'
                    && !step.querySelector('[data-step-image-thumb="true"]')
                );
            })()"#,
            Duration::from_secs(10),
        )
        .await?;

    let raw_step = ctx
        .page
        .eval_json(
            r#"(() => {
                const buttons = Array.from(document.querySelectorAll('main button[aria-expanded]'));
                const step = buttons.find(btn => (btn.textContent || '').includes('shots/b.png'));
                return {
                    clickedStepExpanded: step ? step.getAttribute('aria-expanded') : null,
                    clickedStepThumbCount: step ? step.querySelectorAll('[data-step-image-thumb="true"]').length : 0,
                    remainingStepThumbs: document.querySelectorAll('[data-step-image-thumb="true"]').length,
                };
            })()"#,
        )
        .await?;
    let step_state: ExpandStepStatePayload = serde_json::from_value(raw_step)
        .map_err(|err| HarnessError::json("decode expand step state payload", err))?;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Expanding a single image step hides its inline [data-step-image-thumb=\"true\"] while keeping sibling step thumbnails",
        ),
        passed: step_state.clicked_step_expanded.as_deref() == Some("true")
            && step_state.clicked_step_thumb_count == 0
            && step_state.remaining_step_thumbs == 2,
        actual: json!(step_state),
        diagnostic: false,
    });
    Ok(())
}

async fn check_stage_utility_bar_layout(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const bar = document.querySelector('[data-stage-utility-bar="true"]');
                if (!bar) {
                    return {
                        barFound: false,
                        viewportWidth: window.innerWidth,
                        buttonCount: 0,
                        overlapPairs: [],
                        outOfBoundsLabels: [],
                        openChatsWidth: null,
                        buttons: [],
                    };
                }
                const visible = Array.from(bar.querySelectorAll('button'))
                    .map(btn => {
                        const r = btn.getBoundingClientRect();
                        const label = btn.getAttribute('aria-label') || (btn.textContent || '').trim();
                        return {
                            label,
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
                        const overlaps =
                            a.right > b.left + 0.5
                            && a.left < b.right - 0.5
                            && a.bottom > b.top + 0.5
                            && a.top < b.bottom - 0.5;
                        if (overlaps) {
                            overlapPairs.push([a.label, b.label]);
                        }
                    }
                }
                const outOfBoundsLabels = visible
                    .filter(b => b.left < -0.5 || b.right > window.innerWidth + 0.5)
                    .map(b => b.label);
                const openChats = visible.find(b => b.label === 'Open chats');
                return {
                    barFound: true,
                    viewportWidth: window.innerWidth,
                    buttonCount: visible.length,
                    overlapPairs,
                    outOfBoundsLabels,
                    openChatsWidth: openChats ? openChats.width : null,
                    buttons: visible,
                };
            })()"#,
        )
        .await?;

    let geom: StageBarGeometryPayload = serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode stage utility bar geometry payload", err))?;

    let open_chats_ok = if ctx.variant.width < 768 {
        geom.open_chats_width.is_some_and(|w| w >= 120.0)
    } else {
        true
    };
    let passed = geom.bar_found
        && geom.button_count >= 3
        && geom.overlap_pairs.is_empty()
        && geom.out_of_bounds_labels.is_empty()
        && open_chats_ok;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Stage utility bar buttons never overlap, stay within viewport, and keep mobile Open chats >= 120px wide",
        ),
        passed,
        actual: json!(geom),
        diagnostic: false,
    });
    Ok(())
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        ctx.page
            .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/sessions/chat/102")))
            .await?;

        ctx.page
            .wait_for_condition(
                "imported session banner, collapsed spine, assistant reply, and composer controls mounted",
                r#"(() => {
                    const banner = document.querySelector('.imported-banner, main .bs-rim-left[data-tone="info"]');
                    const modelBtn = document.querySelector('button[aria-label="Select model: Gemini Neon"]');
                    const effortBtn = document.querySelector('button[aria-label="Reasoning effort: High"]');
                    const composerShell = document.querySelector('div:has(> textarea[data-manager-composer-input="true"])');
                    const spineButtons = document.querySelectorAll('main button[aria-expanded="false"]');
                    const thumbStrips = document.querySelectorAll('[data-chain-image-thumbs="true"]');
                    const text = (document.body && document.body.textContent) || '';
                    return Boolean(
                        banner
                        && modelBtn
                        && effortBtn
                        && composerShell
                        && spineButtons.length >= 7
                        && thumbStrips.length === 4
                        && text.includes('clips dropdown menus rendered inside settings rows')
                        && text.includes('Promoted the next available capture after skipping the missing image')
                    );
                })()"#,
                Duration::from_secs(15),
            )
            .await?;

        check_imported_controls_and_spine(ctx).await?;
        check_stage_utility_bar_layout(ctx).await?;
        check_collapsed_chain_thumbnails(ctx).await?;
        ctx.check(
            check_no_horizontal_clipping(
                ctx.page,
                "Imported banner has no horizontal clipping",
                ".imported-banner, main .bs-rim-left[data-tone=\"info\"]",
            )
            .await?,
        );
        let main_box = box_of(ctx.page, "main").await?;
        let model_box = box_of(
            ctx.page,
            r#"button[aria-label="Select model: Gemini Neon"]"#,
        )
        .await?;
        ctx.check(check_inside(
            "Composer model button lies inside main viewport container",
            model_box,
            main_box,
            2.0,
        ));

        ctx.capture("full-thread", None).await?;

        ctx.capture(
            "composer-bar",
            Some(r#"div:has(> textarea[data-manager-composer-input="true"])"#),
        )
        .await?;

        check_expand_removes_chain_thumbnails(ctx).await?;
        ctx.capture("chain-expanded", None).await?;
        Ok(())
    })
}
