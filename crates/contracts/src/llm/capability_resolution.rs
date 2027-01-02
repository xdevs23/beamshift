// SPDX-License-Identifier: AGPL-3.0-only

use super::capabilities::{
    CapabilityFeature, CapabilitySource, CapabilitySources, CatalogCapabilityRecord,
    DeclaredCapabilities, LearnedCapabilityLimits, MessageTextLimit, ModelCapabilities,
    ResolvedCapabilities, TextUnit,
};
use super::modality::WireFormat;

fn apply_limit_override<T: Copy>(
    target: &mut Option<T>,
    source: &mut Option<CapabilitySource>,
    incoming: Option<T>,
    layer: CapabilitySource,
) {
    if let Some(value) = incoming {
        *target = Some(value);
        *source = Some(layer);
    }
}

fn tighten_limit<T: Copy + Ord>(
    target: &mut Option<T>,
    source: &mut Option<CapabilitySource>,
    learned: Option<T>,
) {
    if let Some(candidate) = learned {
        match *target {
            Some(current) if candidate >= current => {}
            Some(_) | None => {
                *target = Some(candidate);
                *source = Some(CapabilitySource::Learned);
            }
        }
    }
}

const fn is_tighter_text_limit(current: MessageTextLimit, candidate: MessageTextLimit) -> bool {
    match (current.unit, candidate.unit) {
        (TextUnit::Characters, TextUnit::Characters)
        | (TextUnit::Bytes, TextUnit::Bytes)
        | (TextUnit::Tokens, TextUnit::Tokens) => candidate.value < current.value,
        (TextUnit::Characters, TextUnit::Bytes) => candidate.value <= current.value,
        (TextUnit::Characters, TextUnit::Tokens)
        | (TextUnit::Bytes, TextUnit::Characters | TextUnit::Tokens)
        | (TextUnit::Tokens, TextUnit::Characters | TextUnit::Bytes) => false,
    }
}

fn tighten_text_limit(
    target: &mut Option<MessageTextLimit>,
    source: &mut Option<CapabilitySource>,
    learned: Option<MessageTextLimit>,
) {
    if let Some(candidate) = learned {
        match *target {
            None => {
                *target = Some(candidate);
                *source = Some(CapabilitySource::Learned);
            }
            Some(current) if is_tighter_text_limit(current, candidate) => {
                *target = Some(candidate);
                *source = Some(CapabilitySource::Learned);
            }
            Some(_) => {}
        }
    }
}

fn apply_declared_sets_and_features(
    capabilities: &mut ModelCapabilities,
    sources: &mut CapabilitySources,
    declared: &DeclaredCapabilities,
) {
    if let Some(ref set) = declared.input_modalities {
        capabilities.input_modalities.clone_from(set);
        sources.input_modalities = CapabilitySource::Declared;
    }
    if let Some(ref set) = declared.output_modalities {
        capabilities.output_modalities.clone_from(set);
        sources.output_modalities = CapabilitySource::Declared;
    }
    if let Some(ref set) = declared.request_kinds {
        capabilities.request_kinds.clone_from(set);
        sources.request_kinds = CapabilitySource::Declared;
    }
    if let Some(ref set) = declared.supported_wire_formats {
        capabilities.supported_wire_formats.clone_from(set);
        sources.supported_wire_formats = CapabilitySource::Declared;
    }
    if let Some(ref set) = declared.specializations {
        capabilities.specializations.clone_from(set);
        sources.specializations = CapabilitySource::Declared;
    }
    let feature_overrides = [
        (
            CapabilityFeature::ToolCalls,
            declared.supports_tool_calls,
            &mut sources.supports_tool_calls,
        ),
        (
            CapabilityFeature::StructuredOutput,
            declared.supports_structured_output,
            &mut sources.supports_structured_output,
        ),
        (
            CapabilityFeature::Reasoning,
            declared.supports_reasoning,
            &mut sources.supports_reasoning,
        ),
        (
            CapabilityFeature::NativePdf,
            declared.supports_native_pdf,
            &mut sources.supports_native_pdf,
        ),
        (
            CapabilityFeature::PromptCaching,
            declared.supports_prompt_caching,
            &mut sources.supports_prompt_caching,
        ),
    ];
    for (feature, maybe_value, source_slot) in feature_overrides {
        if let Some(value) = maybe_value {
            capabilities.set_feature(feature, value);
            *source_slot = CapabilitySource::Declared;
        }
    }
    if let Some(value) = declared.priced {
        capabilities.priced = value;
        sources.priced = CapabilitySource::Declared;
    }
}

