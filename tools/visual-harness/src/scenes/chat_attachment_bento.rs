// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    AgentSessionStatusWire, AttachmentBlockDto, GetServerDraftResponse, HeadlessSessionSummary,
    HostCommandSnapshotRecord, ManagerBlockDto, ManagerBlockPayloadDto, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHistoryWindowDto,
    ManagerRole, ReasoningEffortLevel,
};
use serde_json::{Value, json};

use crate::env::checked_u64_from_usize;
use crate::error::{HarnessError, HarnessResult};
use crate::measure::{box_of, boxes_of, check_no_overlap};
use crate::png_codec::synthetic_card_png;
use crate::receipt::{FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, base_shell_fixtures, default_catalog, harness_id, project_stage_fixtures,
    standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "chat-attachment-bento",
    purpose: "Verify 1-, 2-, 3-, 4-mixed-aspect, and 5-image attachment groups render decoded, non-overlapping, contained inside the thread, and free of empty void around images.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/chat_attachment_bento.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

struct ImgSpec {
    name: &'static str,
    width: u32,
    height: u32,
    bg: [u8; 4],
    accent: [u8; 4],
}

const IMAGE_SPECS: &[ImgSpec] = &[
    ImgSpec {
        name: "img-1a.png",
        width: 640,
        height: 400,
        bg: [34, 46, 66, 255],
        accent: [110, 180, 255, 255],
    },
    ImgSpec {
        name: "img-2a.png",
        width: 520,
        height: 360,
        bg: [40, 62, 52, 255],
        accent: [120, 220, 165, 255],
    },
    ImgSpec {
        name: "img-2b.png",
        width: 360,
        height: 520,
        bg: [64, 46, 40, 255],
        accent: [240, 165, 110, 255],
    },
    ImgSpec {
        name: "img-3a.png",
        width: 600,
        height: 400,
        bg: [54, 44, 72, 255],
        accent: [190, 140, 255, 255],
    },
    ImgSpec {
        name: "img-3b.png",
        width: 400,
        height: 400,
        bg: [38, 60, 68, 255],
        accent: [100, 210, 225, 255],
    },
    ImgSpec {
        name: "img-3c.png",
        width: 400,
        height: 600,
        bg: [68, 42, 56, 255],
        accent: [245, 130, 180, 255],
    },
    ImgSpec {
        name: "img-4a-tall.png",
        width: 320,
        height: 680,
        bg: [36, 52, 74, 255],
        accent: [96, 175, 255, 255],
    },
    ImgSpec {
        name: "img-4b-strip.png",
        width: 960,
        height: 140,
        bg: [68, 54, 34, 255],
        accent: [255, 200, 90, 255],
    },
    ImgSpec {
        name: "img-4c-portrait.png",
        width: 340,
        height: 620,
        bg: [44, 66, 48, 255],
        accent: [130, 230, 150, 255],
    },
    ImgSpec {
        name: "img-4d-landscape.png",
        width: 640,
        height: 420,
        bg: [66, 42, 68, 255],
        accent: [220, 140, 240, 255],
    },
    ImgSpec {
        name: "img-5a.png",
        width: 500,
        height: 360,
        bg: [46, 52, 68, 255],
        accent: [140, 175, 240, 255],
    },
    ImgSpec {
        name: "img-5b.png",
        width: 360,
        height: 500,
        bg: [56, 62, 42, 255],
        accent: [195, 220, 120, 255],
    },
    ImgSpec {
        name: "img-5c.png",
        width: 520,
        height: 320,
        bg: [66, 46, 46, 255],
        accent: [240, 140, 140, 255],
    },
    ImgSpec {
        name: "img-5d.png",
        width: 420,
        height: 420,
        bg: [42, 64, 64, 255],
        accent: [120, 225, 220, 255],
    },
    ImgSpec {
        name: "img-5e.png",
        width: 640,
        height: 260,
        bg: [60, 48, 70, 255],
        accent: [200, 160, 245, 255],
    },
];

struct GroupSpec {
    checkpoint: &'static str,
    label: &'static str,
    prefix: &'static str,
    first_img_alt: &'static str,
    expected_count: usize,
}

const GROUP_SPECS: &[GroupSpec] = &[
    GroupSpec {
        checkpoint: "group-1",
        label: "1-image group",
        prefix: "Preview img-1",
        first_img_alt: "img-1a.png",
        expected_count: 1,
    },
    GroupSpec {
        checkpoint: "group-2",
        label: "2-image group",
        prefix: "Preview img-2",
        first_img_alt: "img-2a.png",
        expected_count: 2,
    },
    GroupSpec {
        checkpoint: "group-3",
        label: "3-image group",
        prefix: "Preview img-3",
        first_img_alt: "img-3a.png",
        expected_count: 3,
    },
    GroupSpec {
        checkpoint: "group-4-mixed",
        label: "4-image mixed-aspect group",
        prefix: "Preview img-4",
        first_img_alt: "img-4a-tall.png",
        expected_count: 4,
    },
    GroupSpec {
        checkpoint: "group-5",
        label: "5-image group",
        prefix: "Preview img-5",
        first_img_alt: "img-5a.png",
        expected_count: 5,
    },
];

fn build_bento_blocks(image_sizes: &BTreeMap<&str, u64>) -> HarnessResult<Vec<ManagerBlockDto>> {
    let groups: &[(&str, &[&str])] = &[
        ("Group 1: single image", &["img-1a.png"]),
        ("Group 2: two images", &["img-2a.png", "img-2b.png"]),
        (
            "Group 3: three images",
            &["img-3a.png", "img-3b.png", "img-3c.png"],
        ),
        (
            "Group 4: four mixed-aspect images",
            &[
                "img-4a-tall.png",
                "img-4b-strip.png",
                "img-4c-portrait.png",
                "img-4d-landscape.png",
            ],
        ),
        (
            "Group 5: five images",
            &[
                "img-5a.png",
                "img-5b.png",
                "img-5c.png",
                "img-5d.png",
                "img-5e.png",
            ],
        ),
    ];

    let mut blocks = Vec::new();
    let mut next_id = 1_i64;
    let mut ts = FIXED_CLOCK_START_MS - 300_000;

    for (label, names) in groups {
        for name in *names {
            let size_bytes = *image_sizes.get(name).ok_or_else(|| {
                HarnessError::fixture(format!("missing synthesized PNG size for {name:?}"))
            })?;
            blocks.push(ManagerBlockDto {
                id: next_id,
                created_at: ts,
                payload: ManagerBlockPayloadDto::Attachment {
                    role: ManagerRole::User,
                    attachment: AttachmentBlockDto {
                        storage_name: (*name).to_owned(),
                        display_name: (*name).to_owned(),
                        media_type: String::from("image/png"),
                        size_bytes,
                        is_image: true,
                    },
                    queued_from: None,
                },
            });
            next_id += 1;
        }
        blocks.push(ManagerBlockDto {
            id: next_id,
            created_at: ts + 1_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: (*label).to_owned(),
                queued_from: None,
            },
        });
        next_id += 1;
        blocks.push(ManagerBlockDto {
            id: next_id,
            created_at: ts + 2_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: format!("Reviewed {label}."),
                queued_from: None,
            },
        });
        next_id += 1;
        ts += 20_000;
    }
    Ok(blocks)
}

