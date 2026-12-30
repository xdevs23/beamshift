// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    ChangeTopic, GetServerDraftResponse, HostCommandSnapshotRecord, ManagerBlockDto,
    ManagerBlockPayloadDto, ManagerBlocksPageResponse, ManagerBlocksTailResponse,
    ManagerConversationDto, ManagerConversationResponse, ManagerConversationSettingsDto,
    ManagerHistoryWindowDto, ManagerRole, ManagerStreamKind, ManagerStreamingTailDto,
    ManagerTailDeltaDto, ManagerToolKind, ManagerToolPresentationDto, ReasoningEffortLevel,
    ScheduleListResponse, SendManagerMessageResponse, ServerMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{HarnessError, HarnessResult};
use crate::receipt::{FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, base_shell_fixtures, default_catalog, harness_id, project_stage_fixtures,
    standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "chat-scroll-autoload",
    purpose: "Verify chat threads start anchored at the bottom, resist rapid-switch sessionStorage debounce bleed, autoload older pages with <=1.5px viewport jump including at-ceiling loader unmount, return cleanly via Latest, auto-page deep scroll restore across reload, keep visible text still while a response streams below it, follow new content only while resting at the very end, leave a finger scroll near the copy icon alone, and reveal a sent message and follow its response.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/chat_scroll_autoload.rs",
        "tools/visual-harness/src/scenes/shell.rs",
        "crates/web/src/scroll_restore.rs",
        "crates/web/src/manager.rs",
        "crates/web/src/manager/prefetch.rs",
        "crates/web/src/manager/spine.rs",
        "crates/web/src/manager/thread_drag.rs",
        "crates/web/src/manager/thread_scroll.rs",
        "crates/web/src/manager/subagents/drawer.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

const CONV_A_ID: i64 = 201;
const CONV_B_ID: i64 = 202;
const CONV_A_FIRST_BLOCK_ID: i64 = 1001;
const CONV_B_FIRST_BLOCK_ID: i64 = 2001;
const CONV_A_TITLE: &str = "Conversation Alpha";
const CONV_B_TITLE: &str = "Conversation Beta";
const CONV_A_NEWEST_MARKER: &str = "Alpha Turn 30";
const CONV_B_NEWEST_MARKER: &str = "Beta Turn 30";
const CONV_B_PAGE2_MARKER: &str = "Beta Turn 20";
const CONV_B_PAGE2_OLDEST_MARKER: &str = "Beta Turn 11";
const CONV_B_OLDEST_MARKER: &str = "Beta Turn 1";
const CONV_B_SCROLL_KEY: &str = "chat:manager:proj-1:202";
const JUMP_TOLERANCE_PX: f64 = 1.5;
const STREAM_SHIFT_TOLERANCE_PX: f64 = 0.01;
const STREAM_CHUNKS: usize = 8;
const PINNED_TOLERANCE_PX: f64 = 1.0;
const COPY_ICON_DISTANCE_PX: f64 = 40.0;
const FIRST_REPLY_MARKER: &str = "First streamed reply";
const SECOND_REPLY_MARKER: &str = "Second streamed reply";
const THIRD_REPLY_MARKER: &str = "Third streamed reply";
const FOURTH_REPLY_MARKER: &str = "Fourth streamed reply";
const SENT_MESSAGE: &str = "Sent while scrolled up";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScrollContainerMetrics {
    found: bool,
    scroll_top: f64,
    scroll_height: f64,
    client_height: f64,
    max_scroll: f64,
    distance_from_bottom: f64,
    remaining_to_top: f64,
    center_x: f64,
    center_y: f64,
    latest_button_visible: bool,
    loader_slot_present: bool,
    overflow_anchor: String,
    session_storage_raw: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AnchorMetric {
    found: bool,
    marker: String,
    rect_top: f64,
    rect_bottom: f64,
    container_top: f64,
    container_bottom: f64,
    visible_in_container: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
struct TextPosition {
    top: f64,
    visible: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct StoredScrollEntry {
    key: String,
    offset: i32,
}

#[derive(Debug, Clone, Deserialize)]
struct StoredScrollState {
    entries: Vec<StoredScrollEntry>,
}

struct PaginatedThreadData {
    page1: Vec<ManagerBlockDto>,
    page2: Vec<ManagerBlockDto>,
    page3: Vec<ManagerBlockDto>,
    page1_oldest_id: i64,
    page1_newest_id: i64,
    page2_oldest_id: i64,
    page3_oldest_id: i64,
}

fn push_turn_blocks(
    blocks: &mut Vec<ManagerBlockDto>,
    next_id: &mut i64,
    prefix: &str,
    turn_num: usize,
    base_ts: i64,
) {
    let user_id = *next_id;
    *next_id += 1;
    let marker = format!("{prefix} Turn {turn_num}");
    blocks.push(ManagerBlockDto {
        id: user_id,
        created_at: base_ts,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: format!(
                "{marker} — verify bottom anchoring, scroll stability, and top-down geometry across page boundaries for turn {turn_num}."
            ),
            queued_from: None,
        },
    });

    if turn_num.is_multiple_of(2) {
        let think_id = *next_id;
        *next_id += 1;
        let call_id_num = *next_id;
        *next_id += 1;
        let result_id = *next_id;
        *next_id += 1;
        let call_token = format!("call-{prefix}-{turn_num}");
        blocks.push(ManagerBlockDto {
            id: think_id,
            created_at: base_ts + 1_000,
            payload: ManagerBlockPayloadDto::Thinking {
                content: format!(
                    "Checking top-down scroll metrics and prepend height deltas for {marker}."
                ),
            },
        });
        blocks.push(ManagerBlockDto {
            id: call_id_num,
            created_at: base_ts + 2_000,
            payload: ManagerBlockPayloadDto::ToolCall {
                call_id: call_token.clone(),
                name: String::from("read_file"),
                input: format!(
                    r#"{{"path":"crates/web/src/scroll_restore.rs","turn":{turn_num}}}"#
                ),
                interactive: false,
                presentation: ManagerToolPresentationDto {
                    kind: ManagerToolKind::FileRead,
                    label: format!("Read crates/web/src/scroll_restore.rs (turn {turn_num})"),
                    summary: format!("turn {turn_num} audit"),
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
            id: result_id,
            created_at: base_ts + 2_500,
            payload: ManagerBlockPayloadDto::ToolResult {
                call_id: call_token,
                source_block_id: call_id_num,
                content: format!("Verified scroll restore invariants for {marker}."),
                render_version: 1,
                task_id: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        });
    }

    let assistant_id = *next_id;
    *next_id += 1;
    let body = if turn_num.is_multiple_of(3) {
        format!(
            "Completed analysis for {marker}.\n\n```rust\nfn verify_turn_{turn_num}(scroll_top: i32, scroll_height: i32) -> i32 {{\n    let clamped = scroll_height.saturating_sub(scroll_top);\n    clamped.max(0)\n}}\n```\n\nThe top-down container adds the height of earlier blocks to its scroll offset whenever they mount above the viewport."
        )
    } else {
        format!(
            "Completed analysis for {marker}. Keeping overflow-anchor disabled on the top-down scroller avoids Chromium double-adjustment when earlier turns prepend above the viewport, while preserving bottom-anchored startup across conversation switches and reloads."
        )
    };
    blocks.push(ManagerBlockDto {
        id: assistant_id,
        created_at: base_ts + 4_000,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::Assistant,
            content: body,
            queued_from: None,
        },
    });
}

fn build_paginated_thread(prefix: &str, start_block_id: i64) -> HarnessResult<PaginatedThreadData> {
    let mut next_id = start_block_id;
    let mut page3 = Vec::new();
    for turn in 1..=10 {
        let ts = FIXED_CLOCK_START_MS - (32 - i64::try_from(turn).unwrap_or(0)) * 60_000;
        push_turn_blocks(&mut page3, &mut next_id, prefix, turn, ts);
    }
    let mut page2 = Vec::new();
    for turn in 11..=20 {
        let ts = FIXED_CLOCK_START_MS - (32 - i64::try_from(turn).unwrap_or(0)) * 60_000;
        push_turn_blocks(&mut page2, &mut next_id, prefix, turn, ts);
    }
    let mut page1 = Vec::new();
    for turn in 21..=30 {
        let ts = FIXED_CLOCK_START_MS - (32 - i64::try_from(turn).unwrap_or(0)) * 60_000;
        push_turn_blocks(&mut page1, &mut next_id, prefix, turn, ts);
    }

    let page3_oldest_id = page3
        .first()
        .ok_or_else(|| HarnessError::fixture("page3 must not be empty"))?
        .id;
    let page2_oldest_id = page2
        .first()
        .ok_or_else(|| HarnessError::fixture("page2 must not be empty"))?
        .id;
    let page1_oldest_id = page1
        .first()
        .ok_or_else(|| HarnessError::fixture("page1 must not be empty"))?
        .id;
    let page1_newest_id = page1
        .last()
        .ok_or_else(|| HarnessError::fixture("page1 must not be empty"))?
        .id;

    Ok(PaginatedThreadData {
        page1,
        page2,
        page3,
        page1_oldest_id,
        page1_newest_id,
        page2_oldest_id,
        page3_oldest_id,
    })
}

fn make_conversation_dto(
    id: i64,
    title: &str,
    preview: &str,
    last_block_id: i64,
    last_activity_at: i64,
) -> ManagerConversationDto {
    ManagerConversationDto {
        id,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: last_block_id,
        created_at: FIXED_CLOCK_START_MS - 3_600_000,
        board_notifications_enabled: false,
        title: Some(title.to_owned()),
        preview: preview.to_owned(),
        last_activity_at: Some(last_activity_at),
        is_running: false,
        worktree_id: None,
        worktree_branch: None,
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: None,
    }
}

fn make_manager_response(
    conversations: &[ManagerConversationDto],
    active: &ManagerConversationDto,
    thread: &PaginatedThreadData,
    agy: &beamshift_contracts::HarnessId,
) -> ManagerConversationResponse {
    ManagerConversationResponse {
        conversations: conversations.to_vec(),
        active_conversation: Some(active.clone()),
        blocks: thread.page1.clone(),
        history: ManagerHistoryWindowDto {
            has_more_before: true,
            oldest_loaded_block_id: Some(thread.page1_oldest_id),
            newest_loaded_block_id: Some(thread.page1_newest_id),
        },
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("gemini-neon"),
            reasoning_effort: ReasoningEffortLevel::Medium,
        }),
        latest_project_settings: None,
        is_running: false,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: None,
        available_commands: Vec::new(),
    }
}

fn make_empty_tail_response(
    conversations: &[ManagerConversationDto],
    active: &ManagerConversationDto,
    agy: &beamshift_contracts::HarnessId,
) -> ManagerBlocksTailResponse {
    ManagerBlocksTailResponse {
        conversation_id: active.id,
        delta: ManagerTailDeltaDto::default(),
        conversations: conversations.to_vec(),
        active_conversation: Some(active.clone()),
        streaming_tails: Vec::new(),
        queued_messages: Vec::new(),
        queued_parked_by_stop: false,
        settings: Some(ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("gemini-neon"),
            reasoning_effort: ReasoningEffortLevel::Medium,
        }),
        latest_project_settings: None,
        is_running: false,
        has_background_work: false,
        run_status: None,
        subagents: Vec::new(),
        recovery: None,
        owning_vm: None,
        available_commands: Vec::new(),
    }
}

fn append_conv_b_page_fixtures(
    fixtures: &mut Vec<ResponseFixture>,
    thread_b: PaginatedThreadData,
) -> HarnessResult<()> {
    let conv_b_page2 = ManagerBlocksPageResponse {
        conversation_id: CONV_B_ID,
        blocks: thread_b.page2,
        has_more_before: true,
        oldest_loaded_block_id: Some(thread_b.page2_oldest_id),
    };
    let conv_b_page3 = ManagerBlocksPageResponse {
        conversation_id: CONV_B_ID,
        blocks: thread_b.page3,
        has_more_before: false,
        oldest_loaded_block_id: Some(thread_b.page3_oldest_id),
    };
    let page1_oldest_str = thread_b.page1_oldest_id.to_string();
    let page2_oldest_str = thread_b.page2_oldest_id.to_string();

    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_b_page2",
            format!("/api/projects/{PROJECT_ID}/manager/conversations/{CONV_B_ID}/blocks"),
            FixturePolicy::Repeat,
            &conv_b_page2,
        )?
        .with_query(&[("before_block_id", &page1_oldest_str), ("limit", "120")])
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_b_page3",
            format!("/api/projects/{PROJECT_ID}/manager/conversations/{CONV_B_ID}/blocks"),
            FixturePolicy::Repeat,
            &conv_b_page3,
        )?
        .with_query(&[("before_block_id", &page2_oldest_str), ("limit", "120")])
        .with_optional(),
    );
    Ok(())
}

