// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::Modality;
use beamshift_contracts::{ManagerBlockDto, ManagerBlockPayloadDto, ModelCapabilitiesDto};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::IconAlertCircle;
use crate::manager::composer::ComposerSignals;
use crate::styles::RimTone;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAttachmentInfo {
    pub media_type: String,
    pub display_name: String,
    pub size_bytes: u64,
    pub is_image: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationMediaSummary {
    pub image_count: u32,
    pub pdf_count: u32,
    pub audio_count: u32,
    pub video_count: u32,
    pub max_image_bytes: u64,
    pub max_pdf_bytes: u64,
    pub has_history_media: bool,
    pub has_staged_media: bool,
}

fn extension_is_any(display_name: &str, exts: &[&str]) -> bool {
    std::path::Path::new(display_name.trim())
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| exts.iter().any(|cand| ext.eq_ignore_ascii_case(cand)))
}

impl ConversationMediaSummary {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.image_count == 0
            && self.pdf_count == 0
            && self.audio_count == 0
            && self.video_count == 0
    }

    pub fn record_attachment(&mut self, item: &MediaAttachmentInfo) -> bool {
        let lower = item.media_type.trim().to_ascii_lowercase();
        let is_pdf = lower == "application/pdf" || extension_is_any(&item.display_name, &["pdf"]);
        let is_audio = lower.starts_with("audio/")
            || (lower.is_empty()
                && extension_is_any(
                    &item.display_name,
                    &["mp3", "wav", "m4a", "ogg", "flac", "aac", "opus"],
                ));
        let is_video = lower.starts_with("video/")
            || (lower.is_empty()
                && extension_is_any(&item.display_name, &["mp4", "webm", "mov", "mkv", "avi"]));

        if item.is_image || lower.starts_with("image/") {
            self.image_count = self.image_count.saturating_add(1);
            self.max_image_bytes = self.max_image_bytes.max(item.size_bytes);
            true
        } else if is_pdf {
            self.pdf_count = self.pdf_count.saturating_add(1);
            self.max_pdf_bytes = self.max_pdf_bytes.max(item.size_bytes);
            true
        } else if is_audio {
            self.audio_count = self.audio_count.saturating_add(1);
            true
        } else if is_video {
            self.video_count = self.video_count.saturating_add(1);
            true
        } else {
            false
        }
    }
}