fn synthesize_attachment_fixtures(
    fixtures: &mut Vec<ResponseFixture>,
) -> HarnessResult<BTreeMap<&'static str, u64>> {
    let mut image_sizes = BTreeMap::<&'static str, u64>::new();
    for spec in IMAGE_SPECS {
        let png_bytes = synthetic_card_png(spec.width, spec.height, spec.bg, spec.accent)?;
        let len = checked_u64_from_usize(png_bytes.len(), "synthetic attachment PNG length")?;
        if image_sizes.insert(spec.name, len).is_some() {
            return Err(HarnessError::fixture(format!(
                "duplicate image spec {:?}",
                spec.name
            )));
        }
        fixtures.push(ResponseFixture::get_bytes(
            format!("attachment.{}", spec.name),
            format!(
                "/api/projects/{PROJECT_ID}/sessions/conversations/101/attachments/{}",
                spec.name
            ),
            "image/png",
            png_bytes,
            FixturePolicy::Repeat,
        ));
    }
    Ok(image_sizes)
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let agy = harness_id("agy")?;
    let headless = vec![HeadlessSessionSummary {
        conversation_id: 101,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        title: Some(String::from("Attachment layout review")),
        harness: Some(agy.clone()),
        worktree_branch: None,
        task_id: None,
        task_key: None,
        status: AgentSessionStatusWire::Idle,
        uptime_secs: None,
        updated_at: FIXED_CLOCK_START_MS - 60_000,
    }];

    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &headless)?;
    fixtures.extend(project_stage_fixtures(PROJECT_ID)?);
    fixtures.push(ResponseFixture::get_json(
        "chat.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &default_catalog()?,
    )?);

    let image_sizes = synthesize_attachment_fixtures(&mut fixtures)?;
    let blocks = build_bento_blocks(&image_sizes)?;
    let last_block_id = blocks
        .last()
        .ok_or_else(|| HarnessError::fixture("bento blocks must not be empty"))?
        .id;
    let conv = ManagerConversationDto {
        id: 101,
        project_id: Some(String::from(PROJECT_ID)),
        scratch: None,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: last_block_id,
        created_at: FIXED_CLOCK_START_MS - 360_000,
        board_notifications_enabled: false,
        title: Some(String::from("Attachment layout review")),
        preview: String::from("Group 5: five images"),
        last_activity_at: Some(FIXED_CLOCK_START_MS - 60_000),
        is_running: false,
        worktree_id: None,
        worktree_branch: None,
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: None,
    };

    let response = ManagerConversationResponse {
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
    };

    fixtures.extend(bento_conversation_fixtures(&response)?);

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