fn scroll_conversations(
    thread_a: &PaginatedThreadData,
    thread_b: &PaginatedThreadData,
) -> (ManagerConversationDto, ManagerConversationDto) {
    let conv_a = make_conversation_dto(
        CONV_A_ID,
        CONV_A_TITLE,
        "Completed analysis for Alpha Turn 30.",
        thread_a.page1_newest_id,
        FIXED_CLOCK_START_MS - 30_000,
    );
    let conv_b = make_conversation_dto(
        CONV_B_ID,
        CONV_B_TITLE,
        "Completed analysis for Beta Turn 30.",
        thread_b.page1_newest_id,
        FIXED_CLOCK_START_MS - 120_000,
    );
    (conv_a, conv_b)
}

fn append_manager_scroll_fixtures(
    fixtures: &mut Vec<ResponseFixture>,
    agy: &beamshift_contracts::HarnessId,
) -> HarnessResult<()> {
    let thread_a = build_paginated_thread("Alpha", CONV_A_FIRST_BLOCK_ID)?;
    let thread_b = build_paginated_thread("Beta", CONV_B_FIRST_BLOCK_ID)?;
    let (conv_a, conv_b) = scroll_conversations(&thread_a, &thread_b);
    let all_convs = vec![conv_a.clone(), conv_b.clone()];

    let resp_a = make_manager_response(&all_convs, &conv_a, &thread_a, agy);
    let resp_b = make_manager_response(&all_convs, &conv_b, &thread_b, agy);
    let alpha_tail = make_empty_tail_response(&all_convs, &conv_a, agy);
    let beta_tail = make_empty_tail_response(&all_convs, &conv_b, agy);
    let alpha_after = thread_a.page1_newest_id.to_string();
    let beta_after = thread_b.page1_newest_id.to_string();

    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_a",
            format!("/api/projects/{PROJECT_ID}/manager"),
            FixturePolicy::Repeat,
            &resp_a,
        )?
        .with_query(&[("conversation_id", "201")]),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_b",
            format!("/api/projects/{PROJECT_ID}/manager"),
            FixturePolicy::Repeat,
            &resp_b,
        )?
        .with_query(&[("conversation_id", "202")])
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_default",
            format!("/api/projects/{PROJECT_ID}/manager"),
            FixturePolicy::Repeat,
            &resp_a,
        )?
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_a_tail",
            format!("/api/projects/{PROJECT_ID}/manager/conversations/{CONV_A_ID}/tail"),
            FixturePolicy::Repeat,
            &alpha_tail,
        )?
        .with_query(&[("after_block_id", &alpha_after)])
        .with_optional(),
    );
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.conv_b_tail",
            format!("/api/projects/{PROJECT_ID}/manager/conversations/{CONV_B_ID}/tail"),
            FixturePolicy::Repeat,
            &beta_tail,
        )?
        .with_query(&[("after_block_id", &beta_after)])
        .with_optional(),
    );

    append_conv_b_page_fixtures(fixtures, thread_b)
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let agy = harness_id("agy")?;
    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &[])?;
    fixtures.extend(project_stage_fixtures(PROJECT_ID)?);
    fixtures.push(ResponseFixture::get_json(
        "scroll.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &default_catalog()?,
    )?);
    fixtures.push(
        ResponseFixture::get_json(
            "scroll.schedules",
            format!("/api/projects/{PROJECT_ID}/schedules"),
            FixturePolicy::Repeat,
            &ScheduleListResponse::default(),
        )?
        .with_optional(),
    );

    let empty_draft = GetServerDraftResponse {
        draft: None,
        revision: None,
    };
    for target in ["201", "202", "new"] {
        fixtures.push(
            ResponseFixture::get_json(
                format!("scroll.draft_{target}"),
                format!("/api/projects/{PROJECT_ID}/drafts"),
                FixturePolicy::Repeat,
                &empty_draft,
            )?
            .with_query(&[("scope_kind", "manager_chat"), ("target_id", target)])
            .with_optional(),
        );
    }

    append_manager_scroll_fixtures(&mut fixtures, &agy)?;

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

