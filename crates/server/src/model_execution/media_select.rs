// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{Modality, ModelCapabilities};
use beamshift_core::ledger::ConversationId;
use beamshift_ledger::projection::{ContentPart, InlineMedia, NeutralMessage};

use super::media::{
    FallbackInput, MAX_INLINE_MEDIA_BYTES, MediaDemotionReason, MediaFallbackCache, MediaObjectKey,
    MediaReferenceStat, MediaResolveError, MediaTransportResolver,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaSelectionSummary {
    pub selected_images: u32,
    pub selected_documents: u32,
    pub selected_other: u32,
    pub selected_bytes: u64,
    pub demoted_count: u32,
}

#[derive(Default)]
struct SelectionCursor {
    summary: MediaSelectionSummary,
    byte_budget_exhausted: bool,
}

enum MediaSlotDisposition {
    KeepInline(InlineMedia),
    Demote {
        key: MediaObjectKey,
        display_name: String,
        media_type: String,
        size_bytes: u64,
        modality: Modality,
        reason: MediaDemotionReason,
        inline_bytes: Option<Vec<u8>>,
    },
}

fn is_pdf_media(media_type: &str, modality: Modality) -> bool {
    modality == Modality::Document && media_type.trim().eq_ignore_ascii_case("application/pdf")
}

fn is_text_media_type(media_type: &str) -> bool {
    media_type.trim().to_ascii_lowercase().starts_with("text/")
}

fn effective_max_read_bytes(
    capabilities: &ModelCapabilities,
    modality: Modality,
    media_type: &str,
    summary: &MediaSelectionSummary,
) -> u64 {
    let mut cap = MAX_INLINE_MEDIA_BYTES;
    if modality == Modality::Image
        && let Some(limit) = capabilities.max_image_bytes
    {
        cap = cap.min(limit);
    }
    if is_pdf_media(media_type, modality)
        && let Some(limit) = capabilities.max_pdf_bytes
    {
        cap = cap.min(limit);
    }
    if let Some(max_total) = capabilities.max_request_media_bytes {
        cap = cap.min(max_total.saturating_sub(summary.selected_bytes));
    }
    cap
}

fn check_media_eligibility(
    capabilities: &ModelCapabilities,
    modality: Modality,
    media_type: &str,
    size_bytes: u64,
    cursor: &SelectionCursor,
) -> Result<(), MediaDemotionReason> {
    if modality == Modality::Document && !is_pdf_media(media_type, modality) {
        return Err(MediaDemotionReason::UnsupportedModality);
    }
    if modality == Modality::Text && !is_text_media_type(media_type) {
        return Err(MediaDemotionReason::UnsupportedModality);
    }
    if !capabilities.input_modalities.contains(&modality) {
        return Err(MediaDemotionReason::UnsupportedModality);
    }
    if is_pdf_media(media_type, modality) && !capabilities.supports_native_pdf() {
        return Err(MediaDemotionReason::UnsupportedNativePdf);
    }
    if size_bytes > MAX_INLINE_MEDIA_BYTES {
        return Err(MediaDemotionReason::ExceedsItemByteLimit);
    }
    if modality == Modality::Image
        && let Some(max_bytes) = capabilities.max_image_bytes
        && size_bytes > max_bytes
    {
        return Err(MediaDemotionReason::ExceedsItemByteLimit);
    }
    if is_pdf_media(media_type, modality)
        && let Some(max_bytes) = capabilities.max_pdf_bytes
        && size_bytes > max_bytes
    {
        return Err(MediaDemotionReason::ExceedsItemByteLimit);
    }
    if modality == Modality::Image
        && let Some(max_images) = capabilities.max_images_per_request
        && cursor.summary.selected_images >= max_images
    {
        return Err(MediaDemotionReason::ExceedsImageCountLimit);
    }
    if matches!(modality, Modality::Image | Modality::Document)
        && let Some(max_combined) = capabilities.max_images_and_documents_per_request
        && cursor
            .summary
            .selected_images
            .saturating_add(cursor.summary.selected_documents)
            >= max_combined
    {
        return Err(MediaDemotionReason::ExceedsCombinedMediaLimit);
    }
    if cursor.byte_budget_exhausted {
        return Err(MediaDemotionReason::ExceedsRequestByteBudget);
    }
    if let Some(max_total) = capabilities.max_request_media_bytes
        && cursor.summary.selected_bytes.saturating_add(size_bytes) > max_total
    {
        return Err(MediaDemotionReason::ExceedsRequestByteBudget);
    }
    Ok(())
}

fn record_selected(summary: &mut MediaSelectionSummary, modality: Modality, size_bytes: u64) {
    match modality {
        Modality::Image => summary.selected_images = summary.selected_images.saturating_add(1),
        Modality::Document => {
            summary.selected_documents = summary.selected_documents.saturating_add(1);
        }
        Modality::Text | Modality::Audio | Modality::Video | Modality::Vector => {
            summary.selected_other = summary.selected_other.saturating_add(1);
        }
    }
    summary.selected_bytes = summary.selected_bytes.saturating_add(size_bytes);
}

fn mark_reason_effects(cursor: &mut SelectionCursor, reason: MediaDemotionReason) {
    if reason == MediaDemotionReason::ExceedsRequestByteBudget {
        cursor.byte_budget_exhausted = true;
    }
}

fn fallback_stat(
    reference: &beamshift_ledger::projection::MediaReference,
    resolver: &dyn MediaTransportResolver,
) -> MediaReferenceStat {
    resolver
        .stat_reference(reference)
        .unwrap_or(MediaReferenceStat {
            size_bytes: reference.size_bytes,
            modified_ns: None,
        })
}

fn demote_reference(
    conversation_id: ConversationId,
    reference: &beamshift_ledger::projection::MediaReference,
    stat: MediaReferenceStat,
    size_bytes: u64,
    reason: MediaDemotionReason,
    inline_bytes: Option<Vec<u8>>,
    cursor: &mut SelectionCursor,
) -> MediaSlotDisposition {
    mark_reason_effects(cursor, reason);
    let key = MediaObjectKey::for_reference(conversation_id, &reference.storage_name, stat, reason);
    MediaSlotDisposition::Demote {
        key,
        display_name: reference.display_name.clone(),
        media_type: reference.media_type.clone(),
        size_bytes,
        modality: reference.modality,
        reason,
        inline_bytes,
    }
}

fn evaluate_reference_part(
    conversation_id: ConversationId,
    reference: &beamshift_ledger::projection::MediaReference,
    capabilities: &ModelCapabilities,
    resolver: &dyn MediaTransportResolver,
    cursor: &mut SelectionCursor,
) -> MediaSlotDisposition {
    let pre_stat = fallback_stat(reference, resolver);
    let effective_pre_size = pre_stat.size_bytes.max(reference.size_bytes);
    if let Err(reason) = check_media_eligibility(
        capabilities,
        reference.modality,
        &reference.media_type,
        effective_pre_size,
        cursor,
    ) {
        return demote_reference(
            conversation_id,
            reference,
            pre_stat,
            pre_stat.size_bytes,
            reason,
            None,
            cursor,
        );
    }

    let max_read = effective_max_read_bytes(
        capabilities,
        reference.modality,
        &reference.media_type,
        &cursor.summary,
    );
    match resolver.resolve_reference(reference, max_read) {
        Ok(loaded) => {
            let actual_len = u64::try_from(loaded.bytes.len()).unwrap_or(u64::MAX);
            if let Err(reason) = check_media_eligibility(
                capabilities,
                reference.modality,
                &reference.media_type,
                actual_len,
                cursor,
            ) {
                return demote_reference(
                    conversation_id,
                    reference,
                    loaded.stat,
                    actual_len,
                    reason,
                    Some(loaded.bytes),
                    cursor,
                );
            }
            record_selected(&mut cursor.summary, reference.modality, actual_len);
            MediaSlotDisposition::KeepInline(InlineMedia {
                media_type: reference.media_type.clone(),
                data: loaded.bytes,
                display_name: Some(reference.display_name.clone()),
                modality: reference.modality,
            })
        }
        Err(MediaResolveError::TooLarge {
            actual_bytes, stat, ..
        }) => {
            let reason = check_media_eligibility(
                capabilities,
                reference.modality,
                &reference.media_type,
                actual_bytes,
                cursor,
            )
            .err()
            .unwrap_or(MediaDemotionReason::ExceedsItemByteLimit);
            demote_reference(
                conversation_id,
                reference,
                stat,
                actual_bytes,
                reason,
                None,
                cursor,
            )
        }
        Err(_) => demote_reference(
            conversation_id,
            reference,
            pre_stat,
            reference.size_bytes,
            MediaDemotionReason::UnreadableReference,
            None,
            cursor,
        ),
    }
}

fn evaluate_media_part(
    conversation_id: ConversationId,
    part: &ContentPart,
    capabilities: &ModelCapabilities,
    resolver: &dyn MediaTransportResolver,
    cursor: &mut SelectionCursor,
) -> Option<MediaSlotDisposition> {
    match part {
        ContentPart::MediaReference(reference) => Some(evaluate_reference_part(
            conversation_id,
            reference,
            capabilities,
            resolver,
            cursor,
        )),
        ContentPart::InlineMedia(inline) => {
            let size_bytes = u64::try_from(inline.data.len()).unwrap_or(u64::MAX);
            match check_media_eligibility(
                capabilities,
                inline.modality,
                &inline.media_type,
                size_bytes,
                cursor,
            ) {
                Ok(()) => {
                    record_selected(&mut cursor.summary, inline.modality, size_bytes);
                    Some(MediaSlotDisposition::KeepInline(inline.clone()))
                }
                Err(reason) => {
                    mark_reason_effects(cursor, reason);
                    Some(MediaSlotDisposition::Demote {
                        key: MediaObjectKey::for_inline(
                            conversation_id,
                            &inline.media_type,
                            &inline.data,
                            reason,
                        ),
                        display_name: inline
                            .display_name
                            .clone()
                            .unwrap_or_else(|| String::from("inline-media")),
                        media_type: inline.media_type.clone(),
                        size_bytes,
                        modality: inline.modality,
                        reason,
                        inline_bytes: Some(inline.data.clone()),
                    })
                }
            }
        }
        ContentPart::Text(_)
        | ContentPart::ToolUse { .. }
        | ContentPart::ToolResult { .. }
        | ContentPart::ReasoningPart(_) => None,
    }
}

pub fn select_native_media(
    conversation_id: ConversationId,
    messages: &mut [NeutralMessage],
    capabilities: &ModelCapabilities,
    resolver: &dyn MediaTransportResolver,
    cache: &MediaFallbackCache,
) -> MediaSelectionSummary {
    let mut cursor = SelectionCursor::default();
    let mut positions: Vec<(usize, usize)> = Vec::new();
    for (msg_idx, msg) in messages.iter().enumerate() {
        for (part_idx, part) in msg.parts.iter().enumerate() {
            if matches!(
                part,
                ContentPart::MediaReference(_) | ContentPart::InlineMedia(_)
            ) {
                positions.push((msg_idx, part_idx));
            }
        }
    }

    for (msg_idx, part_idx) in positions.into_iter().rev() {
        let Some(disposition) = evaluate_media_part(
            conversation_id,
            &messages[msg_idx].parts[part_idx],
            capabilities,
            resolver,
            &mut cursor,
        ) else {
            continue;
        };
        match disposition {
            MediaSlotDisposition::KeepInline(inline) => {
                messages[msg_idx].parts[part_idx] = ContentPart::InlineMedia(inline);
            }
            MediaSlotDisposition::Demote {
                key,
                display_name,
                media_type,
                size_bytes,
                modality,
                reason,
                inline_bytes,
            } => {
                cursor.summary.demoted_count = cursor.summary.demoted_count.saturating_add(1);
                let fallback = if reason.is_cacheable()
                    && let Some(cached) = cache.get(&key)
                {
                    cached
                } else {
                    let generated = resolver.build_fallback(&FallbackInput {
                        object_key: &key.object_key,
                        display_name: &display_name,
                        media_type: &media_type,
                        size_bytes,
                        modality,
                        reason,
                        inline_bytes: inline_bytes.as_deref(),
                    });
                    if reason.is_cacheable() {
                        cache.insert(key, generated.clone());
                    }
                    generated
                };
                messages[msg_idx].parts[part_idx] = ContentPart::Text(fallback);
            }
        }
    }

    cursor.summary
}