fn bento_conversation_fixtures(
    response: &ManagerConversationResponse,
) -> HarnessResult<Vec<ResponseFixture>> {
    let empty_draft = GetServerDraftResponse {
        draft: None,
        revision: None,
    };
    Ok(vec![
        ResponseFixture::get_json(
            "chat.conversation_101",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            response,
        )?
        .with_query(&[("conversation_id", "101")]),
        ResponseFixture::get_json(
            "chat.conversation_default",
            format!("/api/projects/{PROJECT_ID}/sessions/conversation"),
            FixturePolicy::Repeat,
            response,
        )?
        .with_optional(),
        ResponseFixture::get_json(
            "chat.draft_101",
            format!("/api/projects/{PROJECT_ID}/drafts"),
            FixturePolicy::Repeat,
            &empty_draft,
        )?
        .with_query(&[("scope_kind", "coding_chat"), ("target_id", "101")])
        .with_optional(),
    ])
}

const TILE_METRICS_JS: &str = r#"(() => {
    const imgs = Array.from(document.querySelectorAll('img[src*="/attachments/"]'));
    const details = imgs.map(img => {
        const card = img.closest('button');
        const imgRect = img.getBoundingClientRect();
        const cardRect = card ? card.getBoundingClientRect() : null;
        const mediaBox = img.parentElement ? img.parentElement.getBoundingClientRect() : imgRect;
        const footer = card && card.children.length > 1 ? card.children[1].getBoundingClientRect() : null;
        const verticalMediaVoidPx = Math.max(0, mediaBox.height - imgRect.height);
        const horizontalMediaVoidPx = Math.max(0, mediaBox.width - imgRect.width);
        const expectedCardHeight = imgRect.height + (footer ? footer.height : 0);
        const cardVerticalVoidPx = cardRect ? Math.max(0, cardRect.height - expectedCardHeight) : 0;
        const cardHorizontalVoidPx = cardRect ? Math.max(0, cardRect.width - imgRect.width) : 0;
        const maxVerticalVoidPx = Math.max(verticalMediaVoidPx, cardVerticalVoidPx);
        const maxHorizontalVoidPx = Math.max(horizontalMediaVoidPx, cardHorizontalVoidPx);
        return {
            alt: img.alt,
            hasCard: Boolean(cardRect),
            decoded: img.complete && img.naturalWidth > 0 && img.naturalHeight > 0,
            naturalWidth: img.naturalWidth,
            naturalHeight: img.naturalHeight,
            imgWidth: imgRect.width,
            imgHeight: imgRect.height,
            mediaBoxWidth: mediaBox.width,
            mediaBoxHeight: mediaBox.height,
            cardWidth: cardRect ? cardRect.width : 0,
            cardHeight: cardRect ? cardRect.height : 0,
            maxVerticalVoidPx,
            maxHorizontalVoidPx,
        };
    });
    const allDecoded = details.every(d => d.decoded);
    const allCardsPositive = details.every(d => d.hasCard && d.cardHeight > 0 && d.cardWidth > 0);
    const maxVerticalVoidPx = details.reduce((m, d) => Math.max(m, d.maxVerticalVoidPx), 0);
    const maxHorizontalVoidPx = details.reduce((m, d) => Math.max(m, d.maxHorizontalVoidPx), 0);
    return { count: details.length, allDecoded, allCardsPositive, maxVerticalVoidPx, maxHorizontalVoidPx, details };
})()"#;