async fn read_scroll_metrics(ctx: &SceneRunContext<'_>) -> HarnessResult<ScrollContainerMetrics> {
    let raw = ctx
        .page
        .eval_json(
            r#"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) {
                    return {
                        found: false,
                        scrollTop: 0,
                        scrollHeight: 0,
                        clientHeight: 0,
                        maxScroll: 0,
                        distanceFromBottom: 0,
                        remainingToTop: 0,
                        centerX: 0,
                        centerY: 0,
                        latestButtonVisible: false,
                        loaderSlotPresent: false,
                        overflowAnchor: '',
                        sessionStorageRaw: window.sessionStorage.getItem('beamshift:scroll-positions'),
                    };
                }
                const rect = scroller.getBoundingClientRect();
                const maxScroll = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
                const remainingToTop = Math.max(0, scroller.scrollTop);
                const latestBtn = document.querySelector('button[aria-label="Scroll to bottom"]');
                const loaderBtn = Array.from(scroller.querySelectorAll('button, [role="status"]')).some(el => {
                    const t = (el.textContent || '');
                    return t.includes('Load earlier messages') || t.includes('Loading earlier messages');
                });
                return {
                    found: true,
                    scrollTop: scroller.scrollTop,
                    scrollHeight: scroller.scrollHeight,
                    clientHeight: scroller.clientHeight,
                    maxScroll,
                    distanceFromBottom: maxScroll - scroller.scrollTop,
                    remainingToTop,
                    centerX: rect.left + rect.width / 2,
                    centerY: rect.top + rect.height / 2,
                    latestButtonVisible: Boolean(latestBtn),
                    loaderSlotPresent: loaderBtn,
                    overflowAnchor: getComputedStyle(scroller).overflowAnchor || '',
                    sessionStorageRaw: window.sessionStorage.getItem('beamshift:scroll-positions'),
                };
            })()"#,
        )
        .await?;
    serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode ScrollContainerMetrics", err))
}

async fn measure_marker_anchor(
    ctx: &SceneRunContext<'_>,
    marker: &str,
) -> HarnessResult<AnchorMetric> {
    let marker_json = serde_json::to_string(marker)
        .map_err(|err| HarnessError::json("encode anchor marker", err))?;
    let raw = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const marker = {marker_json};
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) {{
                    return {{
                        found: false,
                        marker,
                        rectTop: 0,
                        rectBottom: 0,
                        containerTop: 0,
                        containerBottom: 0,
                        visibleInContainer: false,
                    }};
                }}
                const cRect = scroller.getBoundingClientRect();
                const candidates = Array.from(scroller.querySelectorAll('p, div, span')).filter(el => {{
                    if (el.children.length !== 0) return false;
                    const txt = (el.textContent || '').trim();
                    if (!txt.startsWith(marker + ' —') || !txt.includes('verify bottom anchoring')) return false;
                    const r = el.getBoundingClientRect();
                    return r.height > 0 && r.height < 400;
                }});
                const target = candidates[0] || null;
                if (!target) {{
                    return {{
                        found: false,
                        marker,
                        rectTop: 0,
                        rectBottom: 0,
                        containerTop: cRect.top,
                        containerBottom: cRect.bottom,
                        visibleInContainer: false,
                    }};
                }}
                const r = target.getBoundingClientRect();
                return {{
                    found: true,
                    marker,
                    rectTop: r.top,
                    rectBottom: r.bottom,
                    containerTop: cRect.top,
                    containerBottom: cRect.bottom,
                    visibleInContainer: r.bottom > cRect.top + 1 && r.top < cRect.bottom - 1,
                }};
            }})()"
        ))
        .await?;
    serde_json::from_value(raw).map_err(|err| HarnessError::json("decode AnchorMetric", err))
}

async fn find_visible_turn_anchor(
    ctx: &SceneRunContext<'_>,
    prefix: &str,
) -> HarnessResult<AnchorMetric> {
    let prefix_json =
        serde_json::to_string(prefix).map_err(|err| HarnessError::json("encode prefix", err))?;
    let raw = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const prefix = {prefix_json};
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) {{
                    return {{
                        found: false,
                        marker: '',
                        rectTop: 0,
                        rectBottom: 0,
                        containerTop: 0,
                        containerBottom: 0,
                        visibleInContainer: false,
                    }};
                }}
                const cRect = scroller.getBoundingClientRect();
                const matches = Array.from(scroller.querySelectorAll('p, div, span')).filter(el => {{
                    if (el.children.length !== 0) return false;
                    const txt = (el.textContent || '').trim();
                    if (!txt.startsWith(prefix + ' Turn ') || !txt.includes('verify bottom anchoring')) return false;
                    const r = el.getBoundingClientRect();
                    return r.height > 0 && r.height < 400;
                }});
                let chosen = null;
                for (const el of matches) {{
                    const r = el.getBoundingClientRect();
                    if (r.top >= cRect.top + 20 && r.bottom <= cRect.bottom - 20) {{
                        chosen = {{ el, r }};
                        break;
                    }}
                }}
                if (!chosen) {{
                    for (const el of matches) {{
                        const r = el.getBoundingClientRect();
                        if (r.bottom > cRect.top + 10 && r.top < cRect.bottom - 10) {{
                            chosen = {{ el, r }};
                            break;
                        }}
                    }}
                }}
                if (!chosen) {{
                    return {{
                        found: false,
                        marker: '',
                        rectTop: 0,
                        rectBottom: 0,
                        containerTop: cRect.top,
                        containerBottom: cRect.bottom,
                        visibleInContainer: false,
                    }};
                }}
                const txt = (chosen.el.textContent || '');
                const m = txt.match(new RegExp(prefix + ' Turn \\d+'));
                return {{
                    found: true,
                    marker: m ? m[0] : '',
                    rectTop: chosen.r.top,
                    rectBottom: chosen.r.bottom,
                    containerTop: cRect.top,
                    containerBottom: cRect.bottom,
                    visibleInContainer: true,
                }};
            }})()"
        ))
        .await?;
    serde_json::from_value(raw)
        .map_err(|err| HarnessError::json("decode visible AnchorMetric", err))
}

fn blocks_delivery_count(ctx: &SceneRunContext<'_>) -> HarnessResult<usize> {
    let record = ctx.boundary.snapshot_record()?;
    Ok(record
        .deliveries
        .iter()
        .filter(|d| d.path.contains("/blocks"))
        .map(|d| d.delivered_count)
        .sum())
}

fn parse_saved_offset(raw: Option<&str>, key: &str) -> Option<i32> {
    let parsed: StoredScrollState = serde_json::from_str(raw?).ok()?;
    parsed
        .entries
        .into_iter()
        .rev()
        .find(|entry| entry.key == key)
        .map(|entry| entry.offset)
}

