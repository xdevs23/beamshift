// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fs;

use beamshift_contracts::llm::{Modality, ModelCapabilities, ReasoningOrigin};
use beamshift_core::ledger::{Block, BlockId, BlockPayload, ConversationId, RenderVersion, Role};
use beamshift_ledger::projection::{ContentPart, InlineMedia, MediaReference, NeutralMessage};

use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::model_execution::frontier::assert_forward_frontier_clean;
use crate::model_execution::media::{
    MAX_TEXT_FALLBACK_BYTES, MediaDemotionReason, MediaFallbackCache, MediaObjectKey,
    MediaReferenceStat, WorkspaceMediaTransportResolver,
};
use crate::model_execution::media_select::select_native_media;
use crate::model_execution::projection::{fold_native_history, modality_for_media_type};

use super::turn_loop_tests::TempDir;

fn text_only_caps() -> ModelCapabilities {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities.extend([Modality::Text]);
    caps
}

#[test]
fn media_cache_isolates_conversations_and_reasons_and_skips_unreadable()
-> Result<(), Box<dyn Error>> {
    let dir_a = TempDir::new("media-iso-a")?;
    let dir_b = TempDir::new("media-iso-b")?;
    fs::create_dir_all(dir_a.path.join(WORKSPACE_ATTACHMENTS_DIR))?;
    fs::create_dir_all(dir_b.path.join(WORKSPACE_ATTACHMENTS_DIR))?;
    fs::write(
        dir_a.path.join(WORKSPACE_ATTACHMENTS_DIR).join("notes.txt"),
        b"SECRET_FROM_CONV_A",
    )?;
    fs::write(
        dir_b.path.join(WORKSPACE_ATTACHMENTS_DIR).join("notes.txt"),
        b"SECRET_FROM_CONV_B",
    )?;

    let cache = MediaFallbackCache::default();
    let conv_a = ConversationId::new(101);
    let conv_b = ConversationId::new(202);
    let mut caps = text_only_caps();
    caps.max_request_media_bytes = Some(4);

    let make_msg = || {
        vec![NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::MediaReference(MediaReference {
                storage_name: String::from("notes.txt"),
                display_name: String::from("notes.txt"),
                media_type: String::from("text/plain"),
                size_bytes: 18,
                modality: Modality::Text,
            })],
        }]
    };

    let resolver_a = WorkspaceMediaTransportResolver::new(Some(dir_a.path.clone()));
    let resolver_b = WorkspaceMediaTransportResolver::new(Some(dir_b.path.clone()));
    let mut msgs_a = make_msg();
    let mut msgs_b = make_msg();
    let sum_a = select_native_media(conv_a, &mut msgs_a, &caps, &resolver_a, &cache);
    let sum_b = select_native_media(conv_b, &mut msgs_b, &caps, &resolver_b, &cache);
    assert_eq!(sum_a.demoted_count, 1);
    assert_eq!(sum_b.demoted_count, 1);

    let ContentPart::Text(ref text_a) = msgs_a[0].parts[0] else {
        return Err("expected text fallback for conv A".into());
    };
    let ContentPart::Text(ref text_b) = msgs_b[0].parts[0] else {
        return Err("expected text fallback for conv B".into());
    };
    assert!(text_a.contains("SECRET_FROM_CONV_A"));
    assert!(!text_a.contains("SECRET_FROM_CONV_B"));
    assert!(text_b.contains("SECRET_FROM_CONV_B"));
    assert!(!text_b.contains("SECRET_FROM_CONV_A"));

    let stat = MediaReferenceStat {
        size_bytes: 18,
        modified_ns: Some(12345),
    };
    let key_count = MediaObjectKey::for_reference(
        conv_a,
        "img.png",
        stat,
        MediaDemotionReason::ExceedsImageCountLimit,
    );
    let key_size = MediaObjectKey::for_reference(
        conv_a,
        "img.png",
        stat,
        MediaDemotionReason::ExceedsItemByteLimit,
    );
    let key_b = MediaObjectKey::for_reference(
        conv_b,
        "img.png",
        stat,
        MediaDemotionReason::ExceedsImageCountLimit,
    );
    cache.insert(key_count.clone(), String::from("count-limit"));
    cache.insert(key_b.clone(), String::from("conv-b-entry"));
    assert!(cache.get(&key_size).is_none());

    let unreadable_key = MediaObjectKey::for_reference(
        conv_a,
        "missing.png",
        stat,
        MediaDemotionReason::UnreadableReference,
    );
    cache.insert(unreadable_key.clone(), String::from("must-not-cache"));
    assert!(cache.get(&unreadable_key).is_none());

    cache.forget_conversation(conv_a);
    assert!(cache.get(&key_count).is_none());
    assert!(cache.get(&key_b).is_some());
    cache.forget_conversation(conv_b);
    assert!(cache.get(&key_b).is_none());
    Ok(())
}