async fn check_decoded_and_void_metrics(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let tile_metrics = ctx.page.eval_json(TILE_METRICS_JS).await?;

    let all_decoded = tile_metrics
        .get("allDecoded")
        .and_then(Value::as_bool)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing allDecoded"))?;
    let all_cards_positive = tile_metrics
        .get("allCardsPositive")
        .and_then(Value::as_bool)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing allCardsPositive"))?;
    let max_vertical_void_px = tile_metrics
        .get("maxVerticalVoidPx")
        .and_then(Value::as_f64)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing maxVerticalVoidPx"))?;
    let max_horizontal_void_px = tile_metrics
        .get("maxHorizontalVoidPx")
        .and_then(Value::as_f64)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing maxHorizontalVoidPx"))?;
    let img_count = tile_metrics
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing count"))?;

    let details_arr = tile_metrics
        .get("details")
        .and_then(Value::as_array)
        .ok_or_else(|| HarnessError::assertion("tile_metrics missing details array"))?;
    let offending: Vec<Value> = details_arr
        .iter()
        .filter(|d| {
            let v = d
                .get("maxVerticalVoidPx")
                .and_then(Value::as_f64)
                .is_none_or(|px| px > 2.0);
            let h = d
                .get("maxHorizontalVoidPx")
                .and_then(Value::as_f64)
                .is_none_or(|px| px > 2.0);
            v || h
        })
        .cloned()
        .collect();

    ctx.check(MeasurementRecord {
        predicate: String::from(
            "All 15 attachment images decoded with positive natural dimensions and positive card bounds",
        ),
        passed: img_count == 15 && all_decoded && all_cards_positive,
        actual: json!({ "count": img_count, "allDecoded": all_decoded, "allCardsPositive": all_cards_positive }),
        diagnostic: false,
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "No attachment card has empty vertical or horizontal dead void exceeding 2px around its image",
        ),
        passed: max_vertical_void_px <= 2.0 && max_horizontal_void_px <= 2.0,
        actual: json!({
            "maxVerticalVoidPx": max_vertical_void_px,
            "maxHorizontalVoidPx": max_horizontal_void_px,
            "offending": offending
        }),
        diagnostic: false,
    });
    Ok(())
}