async fn install_blocks_fetch_gate(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let installed = ctx
        .page
        .eval_json(
            r"(() => {
                if (window.__vhBlocksGateInstalled) return true;
                const origFetch = window.fetch.bind(window);
                window.__vhBlocksGateInstalled = true;
                window.__vhBlocksGateArmed = false;
                window.__vhBlocksGatePending = 0;
                window.__vhBlocksGatePromise = null;
                window.__vhBlocksGateResolve = null;
                window.fetch = function(input, init) {
                    const url = typeof input === 'string' ? input : (input && input.url ? input.url : '');
                    const realPromise = origFetch(input, init);
                    if (window.__vhBlocksGateArmed && url.includes('/blocks?')) {
                        window.__vhBlocksGatePending += 1;
                        const gate = window.__vhBlocksGatePromise;
                        return Promise.all([realPromise, gate]).then(([resp]) => resp);
                    }
                    return realPromise;
                };
                return true;
            })()",
        )
        .await?;
    if installed.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "failed to install blocks fetch gate",
        ));
    }
    Ok(())
}

async fn arm_blocks_fetch_gate(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let armed = ctx
        .page
        .eval_json(
            r"(() => {
                window.__vhBlocksGatePending = 0;
                window.__vhBlocksGateArmed = true;
                window.__vhBlocksGatePromise = new Promise((resolve) => {
                    window.__vhBlocksGateResolve = resolve;
                });
                return true;
            })()",
        )
        .await?;
    if armed.as_bool() != Some(true) {
        return Err(HarnessError::assertion("failed to arm blocks fetch gate"));
    }
    Ok(())
}

async fn release_blocks_fetch_gate(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let released = ctx
        .page
        .eval_json(
            r"(() => {
                window.__vhBlocksGateArmed = false;
                if (typeof window.__vhBlocksGateResolve === 'function') {
                    window.__vhBlocksGateResolve();
                }
                window.__vhBlocksGateResolve = null;
                return true;
            })()",
        )
        .await?;
    if released.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "failed to release blocks fetch gate",
        ));
    }
    Ok(())
}

async fn wait_for_blocks_gate_pending(ctx: &SceneRunContext<'_>) -> HarnessResult<bool> {
    let val = ctx
        .page
        .eval_json("window.__vhBlocksGatePending > 0")
        .await?;
    Ok(val.as_bool() == Some(true))
}

async fn pump_frames(ctx: &SceneRunContext<'_>, count: u32) -> HarnessResult<()> {
    let elapsed = ctx.page.advance_frames(count).await?;
    if count > 0 && elapsed == 0 {
        return Err(HarnessError::assertion("virtual clock did not advance"));
    }
    Ok(())
}

async fn wheel_until_condition<F, Fut>(
    ctx: &SceneRunContext<'_>,
    center_x: f64,
    center_y: f64,
    step_delta_y: f64,
    frames_between_steps: u32,
    max_steps: usize,
    mut done: F,
) -> HarnessResult<bool>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = HarnessResult<bool>>,
{
    for _ in 0..max_steps {
        ctx.page
            .wheel_at(center_x, center_y, 0.0, step_delta_y)
            .await?;
        pump_frames(ctx, frames_between_steps).await?;
        if done().await? {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn step1_verify_conv_a_initial_bottom(
    ctx: &mut SceneRunContext<'_>,
) -> HarnessResult<ScrollContainerMetrics> {
    ctx.page
        .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/chat/{CONV_A_ID}")))
        .await?;

    ctx.page
        .wait_for_condition(
            "Conversation Alpha newest turn mounted",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                return Boolean(scroller && (scroller.textContent || '').includes('Alpha Turn 30'));
            })()",
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 4).await?;

    let metrics = read_scroll_metrics(ctx).await?;
    let newest = measure_marker_anchor(ctx, CONV_A_NEWEST_MARKER).await?;
    let blocks_count = blocks_delivery_count(ctx)?;

    let passed = metrics.found
        && metrics.distance_from_bottom.abs() <= 1.0
        && metrics.max_scroll > 500.0
        && metrics.overflow_anchor == "none"
        && !metrics.latest_button_visible
        && !metrics.loader_slot_present
        && newest.found
        && newest.visible_in_container
        && blocks_count == 0;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Conv A initial load starts at end of chat (scrollTop === scrollHeight - clientHeight, newest turn visible, Latest hidden, overflow-anchor: none, 0 older-page fetches)",
        ),
        passed,
        actual: json!({
            "metrics": metrics,
            "newestAnchor": newest,
            "blocksDeliveryCount": blocks_count
        }),
        diagnostic: false,
    });

    ctx.capture("conv-a-initial-bottom", None).await?;
    Ok(metrics)
}

async fn click_conv_b_in_railbar(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    if ctx.variant.width < 768 {
        ctx.page
            .click_selector(r#"button[aria-expanded="false"][class*="bg-dock-fill"]"#)
            .await?;
        ctx.page
            .wait_for_condition(
                "mobile chat drawer opened with Conversation Beta",
                r#"(() => {
                    const aside = document.querySelector('aside[aria-label="Chats"][aria-hidden="false"]');
                    return Boolean(aside && (aside.textContent || '').includes('Conversation Beta'));
                })()"#,
                Duration::from_secs(10),
            )
            .await?;
    }
    ctx.page
        .click_by_selector_and_text("button[aria-current]", CONV_B_TITLE)
        .await
}

async fn step2_verify_rapid_switch_no_bleed(
    ctx: &mut SceneRunContext<'_>,
    conv_a: &ScrollContainerMetrics,
) -> HarnessResult<ScrollContainerMetrics> {
    let scrolled_mid = wheel_until_condition(
        ctx,
        conv_a.center_x,
        conv_a.center_y,
        -150.0,
        20,
        12,
        || async {
            let m = read_scroll_metrics(ctx).await?;
            Ok(m.distance_from_bottom >= 1000.0)
        },
    )
    .await?;
    ctx.page
        .wheel_at(conv_a.center_x, conv_a.center_y, 0.0, -200.0)
        .await?;
    pump_frames(ctx, 2).await?;
    let conv_a_scrolled = read_scroll_metrics(ctx).await?;
    let scrolled_enough = scrolled_mid && conv_a_scrolled.distance_from_bottom >= 1100.0;

    click_conv_b_in_railbar(ctx).await?;

    ctx.page
        .wait_for_condition(
            "Conversation Beta newest turn mounted after rapid switch",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                return Boolean(scroller && (scroller.textContent || '').includes('Beta Turn 30'));
            })()",
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 20).await?;

    let metrics = read_scroll_metrics(ctx).await?;
    let newest = measure_marker_anchor(ctx, CONV_B_NEWEST_MARKER).await?;
    let conv_b_saved =
        parse_saved_offset(metrics.session_storage_raw.as_deref(), CONV_B_SCROLL_KEY);
    let blocks_count = blocks_delivery_count(ctx)?;

    let passed = scrolled_enough
        && metrics.found
        && metrics.distance_from_bottom.abs() <= 1.0
        && !metrics.latest_button_visible
        && newest.found
        && newest.visible_in_container
        && conv_b_saved.is_none()
        && blocks_count == 0;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Rapid switch from scrolled-up Conv A (<50ms before debounce) to fresh Conv B starts at the bottom with newest turn visible, zero sessionStorage bleed, and zero unwanted older-page fetches",
        ),
        passed,
        actual: json!({
            "convADistanceFromBottom": conv_a_scrolled.distance_from_bottom,
            "convBMetrics": metrics,
            "convBNewestAnchor": newest,
            "convBSavedOffset": conv_b_saved,
            "blocksDeliveryCount": blocks_count
        }),
        diagnostic: false,
    });

    ctx.capture("conv-b-initial-bottom", None).await?;
    Ok(metrics)
}