#[test]
fn utf8_truncation_binary_demotion_and_strict_prefix_byte_budget() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("media-utf8-budget")?;
    let att_dir = dir.path.join(WORKSPACE_ATTACHMENTS_DIR);
    fs::create_dir_all(&att_dir)?;
    let mut big_utf8 = String::with_capacity(MAX_TEXT_FALLBACK_BYTES + 128);
    big_utf8.push_str(&"a".repeat(MAX_TEXT_FALLBACK_BYTES - 1));
    big_utf8.push('€');
    big_utf8.push_str("trailing");
    fs::write(att_dir.join("utf8.txt"), big_utf8.as_bytes())?;
    fs::write(att_dir.join("archive.zip"), b"PK\x03\x04binary-zip-bytes")?;

    assert_eq!(
        modality_for_media_type("application/zip"),
        Modality::Document
    );
    assert_eq!(
        modality_for_media_type("application/octet-stream"),
        Modality::Document
    );

    let resolver = WorkspaceMediaTransportResolver::new(Some(dir.path.clone()));
    let cache = MediaFallbackCache::default();
    let conv_id = ConversationId::new(1);
    let mut caps = text_only_caps();
    caps.input_modalities
        .extend([Modality::Image, Modality::Document]);
    caps.max_request_media_bytes = Some(10);

    let mut msgs = vec![NeutralMessage {
        role: Role::User,
        parts: vec![
            ContentPart::MediaReference(MediaReference {
                storage_name: String::from("utf8.txt"),
                display_name: String::from("utf8.txt"),
                media_type: String::from("text/plain"),
                size_bytes: u64::try_from(big_utf8.len()).unwrap_or(u64::MAX),
                modality: Modality::Text,
            }),
            ContentPart::MediaReference(MediaReference {
                storage_name: String::from("archive.zip"),
                display_name: String::from("archive.zip"),
                media_type: String::from("application/zip"),
                size_bytes: 20,
                modality: modality_for_media_type("application/zip"),
            }),
            ContentPart::InlineMedia(InlineMedia {
                media_type: String::from("image/png"),
                data: vec![1; 1],
                display_name: Some(String::from("oldest-tiny.png")),
                modality: Modality::Image,
            }),
            ContentPart::InlineMedia(InlineMedia {
                media_type: String::from("image/png"),
                data: vec![2; 5],
                display_name: Some(String::from("mid-over.png")),
                modality: Modality::Image,
            }),
            ContentPart::InlineMedia(InlineMedia {
                media_type: String::from("image/png"),
                data: vec![3; 8],
                display_name: Some(String::from("newest-kept.png")),
                modality: Modality::Image,
            }),
        ],
    }];

    let summary = select_native_media(conv_id, &mut msgs, &caps, &resolver, &cache);
    assert_eq!(summary.selected_images, 1);
    assert_eq!(summary.selected_bytes, 8);
    assert_eq!(summary.demoted_count, 4);

    let ContentPart::Text(ref utf8_fallback) = msgs[0].parts[0] else {
        return Err("expected truncated UTF-8 text fallback".into());
    };
    assert!(utf8_fallback.contains("[Attachment text fallback: utf8.txt"));
    assert!(utf8_fallback.contains("[truncated]"));

    let ContentPart::Text(ref zip_fallback) = msgs[0].parts[1] else {
        return Err("expected zip binary attachment to be demoted".into());
    };
    assert!(zip_fallback.contains("Demoted document attachment: archive.zip"));

    assert!(matches!(msgs[0].parts[2], ContentPart::Text(_)));
    assert!(matches!(msgs[0].parts[3], ContentPart::Text(_)));
    assert!(matches!(msgs[0].parts[4], ContentPart::InlineMedia(_)));
    Ok(())
}

#[test]
fn interleaved_steering_is_reordered_after_tool_results_and_frontier_checks_adjacency()
-> Result<(), Box<dyn Error>> {
    let origin = ReasoningOrigin::try_new("mock-prov", "model-1")?;
    let blocks = vec![
        Block {
            id: BlockId::new(1),
            frontend_visible: true,
            created_at: 1,
            payload: BlockPayload::ToolCall {
                call_id: String::from("c1"),
                name: String::from("board_get_overview"),
                input: String::from("{}"),
                interactive: false,
            },
        },
        Block {
            id: BlockId::new(2),
            frontend_visible: true,
            created_at: 2,
            payload: BlockPayload::Text {
                role: Role::User,
                content: String::from("steering while tool runs"),
                queued_from: None,
            },
        },
        Block {
            id: BlockId::new(3),
            frontend_visible: true,
            created_at: 3,
            payload: BlockPayload::ToolResult {
                call_id: String::from("c1"),
                source_block_id: BlockId::new(1),
                content: String::from("ok"),
                render_version: RenderVersion::new(1),
            },
        },
    ];

    let folded = fold_native_history(&blocks, &HashMap::new(), &HashMap::new(), &origin);
    assert_eq!(folded.messages.len(), 3);
    assert_eq!(folded.messages[0].role, Role::Assistant);
    assert_eq!(folded.messages[1].role, Role::Tool);
    assert_eq!(folded.messages[2].role, Role::User);
    assert!(assert_forward_frontier_clean(&folded.messages).is_ok());

    let broken = vec![
        NeutralMessage {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolUse {
                call_id: String::from("c1"),
                name: String::from("t"),
                input: String::from("{}"),
            }],
        },
        NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(String::from("gap"))],
        },
        NeutralMessage {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: String::from("c1"),
                content: String::from("ok"),
                is_error: false,
            }],
        },
    ];
    assert!(assert_forward_frontier_clean(&broken).is_err());
    Ok(())
}