fn apply_declared_limits(
    capabilities: &mut ModelCapabilities,
    sources: &mut CapabilitySources,
    declared: &DeclaredCapabilities,
) {
    apply_limit_override(
        &mut capabilities.context_window,
        &mut sources.context_window,
        declared.context_window,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_output_tokens,
        &mut sources.max_output_tokens,
        declared.max_output_tokens,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_images_per_request,
        &mut sources.max_images_per_request,
        declared.max_images_per_request,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_images_and_documents_per_request,
        &mut sources.max_images_and_documents_per_request,
        declared.max_images_and_documents_per_request,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_image_bytes,
        &mut sources.max_image_bytes,
        declared.max_image_bytes,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_pdf_bytes,
        &mut sources.max_pdf_bytes,
        declared.max_pdf_bytes,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_pdf_pages,
        &mut sources.max_pdf_pages,
        declared.max_pdf_pages,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_request_media_bytes,
        &mut sources.max_request_media_bytes,
        declared.max_request_media_bytes,
        CapabilitySource::Declared,
    );
    apply_limit_override(
        &mut capabilities.max_message_text,
        &mut sources.max_message_text,
        declared.max_message_text,
        CapabilitySource::Declared,
    );
}

fn disable_learned_feature(
    capabilities: &mut ModelCapabilities,
    source_slot: &mut CapabilitySource,
    learned: &LearnedCapabilityLimits,
    feature: CapabilityFeature,
) {
    if learned.disabled_features.contains(&feature) && capabilities.features.remove(&feature) {
        *source_slot = CapabilitySource::Learned;
    }
}

fn apply_learned_layer(
    capabilities: &mut ModelCapabilities,
    sources: &mut CapabilitySources,
    learned: &LearnedCapabilityLimits,
) {
    let mut removed_input = false;
    for modality in &learned.excluded_input_modalities {
        if capabilities.input_modalities.remove(modality) {
            removed_input = true;
        }
    }
    if removed_input {
        sources.input_modalities = CapabilitySource::Learned;
    }

    let mut removed_output = false;
    for modality in &learned.excluded_output_modalities {
        if capabilities.output_modalities.remove(modality) {
            removed_output = true;
        }
    }
    if removed_output {
        sources.output_modalities = CapabilitySource::Learned;
    }

    disable_learned_feature(
        capabilities,
        &mut sources.supports_tool_calls,
        learned,
        CapabilityFeature::ToolCalls,
    );
    disable_learned_feature(
        capabilities,
        &mut sources.supports_structured_output,
        learned,
        CapabilityFeature::StructuredOutput,
    );
    disable_learned_feature(
        capabilities,
        &mut sources.supports_reasoning,
        learned,
        CapabilityFeature::Reasoning,
    );
    disable_learned_feature(
        capabilities,
        &mut sources.supports_native_pdf,
        learned,
        CapabilityFeature::NativePdf,
    );
    disable_learned_feature(
        capabilities,
        &mut sources.supports_prompt_caching,
        learned,
        CapabilityFeature::PromptCaching,
    );

    tighten_limit(
        &mut capabilities.context_window,
        &mut sources.context_window,
        learned.context_window,
    );
    tighten_limit(
        &mut capabilities.max_output_tokens,
        &mut sources.max_output_tokens,
        learned.max_output_tokens,
    );
    tighten_limit(
        &mut capabilities.max_images_per_request,
        &mut sources.max_images_per_request,
        learned.max_images_per_request,
    );
    tighten_limit(
        &mut capabilities.max_images_and_documents_per_request,
        &mut sources.max_images_and_documents_per_request,
        learned.max_images_and_documents_per_request,
    );
    tighten_limit(
        &mut capabilities.max_image_bytes,
        &mut sources.max_image_bytes,
        learned.max_image_bytes,
    );
    tighten_limit(
        &mut capabilities.max_pdf_bytes,
        &mut sources.max_pdf_bytes,
        learned.max_pdf_bytes,
    );
    tighten_limit(
        &mut capabilities.max_pdf_pages,
        &mut sources.max_pdf_pages,
        learned.max_pdf_pages,
    );
    tighten_limit(
        &mut capabilities.max_request_media_bytes,
        &mut sources.max_request_media_bytes,
        learned.max_request_media_bytes,
    );
    tighten_text_limit(
        &mut capabilities.max_message_text,
        &mut sources.max_message_text,
        learned.max_message_text,
    );
}