async fn step3_verify_page2_autoload_zero_jump(
    ctx: &mut SceneRunContext<'_>,
    conv_b_initial: &ScrollContainerMetrics,
) -> HarnessResult<ScrollContainerMetrics> {
    install_blocks_fetch_gate(ctx).await?;
    arm_blocks_fetch_gate(ctx).await?;

    let triggered = wheel_until_condition(
        ctx,
        conv_b_initial.center_x,
        conv_b_initial.center_y,
        -120.0,
        20,
        40,
        || wait_for_blocks_gate_pending(ctx),
    )
    .await?;
    if !triggered {
        return Err(HarnessError::assertion(
            "upward scrolling on Conv B did not trigger Page 2 autoload fetch",
        ));
    }
    pump_frames(ctx, 1).await?;

    let before_metrics = read_scroll_metrics(ctx).await?;
    let before_anchor = find_visible_turn_anchor(ctx, "Beta").await?;

    release_blocks_fetch_gate(ctx).await?;

    ctx.page
        .wait_for_condition(
            "Conv B Page 2 mounted and loading cleared",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) return false;
                const txt = scroller.textContent || '';
                return txt.includes('Beta Turn 20') && txt.includes('Beta Turn 11') && !txt.includes('Loading earlier messages');
            })()",
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 3).await?;

    let after_metrics = read_scroll_metrics(ctx).await?;
    let after_anchor = measure_marker_anchor(ctx, &before_anchor.marker).await?;
    let delta_top = (after_anchor.rect_top - before_anchor.rect_top).abs();
    let scroll_top_delta = after_metrics.scroll_top - before_metrics.scroll_top;
    let height_delta = after_metrics.scroll_height - before_metrics.scroll_height;

    let passed = before_anchor.found
        && after_anchor.found
        && delta_top <= JUMP_TOLERANCE_PX
        && height_delta > 400.0
        && (scroll_top_delta - height_delta).abs() <= JUMP_TOLERANCE_PX
        && after_metrics.latest_button_visible;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Upward scroll autoloads Conv B Page 2 with <=1.5px anchor jump and scrollTop advanced by the prepended height",
        ),
        passed,
        actual: json!({
            "anchorMarker": before_anchor.marker,
            "beforeRectTop": before_anchor.rect_top,
            "afterRectTop": after_anchor.rect_top,
            "deltaTopPx": delta_top,
            "beforeScrollTop": before_metrics.scroll_top,
            "afterScrollTop": after_metrics.scroll_top,
            "scrollTopDeltaPx": scroll_top_delta,
            "beforeScrollHeight": before_metrics.scroll_height,
            "afterScrollHeight": after_metrics.scroll_height,
            "heightDeltaPx": height_delta
        }),
        diagnostic: false,
    });

    ctx.capture("conv-b-page2-autoloaded", None).await?;
    Ok(after_metrics)
}

async fn step4_verify_page3_ceiling_unmount_zero_jump(
    ctx: &mut SceneRunContext<'_>,
    after_page2: &ScrollContainerMetrics,
) -> HarnessResult<()> {
    arm_blocks_fetch_gate(ctx).await?;

    let triggered = wheel_until_condition(
        ctx,
        after_page2.center_x,
        after_page2.center_y,
        -120.0,
        20,
        60,
        || wait_for_blocks_gate_pending(ctx),
    )
    .await?;
    if !triggered {
        return Err(HarnessError::assertion(
            "continued upward scrolling on Conv B did not trigger Page 3 autoload fetch",
        ));
    }

    let hit_ceiling = wheel_until_condition(
        ctx,
        after_page2.center_x,
        after_page2.center_y,
        -240.0,
        4,
        30,
        || async {
            let m = read_scroll_metrics(ctx).await?;
            Ok(m.remaining_to_top <= 2.0)
        },
    )
    .await?;
    pump_frames(ctx, 1).await?;

    let before_metrics = read_scroll_metrics(ctx).await?;
    let before_anchor = find_visible_turn_anchor(ctx, "Beta").await?;

    release_blocks_fetch_gate(ctx).await?;

    ctx.page
        .wait_for_condition(
            "Conv B Page 3 mounted and top pagination slot unmounted",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) return false;
                const txt = scroller.textContent || '';
                const hasLoader = txt.includes('Load earlier messages') || txt.includes('Loading earlier messages');
                return txt.includes('Beta Turn 1') && !hasLoader;
            })()",
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 3).await?;

    let after_metrics = read_scroll_metrics(ctx).await?;
    let after_anchor = measure_marker_anchor(ctx, &before_anchor.marker).await?;
    let delta_top = (after_anchor.rect_top - before_anchor.rect_top).abs();
    let height_delta = after_metrics.scroll_height - before_metrics.scroll_height;

    let reached_turn1 = wheel_until_condition(
        ctx,
        after_metrics.center_x,
        after_metrics.center_y,
        -300.0,
        2,
        30,
        || async {
            let anchor = measure_marker_anchor(ctx, CONV_B_OLDEST_MARKER).await?;
            Ok(anchor.found && anchor.visible_in_container)
        },
    )
    .await?;
    let oldest_anchor = measure_marker_anchor(ctx, CONV_B_OLDEST_MARKER).await?;

    let passed = hit_ceiling
        && before_metrics.remaining_to_top <= 2.0
        && before_anchor.found
        && after_anchor.found
        && delta_top <= JUMP_TOLERANCE_PX
        && height_delta > 400.0
        && !after_metrics.loader_slot_present
        && reached_turn1
        && oldest_anchor.found
        && oldest_anchor.visible_in_container;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Top-ceiling Page 3 autoload unmounts loader with <=1.5px anchor jump and oldest Turn 1 is reachable at top",
        ),
        passed,
        actual: json!({
            "hitCeiling": hit_ceiling,
            "beforeRemainingToTop": before_metrics.remaining_to_top,
            "anchorMarker": before_anchor.marker,
            "beforeRectTop": before_anchor.rect_top,
            "afterRectTop": after_anchor.rect_top,
            "deltaTopPx": delta_top,
            "beforeScrollHeight": before_metrics.scroll_height,
            "afterScrollHeight": after_metrics.scroll_height,
            "heightDeltaPx": height_delta,
            "loaderSlotPresent": after_metrics.loader_slot_present,
            "oldestAnchor": oldest_anchor
        }),
        diagnostic: false,
    });

    ctx.capture("conv-b-page3-top", None).await?;
    Ok(())
}

async fn step5_verify_latest_button_resets_bottom(
    ctx: &mut SceneRunContext<'_>,
) -> HarnessResult<()> {
    let before = read_scroll_metrics(ctx).await?;
    ctx.page
        .click_selector(r#"button[aria-label="Scroll to bottom"]"#)
        .await?;
    pump_frames(ctx, 4).await?;

    let after = read_scroll_metrics(ctx).await?;
    let newest = measure_marker_anchor(ctx, CONV_B_NEWEST_MARKER).await?;
    let saved_after = parse_saved_offset(after.session_storage_raw.as_deref(), CONV_B_SCROLL_KEY);

    let passed = before.latest_button_visible
        && after.distance_from_bottom.abs() <= 1.0
        && !after.latest_button_visible
        && newest.found
        && newest.visible_in_container
        && saved_after.is_none();

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Clicking Latest returns to the bottom, hides Latest button, shows newest turn, and clears saved sessionStorage offset",
        ),
        passed,
        actual: json!({
            "beforeLatestVisible": before.latest_button_visible,
            "beforeDistanceFromBottom": before.distance_from_bottom,
            "afterDistanceFromBottom": after.distance_from_bottom,
            "afterLatestVisible": after.latest_button_visible,
            "newestAnchor": newest,
            "savedOffsetAfterLatest": saved_after
        }),
        diagnostic: false,
    });

    ctx.capture("conv-b-returned-latest", None).await?;
    Ok(())
}

