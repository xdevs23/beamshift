// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{Modality, ModelCapabilities};
use beamshift_ledger::projection::{ContentPart, InlineMedia, NeutralMessage};

use super::media::{
    FallbackInput, MediaDemotionReason, MediaFallbackCache, MediaObjectKey, MediaTransportResolver,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaSelectionSummary {
    pub selected_images: u32,
    pub selected_documents: u32,
    pub selected_other: u32,
    pub selected_bytes: u64,
    pub demoted_count: u32,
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
    modality == Modality::Document && media_type.eq_ignore_ascii_case("application/pdf")
}

fn check_media_eligibility(
    capabilities: &ModelCapabilities,
    modality: Modality,
    media_type: &str,
    size_bytes: u64,
    summary: &MediaSelectionSummary,
) -> Result<(), MediaDemotionReason> {
    if !capabilities.input_modalities.contains(&modality) {
        return Err(MediaDemotionReason::UnsupportedModality);
    }
    if is_pdf_media(media_type, modality) && !capabilities.supports_native_pdf() {
        return Err(MediaDemotionReason::UnsupportedNativePdf);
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
        && summary.selected_images >= max_images
    {
        return Err(MediaDemotionReason::ExceedsImageCountLimit);
    }
    if matches!(modality, Modality::Image | Modality::Document)
        && let Some(max_combined) = capabilities.max_images_and_documents_per_request
        && summary
            .selected_images
            .saturating_add(summary.selected_documents)
            >= max_combined
    {
        return Err(MediaDemotionReason::ExceedsCombinedMediaLimit);
    }
    if let Some(max_total) = capabilities.max_request_media_bytes
        && summary.selected_bytes.saturating_add(size_bytes) > max_total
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

fn evaluate_media_part(
    part: &ContentPart,
    capabilities: &ModelCapabilities,
    resolver: &dyn MediaTransportResolver,
    summary: &mut MediaSelectionSummary,
) -> Option<MediaSlotDisposition> {
    match part {
        ContentPart::MediaReference(reference) => {
            let key = MediaObjectKey::for_reference(&reference.storage_name);
            if let Err(reason) = check_media_eligibility(
                capabilities,
                reference.modality,
                &reference.media_type,
                reference.size_bytes,
                summary,
            ) {
                return Some(MediaSlotDisposition::Demote {
                    key,
                    display_name: reference.display_name.clone(),
                    media_type: reference.media_type.clone(),
                    size_bytes: reference.size_bytes,
                    modality: reference.modality,
                    reason,
                    inline_bytes: None,
                });
            }
            match resolver.resolve_reference(reference) {
                Ok(bytes) => {
                    let actual_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    if let Err(reason) = check_media_eligibility(
                        capabilities,
                        reference.modality,
                        &reference.media_type,
                        actual_len,
                        summary,
                    ) {
                        return Some(MediaSlotDisposition::Demote {
                            key,
                            display_name: reference.display_name.clone(),
                            media_type: reference.media_type.clone(),
                            size_bytes: actual_len,
                            modality: reference.modality,
                            reason,
                            inline_bytes: Some(bytes),
                        });
                    }
                    record_selected(summary, reference.modality, actual_len);
                    Some(MediaSlotDisposition::KeepInline(InlineMedia {
                        media_type: reference.media_type.clone(),
                        data: bytes,
                        display_name: Some(reference.display_name.clone()),
                        modality: reference.modality,
                    }))
                }
                Err(_) => Some(MediaSlotDisposition::Demote {
                    key,
                    display_name: reference.display_name.clone(),
                    media_type: reference.media_type.clone(),
                    size_bytes: reference.size_bytes,
                    modality: reference.modality,
                    reason: MediaDemotionReason::UnreadableReference,
                    inline_bytes: None,
                }),
            }
        }
        ContentPart::InlineMedia(inline) => {
            let size_bytes = u64::try_from(inline.data.len()).unwrap_or(u64::MAX);
            match check_media_eligibility(
                capabilities,
                inline.modality,
                &inline.media_type,
                size_bytes,
                summary,
            ) {
                Ok(()) => {
                    record_selected(summary, inline.modality, size_bytes);
                    Some(MediaSlotDisposition::KeepInline(inline.clone()))
                }
                Err(reason) => Some(MediaSlotDisposition::Demote {
                    key: MediaObjectKey::for_inline(&inline.media_type, &inline.data),
                    display_name: inline
                        .display_name
                        .clone()
                        .unwrap_or_else(|| String::from("inline-media")),
                    media_type: inline.media_type.clone(),
                    size_bytes,
                    modality: inline.modality,
                    reason,
                    inline_bytes: Some(inline.data.clone()),
                }),
            }
        }
        ContentPart::Text(_)
        | ContentPart::ToolUse { .. }
        | ContentPart::ToolResult { .. }
        | ContentPart::ReasoningPart(_) => None,
    }
}

pub fn select_native_media(
    messages: &mut [NeutralMessage],
    capabilities: &ModelCapabilities,
    resolver: &dyn MediaTransportResolver,
    cache: &MediaFallbackCache,
) -> MediaSelectionSummary {
    let mut summary = MediaSelectionSummary::default();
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
            &messages[msg_idx].parts[part_idx],
            capabilities,
            resolver,
            &mut summary,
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
                summary.demoted_count = summary.demoted_count.saturating_add(1);
                let fallback = if let Some(cached) = cache.get(&key) {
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
                    cache.insert(key, generated.clone());
                    generated
                };
                messages[msg_idx].parts[part_idx] = ContentPart::Text(fallback);
            }
        }
    }

    summary
}