async fn inspect_and_capture_group(
    ctx: &mut SceneRunContext<'_>,
    spec: &GroupSpec,
    thread_box: crate::measure::LayoutBox,
) -> HarnessResult<()> {
    let img_sel = format!(r#"img[alt="{}"]"#, spec.first_img_alt);
    let img_sel_json = serde_json::to_string(&img_sel)
        .map_err(|err| HarnessError::json("encode group image selector", err))?;
    let scrolled = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const el = document.querySelector({img_sel_json});
                if (!el) return false;
                el.scrollIntoView({{ block: 'center', inline: 'nearest' }});
                return true;
            }})()"
        ))
        .await?;
    if scrolled.as_bool() != Some(true) {
        return Err(HarnessError::assertion(format!(
            "failed to scroll to {} ({img_sel})",
            spec.label
        )));
    }

    let card_sel = format!(r#"button[aria-label^="{}"]"#, spec.prefix);
    let card_boxes = boxes_of(ctx.page, &card_sel).await?;
    ctx.check(MeasurementRecord {
        predicate: format!(
            "{} renders exactly {} attachment card(s)",
            spec.label, spec.expected_count
        ),
        passed: card_boxes.len() == spec.expected_count,
        actual: json!({ "expected": spec.expected_count, "observed": card_boxes.len() }),
        diagnostic: false,
    });
    ctx.check(check_no_overlap(
        format!("{} tiles do not overlap", spec.label),
        &card_boxes,
        0.5,
    ));
    for (idx, b) in card_boxes.iter().enumerate() {
        let horiz_inside = b.x >= thread_box.x - 2.0 && b.right() <= thread_box.right() + 2.0;
        ctx.check(MeasurementRecord {
            predicate: format!(
                "{} tile {idx} fits horizontally inside thread container",
                spec.label
            ),
            passed: horiz_inside,
            actual: json!({ "tile": b, "thread": thread_box }),
            diagnostic: false,
        });
    }

    let group_container_sel = format!(
        r#"div:has(> button[aria-label="Preview {}"])"#,
        spec.first_img_alt
    );
    ctx.capture(spec.checkpoint, Some(&group_container_sel))
        .await
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        ctx.page
            .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/sessions/chat/101")))
            .await?;

        ctx.page
            .wait_for_condition(
                "all 15 attachment images mounted",
                r#"(() => {
                    const text = (document.body && document.body.textContent) || '';
                    const imgs = document.querySelectorAll('img[src*="/attachments/"]');
                    return text.includes('Group 5: five images') && imgs.length === 15;
                })()"#,
                Duration::from_secs(15),
            )
            .await?;

        let eager_ok = ctx
            .page
            .eval_json(
                r#"(() => {
                    for (const img of document.querySelectorAll('img[src*="/attachments/"]')) {
                        img.loading = 'eager';
                    }
                    return true;
                })()"#,
            )
            .await?;
        if eager_ok.as_bool() != Some(true) {
            return Err(HarnessError::assertion(
                "failed to switch attachment images to eager loading",
            ));
        }
        ctx.page
            .wait_for_condition(
                "all 15 attachment images decoded",
                r#"(() => {
                    const imgs = Array.from(document.querySelectorAll('img[src*="/attachments/"]'));
                    return imgs.length === 15 && imgs.every(img => img.complete && img.naturalWidth > 0 && img.naturalHeight > 0);
                })()"#,
                Duration::from_secs(15),
            )
            .await?;
        ctx.page.verify_visible_images_decoded().await?;
        check_decoded_and_void_metrics(ctx).await?;

        let thread_box = box_of(ctx.page, "main").await?;
        for spec in GROUP_SPECS {
            inspect_and_capture_group(ctx, spec, thread_box).await?;
        }

        let scrolled_top = ctx
            .page
            .eval_json(
                r#"(() => {
                    const first = document.querySelector('img[alt="img-1a.png"]');
                    if (!first) return false;
                    first.scrollIntoView({ block: 'start', inline: 'nearest' });
                    return true;
                })()"#,
            )
            .await?;
        if scrolled_top.as_bool() != Some(true) {
            return Err(HarnessError::assertion(
                "failed to scroll thread to top for thread-full viewport capture",
            ));
        }
        ctx.capture("thread-full", None).await?;
        Ok(())
    })
}