async fn step6_verify_deep_scroll_restore_on_reload(
    ctx: &mut SceneRunContext<'_>,
    page1_max_scroll: f64,
) -> HarnessResult<()> {
    let current = read_scroll_metrics(ctx).await?;
    let target_depth = page1_max_scroll + 450.0;

    let scrolled_deep = wheel_until_condition(
        ctx,
        current.center_x,
        current.center_y,
        -240.0,
        2,
        35,
        || async {
            let m = read_scroll_metrics(ctx).await?;
            Ok(m.distance_from_bottom >= target_depth)
        },
    )
    .await?;
    pump_frames(ctx, 20).await?;

    let pre_reload = read_scroll_metrics(ctx).await?;
    let saved_offset =
        parse_saved_offset(pre_reload.session_storage_raw.as_deref(), CONV_B_SCROLL_KEY);

    ctx.page.reload().await?;
    ctx.page
        .wait_for_condition(
            "Conv B reloaded into fresh document with Page 1 mounted",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) return false;
                const txt = scroller.textContent || '';
                return txt.includes('Beta Turn 30');
            })()",
            Duration::from_secs(15),
        )
        .await?;

    pump_frames(ctx, 3).await?;
    ctx.page
        .wait_for_condition(
            "Deep scroll restore fetched Conv B Page 2 after reload",
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller) return false;
                const txt = scroller.textContent || '';
                return txt.includes('Beta Turn 20') && txt.includes('Beta Turn 11');
            })()",
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 6).await?;

    let post_reload = read_scroll_metrics(ctx).await?;
    let page2_anchor = measure_marker_anchor(ctx, CONV_B_PAGE2_MARKER).await?;
    let page2_oldest = measure_marker_anchor(ctx, CONV_B_PAGE2_OLDEST_MARKER).await?;
    let restore_delta = saved_offset.map_or(f64::INFINITY, |saved| {
        (post_reload.distance_from_bottom - f64::from(saved)).abs()
    });

    let passed = scrolled_deep
        && saved_offset.is_some_and(|saved| f64::from(saved) > page1_max_scroll)
        && page2_anchor.found
        && page2_oldest.found
        && restore_delta <= 40.0
        && post_reload.latest_button_visible;

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Deep scroll restore across page reload automatically pages back to Page 2 and restores the saved distance from the bottom",
        ),
        passed,
        actual: json!({
            "page1MaxScroll": page1_max_scroll,
            "targetDepth": target_depth,
            "preReloadDistanceFromBottom": pre_reload.distance_from_bottom,
            "savedOffset": saved_offset,
            "postReloadDistanceFromBottom": post_reload.distance_from_bottom,
            "restoreDeltaPx": restore_delta,
            "postReloadScrollHeight": post_reload.scroll_height,
            "latestButtonVisible": post_reload.latest_button_visible,
            "page2Mounted": page2_anchor.found && page2_oldest.found
        }),
        diagnostic: false,
    });

    ctx.capture("conv-b-deep-restored", None).await?;
    Ok(())
}

struct StreamedThread {
    base: ManagerBlocksTailResponse,
    newest_block_id: i64,
}

impl StreamedThread {
    fn for_conv_b() -> HarnessResult<Self> {
        let thread_a = build_paginated_thread("Alpha", CONV_A_FIRST_BLOCK_ID)?;
        let thread_b = build_paginated_thread("Beta", CONV_B_FIRST_BLOCK_ID)?;
        let (conv_a, conv_b) = scroll_conversations(&thread_a, &thread_b);
        let base =
            make_empty_tail_response(&[conv_a, conv_b.clone()], &conv_b, &harness_id("agy")?);
        Ok(Self {
            base,
            newest_block_id: thread_b.page1_newest_id,
        })
    }

    fn streaming(&self, content: String) -> ManagerBlocksTailResponse {
        ManagerBlocksTailResponse {
            streaming_tails: vec![ManagerStreamingTailDto {
                stream_id: String::from("vh-stream"),
                kind: ManagerStreamKind::Text,
                content,
                updated_at: FIXED_CLOCK_START_MS,
            }],
            is_running: true,
            ..self.base.clone()
        }
    }

    fn append_text(&mut self, role: ManagerRole, content: String) {
        self.newest_block_id += 1;
        self.base.delta.blocks.push(ManagerBlockDto {
            id: self.newest_block_id,
            created_at: FIXED_CLOCK_START_MS,
            payload: ManagerBlockPayloadDto::Text {
                role,
                content,
                queued_from: None,
            },
        });
        self.base.delta.newest_loaded_block_id = Some(self.newest_block_id);
    }
}

fn chunk_label(marker: &str, chunk: usize) -> String {
    format!("{marker} chunk {chunk} end.")
}

fn streamed_reply(marker: &str, chunks: usize) -> String {
    (1..=chunks)
        .map(|chunk| {
            format!(
                "{} Each streamed paragraph adds several lines below the text that is being read, so the reading position has to stay exactly where it was before the paragraph arrived.",
                chunk_label(marker, chunk)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

async fn install_stream_driver(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let send_response = serde_json::to_string(&SendManagerMessageResponse {
        conversation_id: CONV_B_ID,
        block_id: 0,
        queued: false,
        cleared_draft_revision: None,
    })
    .and_then(|body| serde_json::to_string(&body))
    .map_err(|err| HarnessError::json("encode send response", err))?;
    let installed = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const driver = {{ payload: null, socket: null, acceptedSends: 0 }};
                window.__vhStream = driver;
                const originalSend = WebSocket.prototype.send;
                WebSocket.prototype.send = function(data) {{
                    if (new URL(this.url).pathname === '/ws') driver.socket = this;
                    return originalSend.call(this, data);
                }};
                const originalFetch = window.fetch.bind(window);
                window.fetch = function(input, init) {{
                    const url = typeof input === 'string' ? input : (input && input.url ? input.url : '');
                    if (driver.payload !== null && url.includes('/conversations/{CONV_B_ID}/tail')) {{
                        return Promise.resolve(new Response(driver.payload, {{
                            status: 200,
                            headers: {{ 'content-type': 'application/json' }},
                        }}));
                    }}
                    if (input && input.method === 'POST' && url.endsWith('/manager/messages')) {{
                        driver.acceptedSends += 1;
                        return Promise.resolve(new Response({send_response}, {{
                            status: 201,
                            headers: {{ 'content-type': 'application/json' }},
                        }}));
                    }}
                    return originalFetch(input, init);
                }};
                window.dispatchEvent(new Event('online'));
                return driver.socket !== null;
            }})()"
        ))
        .await?;
    if installed.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "stream driver did not capture the app socket",
        ));
    }
    Ok(())
}

async fn deliver_stream_update(
    ctx: &SceneRunContext<'_>,
    tail: &ManagerBlocksTailResponse,
    expected_text: &str,
) -> HarnessResult<()> {
    let payload = serde_json::to_string(tail)
        .and_then(|body| serde_json::to_string(&body))
        .map_err(|err| HarnessError::json("encode streamed tail", err))?;
    let frame = serde_json::to_string(&ServerMessage::Changed {
        topic: ChangeTopic::Ledger,
    })
    .and_then(|body| serde_json::to_string(&body))
    .map_err(|err| HarnessError::json("encode ledger change frame", err))?;
    let delivered = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                window.__vhStream.payload = {payload};
                return window.__vhStream.socket.dispatchEvent(new MessageEvent('message', {{ data: {frame} }}));
            }})()"
        ))
        .await?;
    if delivered.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "app socket rejected the streamed change frame",
        ));
    }
    let expected = serde_json::to_string(expected_text)
        .map_err(|err| HarnessError::json("encode expected streamed text", err))?;
    ctx.page
        .wait_for_condition(
            "streamed text mounted in the thread",
            &format!(
                r"(() => {{
                    const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                    return Boolean(scroller && (scroller.textContent || '').includes({expected}));
                }})()"
            ),
            Duration::from_secs(15),
        )
        .await?;
    pump_frames(ctx, 3).await
}

