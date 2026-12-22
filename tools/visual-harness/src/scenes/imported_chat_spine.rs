// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    AgentSessionStatusWire, HeadlessSessionSummary, HostCommandSnapshotRecord,
    ImportedSessionOriginDto, ManagerBlockDto, ManagerBlockPayloadDto, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerRole, ManagerToolKind,
    ManagerToolPresentationDto, ReasoningEffortLevel, TerminalSessionImportModeWire,
};
use serde_json::{Value, json};

use crate::error::{HarnessError, HarnessResult};
use crate::measure::{box_of, check_inside, check_no_horizontal_clipping};
use crate::receipt::{FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, base_shell_fixtures, default_catalog, harness_id, project_stage_fixtures,
    standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "imported-chat-spine",
    purpose: "Verify an imported Antigravity session displays its imported banner, normalized Gemini Neon + High effort composer controls, and collapsed thinking/tool spine without overflow.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/imported_chat_spine.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

fn imported_spine_blocks() -> Vec<ManagerBlockDto> {
    vec![
        ManagerBlockDto {
            id: 1,
            created_at: FIXED_CLOCK_START_MS - 120_000,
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
            created_at: FIXED_CLOCK_START_MS - 115_000,
            payload: ManagerBlockPayloadDto::Thinking {
                content: String::from(
                    "Inspecting crates/web/style.css for .bs-rim-row overflow and isolate declarations.",
                ),
            },
        },
        ManagerBlockDto {
            id: 3,
            created_at: FIXED_CLOCK_START_MS - 110_000,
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
            created_at: FIXED_CLOCK_START_MS - 108_000,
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
            created_at: FIXED_CLOCK_START_MS - 100_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: String::from(
                    "Found `.bs-rim-row` applying `overflow-hidden` and `isolate`, which clips dropdown menus rendered inside settings rows.",
                ),
                queued_from: None,
            },
        },
    ]
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let agy = harness_id("agy")?;
    let headless = vec![HeadlessSessionSummary {
        conversation_id: 102,
        project_id: String::from(PROJECT_ID),
        title: Some(String::from("Imported Antigravity refactor")),
        harness: Some(agy.clone()),
        worktree_branch: None,
        status: AgentSessionStatusWire::Idle,
        uptime_secs: None,
        updated_at: FIXED_CLOCK_START_MS - 30_000,
    }];

    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &headless)?;
    fixtures.extend(project_stage_fixtures(PROJECT_ID)?);
    fixtures.push(ResponseFixture::get_json(
        "imported.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &default_catalog()?,
    )?);

    let conv = ManagerConversationDto {
        id: 102,
        project_id: String::from(PROJECT_ID),
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: 5,
        created_at: FIXED_CLOCK_START_MS - 180_000,
        board_notifications_enabled: false,
        title: Some(String::from("Imported Antigravity refactor")),
        preview: String::from("Found .bs-rim-row applying overflow-hidden"),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 100_000),
        is_running: false,
        worktree_id: None,
        worktree_branch: None,
        imported_origin: Some(ImportedSessionOriginDto {
            harness: agy.clone(),
            harness_label: String::from("Antigravity"),
            source_session_id: String::from("55d8054a-conv"),
            mode: TerminalSessionImportModeWire::Resume,
            history_truncated: false,
            imported_turn_count: 2,
        }),
    };

    let response = ManagerConversationResponse {
        conversations: vec![conv.clone()],
        active_conversation: Some(conv),
        blocks: imported_spine_blocks(),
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
        owning_vm: None,
        available_commands: Vec::new(),
    };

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
    let controls = ctx
        .page
        .eval_json(
            r#"(() => {
                const banner = document.querySelector('.imported-banner');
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

    let banner_ok = controls
        .get("bannerText")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("Antigravity"));
    let model_ok = controls
        .get("modelText")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("Gemini Neon"));
    let effort_ok = controls
        .get("effortText")
        .and_then(Value::as_str)
        .is_some_and(|t| t.contains("High"));

    let spine_buttons = controls
        .get("spineButtons")
        .and_then(Value::as_array)
        .ok_or_else(|| HarnessError::assertion("imported-chat-spine missing spineButtons"))?;
    let raw_tool_result_visible = controls
        .get("rawToolResultVisible")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            HarnessError::assertion("imported-chat-spine missing rawToolResultVisible")
        })?;
    let all_collapsed = !spine_buttons.is_empty()
        && spine_buttons
            .iter()
            .all(|b| b.get("ariaExpanded").and_then(Value::as_str) == Some("false"));
    let has_spine_summary = spine_buttons.iter().any(|b| {
        b.get("text").and_then(Value::as_str).is_some_and(|t| {
            t.contains("Thought")
                || t.contains("Read")
                || t.contains("style.css")
                || t.contains("Inspecting")
        })
    });

    ctx.check(MeasurementRecord {
        predicate: String::from("Imported banner displays Antigravity origin"),
        passed: banner_ok,
        actual: json!({ "bannerText": controls.get("bannerText") }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Composer renders normalized model label 'Gemini Neon' and effort 'High'",
        ),
        passed: model_ok && effort_ok,
        actual: json!({
            "modelText": controls.get("modelText"),
            "effortText": controls.get("effortText")
        }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Thinking/tool spine renders collapsed (aria-expanded=\"false\") with summary text and hides raw tool output",
        ),
        passed: all_collapsed && has_spine_summary && !raw_tool_result_visible,
        actual: json!({
            "spineButtons": spine_buttons,
            "rawToolResultVisible": raw_tool_result_visible
        }),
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
                    const banner = document.querySelector('.imported-banner');
                    const modelBtn = document.querySelector('button[aria-label="Select model: Gemini Neon"]');
                    const effortBtn = document.querySelector('button[aria-label="Reasoning effort: High"]');
                    const composerShell = document.querySelector('div:has(> textarea[data-manager-composer-input="true"])');
                    const spineButtons = document.querySelectorAll('main button[aria-expanded="false"]');
                    const text = (document.body && document.body.textContent) || '';
                    return Boolean(
                        banner
                        && modelBtn
                        && effortBtn
                        && composerShell
                        && spineButtons.length >= 1
                        && text.includes('clips dropdown menus rendered inside settings rows')
                    );
                })()"#,
                Duration::from_secs(15),
            )
            .await?;

        check_imported_controls_and_spine(ctx).await?;
        ctx.check(
            check_no_horizontal_clipping(
                ctx.page,
                "Imported banner has no horizontal clipping",
                ".imported-banner",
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

        ctx.capture("thread-settled", None).await?;

        ctx.capture(
            "composer-bar",
            Some(r#"div:has(> textarea[data-manager-composer-input="true"])"#),
        )
        .await?;
        Ok(())
    })
}