#[must_use]
pub fn resolve_capabilities(
    wire_format: WireFormat,
    declared: Option<&DeclaredCapabilities>,
    catalog_record: Option<&CatalogCapabilityRecord>,
    learned_limits: Option<&LearnedCapabilityLimits>,
) -> ResolvedCapabilities {
    let base_source = catalog_record.map_or(CapabilitySource::Inferred, |record| record.source);
    let mut capabilities = catalog_record
        .map(|record| record.capabilities.clone())
        .unwrap_or_default();
    let mut sources = CapabilitySources::uniform(base_source);

    if capabilities.context_window.is_some() {
        sources.context_window = Some(base_source);
    }
    if capabilities.max_output_tokens.is_some() {
        sources.max_output_tokens = Some(base_source);
    }
    if capabilities.max_images_per_request.is_some() {
        sources.max_images_per_request = Some(base_source);
    }
    if capabilities.max_images_and_documents_per_request.is_some() {
        sources.max_images_and_documents_per_request = Some(base_source);
    }
    if capabilities.max_image_bytes.is_some() {
        sources.max_image_bytes = Some(base_source);
    }
    if capabilities.max_pdf_bytes.is_some() {
        sources.max_pdf_bytes = Some(base_source);
    }
    if capabilities.max_pdf_pages.is_some() {
        sources.max_pdf_pages = Some(base_source);
    }
    if capabilities.max_request_media_bytes.is_some() {
        sources.max_request_media_bytes = Some(base_source);
    }
    if capabilities.max_message_text.is_some() {
        sources.max_message_text = Some(base_source);
    }

    if let Some(declared_layer) = declared {
        apply_declared_sets_and_features(&mut capabilities, &mut sources, declared_layer);
        apply_declared_limits(&mut capabilities, &mut sources, declared_layer);
    }
    if let Some(learned_layer) = learned_limits {
        apply_learned_layer(&mut capabilities, &mut sources, learned_layer);
    }

    let before_request_kinds = capabilities.request_kinds.len();
    capabilities
        .request_kinds
        .retain(|kind| wire_format.supports_request_kind(*kind));
    if capabilities.request_kinds.len() != before_request_kinds {
        sources.request_kinds = CapabilitySource::WireFormat;
    }

    let effective_native_pdf =
        capabilities.supports_native_pdf() && wire_format == WireFormat::Responses;
    if capabilities.supports_native_pdf() != effective_native_pdf {
        capabilities.set_feature(CapabilityFeature::NativePdf, effective_native_pdf);
        sources.supports_native_pdf = CapabilitySource::WireFormat;
    }
    if wire_format == WireFormat::Decisions && capabilities.supports_tool_calls() {
        capabilities.set_feature(CapabilityFeature::ToolCalls, false);
        sources.supports_tool_calls = CapabilitySource::WireFormat;
    }

    ResolvedCapabilities {
        wire_format,
        capabilities,
        sources,
    }
}