async fn measure_text_top(ctx: &SceneRunContext<'_>, text: &str) -> HarnessResult<TextPosition> {
    let text_json = serde_json::to_string(text)
        .map_err(|err| HarnessError::json("encode measured text", err))?;
    let raw = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const wanted = {text_json};
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                const bounds = scroller.getBoundingClientRect();
                const walker = document.createTreeWalker(scroller, NodeFilter.SHOW_TEXT);
                while (walker.nextNode()) {{
                    const start = walker.currentNode.data.indexOf(wanted);
                    if (start < 0) continue;
                    const range = document.createRange();
                    range.setStart(walker.currentNode, start);
                    range.setEnd(walker.currentNode, start + wanted.length);
                    const rect = range.getBoundingClientRect();
                    return {{
                        top: rect.top,
                        visible: rect.bottom > bounds.top && rect.top < bounds.bottom,
                    }};
                }}
                return {{ top: 0, visible: false }};
            }})()"
        ))
        .await?;
    serde_json::from_value(raw).map_err(|err| HarnessError::json("decode TextPosition", err))
}

struct StreamStability {
    initial: TextPosition,
    max_shift_px: f64,
    height_growth_px: f64,
    after: ScrollContainerMetrics,
}

impl StreamStability {
    fn passed(&self) -> bool {
        self.initial.visible
            && self.max_shift_px <= STREAM_SHIFT_TOLERANCE_PX
            && self.height_growth_px > 200.0
            && self.after.latest_button_visible
    }

    fn into_measurement(self, predicate: &str) -> MeasurementRecord {
        MeasurementRecord {
            predicate: predicate.to_owned(),
            passed: self.passed(),
            actual: json!({
                "initialPosition": self.initial,
                "maxShiftPx": self.max_shift_px,
                "heightGrowthPx": self.height_growth_px,
                "metrics": self.after,
            }),
            diagnostic: false,
        }
    }
}

async fn stream_and_track_text(
    ctx: &SceneRunContext<'_>,
    thread: &StreamedThread,
    marker: &str,
    first_chunk: usize,
    tracked_text: &str,
) -> HarnessResult<StreamStability> {
    let before = read_scroll_metrics(ctx).await?;
    let initial = measure_text_top(ctx, tracked_text).await?;
    let mut max_shift_px = 0.0_f64;
    for chunk in first_chunk..=STREAM_CHUNKS {
        let update = thread.streaming(streamed_reply(marker, chunk));
        deliver_stream_update(ctx, &update, &chunk_label(marker, chunk)).await?;
        let position = measure_text_top(ctx, tracked_text).await?;
        max_shift_px = max_shift_px.max((position.top - initial.top).abs());
    }
    let after = read_scroll_metrics(ctx).await?;
    Ok(StreamStability {
        initial,
        max_shift_px,
        height_growth_px: after.scroll_height - before.scroll_height,
        after,
    })
}

async fn step7_verify_mid_thread_text_is_still_while_streaming(
    ctx: &mut SceneRunContext<'_>,
    thread: &mut StreamedThread,
) -> HarnessResult<()> {
    install_stream_driver(ctx).await?;
    let anchor = find_visible_turn_anchor(ctx, "Beta").await?;
    let tracked_text = format!("{} \u{2014}", anchor.marker);

    let mut stability =
        stream_and_track_text(ctx, thread, FIRST_REPLY_MARKER, 1, &tracked_text).await?;

    let final_text = chunk_label("Follow-up question", 1);
    thread.append_text(
        ManagerRole::Assistant,
        streamed_reply(FIRST_REPLY_MARKER, STREAM_CHUNKS),
    );
    thread.append_text(ManagerRole::User, final_text.clone());
    deliver_stream_update(ctx, &thread.base, &final_text).await?;
    let settled = measure_text_top(ctx, &tracked_text).await?;
    stability.max_shift_px = stability
        .max_shift_px
        .max((settled.top - stability.initial.top).abs());

    ctx.check(stability.into_measurement(
        "Mid-thread text stays at 0.0px shift while a reply streams and new blocks are appended below",
    ));
    ctx.capture("conv-b-mid-thread-streaming", None).await
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaintedDistance {
    max_px: f64,
    resized_frames: u32,
}

struct FollowedGrowth {
    painted: PaintedDistance,
    height_growth_px: f64,
    after: ScrollContainerMetrics,
}

impl FollowedGrowth {
    fn into_measurement(self, predicate: &str) -> MeasurementRecord {
        MeasurementRecord {
            predicate: predicate.to_owned(),
            passed: self.painted.max_px <= PINNED_TOLERANCE_PX
                && self.painted.resized_frames > 0
                && self.after.distance_from_bottom.abs() <= PINNED_TOLERANCE_PX
                && self.height_growth_px > 200.0
                && !self.after.latest_button_visible,
            actual: json!({
                "paintedDistanceFromBottom": self.painted,
                "heightGrowthPx": self.height_growth_px,
                "metrics": self.after,
            }),
            diagnostic: false,
        }
    }
}

async fn start_painted_distance_probe(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let started = ctx
        .page
        .eval_json(
            r"(() => {
                const scroller = document.querySelector('main div.absolute.inset-0.flex-col.overflow-y-auto.overscroll-contain');
                if (!scroller || !scroller.firstElementChild) return false;
                if (window.__vhPainted) window.__vhPainted.observer.disconnect();
                const probe = { maxPx: 0, resizedFrames: 0 };
                probe.observer = new ResizeObserver(() => {
                    const distance = scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop;
                    probe.maxPx = Math.max(probe.maxPx, Math.abs(distance));
                    probe.resizedFrames += 1;
                });
                probe.observer.observe(scroller);
                probe.observer.observe(scroller.firstElementChild);
                window.__vhPainted = probe;
                return true;
            })()",
        )
        .await?;
    if started.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "painted distance probe found no thread",
        ));
    }
    ctx.page.wait_next_real_frame().await
}

async fn finish_painted_distance_probe(
    ctx: &SceneRunContext<'_>,
) -> HarnessResult<PaintedDistance> {
    ctx.page.wait_next_real_frame().await?;
    ctx.page.wait_next_real_frame().await?;
    let raw = ctx
        .page
        .eval_json(
            r"(() => {
                const { maxPx, resizedFrames, observer } = window.__vhPainted;
                observer.disconnect();
                return { maxPx, resizedFrames };
            })()",
        )
        .await?;
    serde_json::from_value(raw).map_err(|err| HarnessError::json("decode PaintedDistance", err))
}

async fn stream_reply(
    ctx: &SceneRunContext<'_>,
    thread: &StreamedThread,
    marker: &str,
    first_chunk: usize,
) -> HarnessResult<()> {
    for chunk in first_chunk..=STREAM_CHUNKS {
        let update = thread.streaming(streamed_reply(marker, chunk));
        deliver_stream_update(ctx, &update, &chunk_label(marker, chunk)).await?;
        ctx.page.wait_next_real_frame().await?;
    }
    Ok(())
}