#[must_use]
pub fn extract_conversation_media_summary(
    blocks: &[ManagerBlockDto],
    staged: &[MediaAttachmentInfo],
) -> ConversationMediaSummary {
    let mut summary = ConversationMediaSummary::default();
    for block in blocks {
        if let ManagerBlockPayloadDto::Attachment { attachment, .. } = &block.payload
            && summary.record_attachment(&MediaAttachmentInfo {
                media_type: attachment.media_type.clone(),
                display_name: attachment.display_name.clone(),
                size_bytes: attachment.size_bytes,
                is_image: attachment.is_image,
            })
        {
            summary.has_history_media = true;
        }
    }
    for item in staged {
        if summary.record_attachment(item) {
            summary.has_staged_media = true;
        }
    }
    summary
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DegradedMediaReason {
    NoVision { image_count: u32 },
    ImageCountLimit { present: u32, max: u32 },
    CombinedMediaLimit { present: u32, max: u32 },
    NoNativePdf { pdf_count: u32 },
    NoNativeAudio { audio_count: u32 },
    NoNativeVideo { video_count: u32 },
    ImageByteLimit { max_bytes: u64 },
    PdfByteLimit { max_bytes: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DegradedMediaNotice {
    pub message: String,
    pub reasons: Vec<DegradedMediaReason>,
}

fn notice_scope_label(media: &ConversationMediaSummary) -> &'static str {
    match (media.has_history_media, media.has_staged_media) {
        (false, true) => "staged media",
        (true, true) => "conversation media",
        _ => "earlier media",
    }
}

#[must_use]
pub fn derive_degraded(
    media: &ConversationMediaSummary,
    capabilities: Option<&ModelCapabilitiesDto>,
    is_native_provider: bool,
) -> Option<DegradedMediaNotice> {
    if media.is_empty() {
        return None;
    }
    let caps = capabilities?;
    let mut reasons = Vec::new();
    let mut parts = Vec::new();

    let supports_vision = caps.supports_vision();
    if media.image_count > 0 && !supports_vision {
        reasons.push(DegradedMediaReason::NoVision {
            image_count: media.image_count,
        });
        parts.push(if media.image_count == 1 {
            String::from("1 image will be sent as text")
        } else {
            format!("{} images will be sent as text", media.image_count)
        });
    } else if media.image_count > 0 {
        if let Some(max_images) = caps.max_images_per_request
            && media.image_count > max_images
        {
            reasons.push(DegradedMediaReason::ImageCountLimit {
                present: media.image_count,
                max: max_images,
            });
            parts.push(format!(
                "only the newest {max_images} of {} images will be sent inline",
                media.image_count
            ));
        }
        if let Some(max_bytes) = caps.max_image_bytes
            && media.max_image_bytes > max_bytes
        {
            reasons.push(DegradedMediaReason::ImageByteLimit { max_bytes });
            parts.push(String::from("oversized images will fall back to text"));
        }
    }

    if is_native_provider {
        let supports_pdf = caps.supports_pdf();
        if media.pdf_count > 0 && !supports_pdf {
            reasons.push(DegradedMediaReason::NoNativePdf {
                pdf_count: media.pdf_count,
            });
            parts.push(if media.pdf_count == 1 {
                String::from("1 PDF will fall back to text")
            } else {
                format!("{} PDFs will fall back to text", media.pdf_count)
            });
        } else if media.pdf_count > 0
            && let Some(max_bytes) = caps.max_pdf_bytes
            && media.max_pdf_bytes > max_bytes
        {
            reasons.push(DegradedMediaReason::PdfByteLimit { max_bytes });
            parts.push(String::from("oversized PDFs will fall back to text"));
        }

        let combined = media.image_count.saturating_add(media.pdf_count);
        if let Some(max_combined) = caps.max_images_and_documents_per_request
            && combined > max_combined
            && (supports_vision || supports_pdf)
        {
            reasons.push(DegradedMediaReason::CombinedMediaLimit {
                present: combined,
                max: max_combined,
            });
            parts.push(format!(
                "only {max_combined} of {combined} media attachments fit inline"
            ));
        }

        if media.audio_count > 0 && !caps.supports_audio() {
            reasons.push(DegradedMediaReason::NoNativeAudio {
                audio_count: media.audio_count,
            });
            parts.push(String::from("audio attachments are not natively supported"));
        }

        if media.video_count > 0 && !caps.input_modalities.contains(&Modality::Video) {
            reasons.push(DegradedMediaReason::NoNativeVideo {
                video_count: media.video_count,
            });
            parts.push(String::from("video attachments are not natively supported"));
        }
    }

    if reasons.is_empty() {
        return None;
    }

    let scope = notice_scope_label(media);
    Some(DegradedMediaNotice {
        message: format!("Selected model degrades {scope}: {}.", parts.join(", ")),
        reasons,
    })
}

#[component]
pub fn ComposerDegradedMediaNotice(
    blocks: Memo<Vec<ManagerBlockDto>>,
    composer: StoredValue<ComposerSignals>,
) -> impl IntoView {
    let notice = Signal::derive(move || {
        let signals = composer.get_value();
        let harness = signals.selected_harness.get()?;
        let model_id = signals.selected_model_id.get();
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (capabilities, is_native_provider) = signals.catalog.with(|cat| {
            let loaded = cat.as_ref()?;
            let caps = loaded
                .models
                .iter()
                .find(|m| m.harness == harness && m.id == trimmed)
                .and_then(|m| m.capabilities.clone())?;
            let is_native = loaded
                .harnesses
                .iter()
                .find(|h| h.id == harness)
                .is_some_and(|h| h.is_native_provider);
            Some((caps, is_native))
        })?;
        let staged: Vec<MediaAttachmentInfo> = signals.attachments.items.with(|items| {
            items
                .iter()
                .map(|item| MediaAttachmentInfo {
                    media_type: item.media_type.clone(),
                    display_name: item.file_name.clone(),
                    size_bytes: item.size_bytes,
                    is_image: item.is_image,
                })
                .collect()
        });
        let media = blocks.with(|list| extract_conversation_media_summary(list, &staged));
        derive_degraded(&media, Some(&capabilities), is_native_provider)
    });
    view! { <DegradedMediaBanner notice=notice /> }
}

#[component]
pub fn DegradedMediaBanner(notice: Signal<Option<DegradedMediaNotice>>) -> impl IntoView {
    view! {
        <Show when=move || notice.with(Option::is_some)>
            <div class="px-3 pt-2 pb-0">
                <div
                    role="status"
                    class="bs-rim-left flex items-center gap-2 px-2.5 py-1.5 rounded-[9px] text-[12px] leading-[1.35] text-warn"
                    data-tone=RimTone::Warn.as_data_tone()
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    <IconAlertCircle class="!w-3.5 !h-3.5 flex-none" />
                    <span class="min-w-0 break-words">
                        {move || notice.with(|n| n.as_ref().map(|item| item.message.clone()).unwrap_or_default())}
                    </span>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use beamshift_contracts::ModelCapabilitiesDto;
    use beamshift_contracts::llm::{CapabilityFeature, Modality, RequestKind};

    use super::{
        ConversationMediaSummary, DegradedMediaReason, MediaAttachmentInfo, derive_degraded,
        extract_conversation_media_summary,
    };

    fn text_only_caps() -> ModelCapabilitiesDto {
        ModelCapabilitiesDto {
            input_modalities: BTreeSet::from([Modality::Text]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            ..ModelCapabilitiesDto::default()
        }
    }

    fn full_multimodal_caps() -> ModelCapabilitiesDto {
        ModelCapabilitiesDto {
            input_modalities: BTreeSet::from([
                Modality::Text,
                Modality::Image,
                Modality::Document,
                Modality::Audio,
                Modality::Video,
            ]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            features: BTreeSet::from([CapabilityFeature::NativePdf]),
            max_images_per_request: Some(20),
            ..ModelCapabilitiesDto::default()
        }
    }

    #[test]
    fn derive_degraded_triggers_on_missing_capabilities_and_clears_on_capable_model() {
        let mut media = ConversationMediaSummary::default();
        assert!(media.record_attachment(&MediaAttachmentInfo {
            media_type: String::from("image/png"),
            display_name: String::from("shot.png"),
            size_bytes: 512_000,
            is_image: true,
        }));
        assert!(media.record_attachment(&MediaAttachmentInfo {
            media_type: String::from("application/pdf"),
            display_name: String::from("spec.pdf"),
            size_bytes: 1_024_000,
            is_image: false,
        }));
        assert!(media.record_attachment(&MediaAttachmentInfo {
            media_type: String::from("video/mp4"),
            display_name: String::from("clip.mp4"),
            size_bytes: 2_048_000,
            is_image: false,
        }));
        media.has_history_media = true;

        let text_only = text_only_caps();
        let notice = derive_degraded(&media, Some(&text_only), true);
        assert!(notice.is_some());
        if let Some(n) = notice {
            assert!(
                n.reasons
                    .contains(&DegradedMediaReason::NoVision { image_count: 1 })
            );
            assert!(
                n.reasons
                    .contains(&DegradedMediaReason::NoNativePdf { pdf_count: 1 })
            );
            assert!(
                n.reasons
                    .contains(&DegradedMediaReason::NoNativeVideo { video_count: 1 })
            );
            assert!(!n.message.contains('—'));
            assert!(!n.message.contains(';'));
        }

        let capable = full_multimodal_caps();
        assert_eq!(derive_degraded(&media, Some(&capable), true), None);
    }

    #[test]
    fn staged_only_wording_and_cli_harness_non_image_handling() {
        let staged = vec![
            MediaAttachmentInfo {
                media_type: String::from("application/pdf"),
                display_name: String::from("brief.pdf"),
                size_bytes: 100_000,
                is_image: false,
            },
            MediaAttachmentInfo {
                media_type: String::from("audio/mpeg"),
                display_name: String::from("memo.mp3"),
                size_bytes: 50_000,
                is_image: false,
            },
        ];
        let media = extract_conversation_media_summary(&[], &staged);
        assert!(media.has_staged_media && !media.has_history_media);

        let cli_caps = ModelCapabilitiesDto::default_cli_harness(true);
        assert_eq!(derive_degraded(&media, Some(&cli_caps), false), None);

        let text_only = text_only_caps();
        let native_notice = derive_degraded(&media, Some(&text_only), true);
        assert!(native_notice.is_some());
        if let Some(n) = native_notice {
            assert!(n.message.contains("staged media"));
            assert!(!n.message.contains("earlier media"));
        }
    }

    #[test]
    fn derive_degraded_detects_image_count_limit_and_clears_when_limit_raised() {
        let mut media = ConversationMediaSummary::default();
        for idx in 0..5 {
            assert!(media.record_attachment(&MediaAttachmentInfo {
                media_type: String::from("image/jpeg"),
                display_name: format!("img-{idx}.jpg"),
                size_bytes: 200_000,
                is_image: true,
            }));
        }

        let mut capped = full_multimodal_caps();
        capped.max_images_per_request = Some(3);
        let notice = derive_degraded(&media, Some(&capped), true);
        assert!(notice.is_some());
        if let Some(n) = notice {
            assert_eq!(
                n.reasons,
                vec![DegradedMediaReason::ImageCountLimit { present: 5, max: 3 }]
            );
        }

        let higher = full_multimodal_caps();
        assert_eq!(derive_degraded(&media, Some(&higher), true), None);
    }
}