async fn step8_verify_thread_at_the_end_follows_new_content(
    ctx: &mut SceneRunContext<'_>,
    thread: &mut StreamedThread,
) -> HarnessResult<()> {
    ctx.page
        .click_selector(r#"button[aria-label="Scroll to bottom"]"#)
        .await?;
    pump_frames(ctx, 4).await?;

    let before = read_scroll_metrics(ctx).await?;
    start_painted_distance_probe(ctx).await?;
    stream_reply(ctx, thread, SECOND_REPLY_MARKER, 1).await?;
    let final_text = chunk_label("Next question", 1);
    thread.append_text(
        ManagerRole::Assistant,
        streamed_reply(SECOND_REPLY_MARKER, STREAM_CHUNKS),
    );
    thread.append_text(ManagerRole::User, final_text.clone());
    deliver_stream_update(ctx, &thread.base, &final_text).await?;
    let painted = finish_painted_distance_probe(ctx).await?;
    let after = read_scroll_metrics(ctx).await?;
    let followed = FollowedGrowth {
        painted,
        height_growth_px: after.scroll_height - before.scroll_height,
        after,
    };

    ctx.check(followed.into_measurement(
        "A thread resting at its very end stays at 0px from the bottom while a reply starts, streams and turns into blocks",
    ));
    ctx.capture("conv-b-following-at-end", None).await
}

async fn scroll_up_near_copy_icon(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    let start = read_scroll_metrics(ctx).await?;
    if ctx.variant.width >= 768 {
        ctx.page
            .wheel_at(start.center_x, start.center_y, 0.0, -COPY_ICON_DISTANCE_PX)
            .await?;
        return pump_frames(ctx, 4).await;
    }
    ctx.page.touch_start(start.center_x, start.center_y).await?;
    let mut finger_y = start.center_y;
    for _ in 0..30 {
        finger_y += 4.0;
        ctx.page.touch_move(start.center_x, finger_y).await?;
        pump_frames(ctx, 1).await?;
        let metrics = read_scroll_metrics(ctx).await?;
        if metrics.distance_from_bottom >= COPY_ICON_DISTANCE_PX {
            break;
        }
    }
    ctx.page.touch_end().await?;
    pump_frames(ctx, 4).await
}

async fn step9_verify_scroll_near_copy_icon_is_left_alone(
    ctx: &mut SceneRunContext<'_>,
    thread: &mut StreamedThread,
) -> HarnessResult<()> {
    scroll_up_near_copy_icon(ctx).await?;
    let released = read_scroll_metrics(ctx).await?;
    pump_frames(ctx, 20).await?;
    let settled = read_scroll_metrics(ctx).await?;
    let is_near_copy_icon = (COPY_ICON_DISTANCE_PX - 8.0..=COPY_ICON_DISTANCE_PX + 8.0)
        .contains(&settled.distance_from_bottom);
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Scrolling up to about 40px from the bottom stays there without a jump to the bottom or a jump button",
        ),
        passed: is_near_copy_icon
            && (settled.scroll_top - released.scroll_top).abs() <= STREAM_SHIFT_TOLERANCE_PX
            && !settled.latest_button_visible,
        actual: json!({ "released": released, "settled": settled }),
        diagnostic: false,
    });

    let tracked_text = chunk_label("Next question", 1);
    let stability =
        stream_and_track_text(ctx, thread, THIRD_REPLY_MARKER, 1, &tracked_text).await?;
    ctx.check(stability.into_measurement(
        "Text about 40px above the bottom stays at 0.0px shift while a reply streams below it",
    ));
    thread.append_text(
        ManagerRole::Assistant,
        streamed_reply(THIRD_REPLY_MARKER, STREAM_CHUNKS),
    );
    ctx.capture("conv-b-near-copy-icon", None).await
}

async fn send_composer_message(ctx: &SceneRunContext<'_>, message: &str) -> HarnessResult<()> {
    let message_json = serde_json::to_string(message)
        .map_err(|err| HarnessError::json("encode composer message", err))?;
    let typed = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const composer = document.querySelector('main textarea');
                if (!composer) return false;
                const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
                setValue.call(composer, {message_json});
                return composer.dispatchEvent(new Event('input', {{ bubbles: true }}));
            }})()"
        ))
        .await?;
    if typed.as_bool() != Some(true) {
        return Err(HarnessError::assertion(
            "composer rejected the message text",
        ));
    }
    ctx.page
        .wait_for_condition(
            "send button enabled for the typed message",
            r#"Boolean(document.querySelector('button[aria-label="Send message"]:not([disabled])'))"#,
            Duration::from_secs(10),
        )
        .await?;
    ctx.page
        .click_selector(r#"button[aria-label="Send message"]"#)
        .await?;
    ctx.page
        .wait_for_condition(
            "sent message accepted",
            "window.__vhStream.acceptedSends === 1",
            Duration::from_secs(10),
        )
        .await?;
    pump_frames(ctx, 4).await
}

async fn step10_verify_sent_message_is_revealed_and_followed(
    ctx: &mut SceneRunContext<'_>,
    thread: &mut StreamedThread,
) -> HarnessResult<()> {
    deliver_stream_update(
        ctx,
        &thread.base,
        &chunk_label(THIRD_REPLY_MARKER, STREAM_CHUNKS),
    )
    .await?;
    let start = read_scroll_metrics(ctx).await?;
    let scrolled_up = wheel_until_condition(
        ctx,
        start.center_x,
        start.center_y,
        -240.0,
        4,
        20,
        || async {
            let metrics = read_scroll_metrics(ctx).await?;
            Ok(metrics.distance_from_bottom >= 600.0 && metrics.latest_button_visible)
        },
    )
    .await?;

    send_composer_message(ctx, SENT_MESSAGE).await?;
    let after_send = read_scroll_metrics(ctx).await?;
    thread.append_text(ManagerRole::User, String::from(SENT_MESSAGE));
    deliver_stream_update(ctx, &thread.base, SENT_MESSAGE).await?;
    let after_message = read_scroll_metrics(ctx).await?;
    let first_label = chunk_label(FOURTH_REPLY_MARKER, 1);
    deliver_stream_update(
        ctx,
        &thread.streaming(streamed_reply(FOURTH_REPLY_MARKER, 1)),
        &first_label,
    )
    .await?;
    let after_response_start = read_scroll_metrics(ctx).await?;

    let distances = [&after_send, &after_message, &after_response_start]
        .map(|metrics| metrics.distance_from_bottom);
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Sending while scrolled up reveals the bottom on send, when the message lands and when its response starts",
        ),
        passed: scrolled_up && distances.iter().all(|distance| distance.abs() <= 1.0),
        actual: json!({
            "scrolledUpBeforeSend": scrolled_up,
            "distanceAfterSend": after_send.distance_from_bottom,
            "distanceAfterMessage": after_message.distance_from_bottom,
            "distanceAfterResponseStart": after_response_start.distance_from_bottom,
        }),
        diagnostic: false,
    });

    start_painted_distance_probe(ctx).await?;
    stream_reply(ctx, thread, FOURTH_REPLY_MARKER, 2).await?;
    let painted = finish_painted_distance_probe(ctx).await?;
    let after = read_scroll_metrics(ctx).await?;
    let followed = FollowedGrowth {
        painted,
        height_growth_px: after.scroll_height - after_response_start.scroll_height,
        after,
    };
    ctx.check(followed.into_measurement(
        "After a sent message is revealed its response is followed at 0px from the bottom",
    ));
    ctx.capture("conv-b-sent-message-revealed", None).await
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        let conv_a = step1_verify_conv_a_initial_bottom(ctx).await?;
        let conv_b_initial = step2_verify_rapid_switch_no_bleed(ctx, &conv_a).await?;
        let after_page2 = step3_verify_page2_autoload_zero_jump(ctx, &conv_b_initial).await?;
        step4_verify_page3_ceiling_unmount_zero_jump(ctx, &after_page2).await?;
        step5_verify_latest_button_resets_bottom(ctx).await?;
        step6_verify_deep_scroll_restore_on_reload(ctx, conv_b_initial.max_scroll).await?;
        let mut streamed = StreamedThread::for_conv_b()?;
        step7_verify_mid_thread_text_is_still_while_streaming(ctx, &mut streamed).await?;
        step8_verify_thread_at_the_end_follows_new_content(ctx, &mut streamed).await?;
        step9_verify_scroll_near_copy_icon_is_left_alone(ctx, &mut streamed).await?;
        step10_verify_sent_message_is_revealed_and_followed(ctx, &mut streamed).await?;
        Ok(())
    })
}
