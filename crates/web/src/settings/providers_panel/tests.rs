// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::llm::{
    DeclaredCapabilities, Modality, ProviderInstanceId, ProviderKind, RequestKind, WireFormat,
};
use beamshift_contracts::{
    NullablePatch, ProviderHeaderSummaryDto, ProviderHealthStatusWire, ProviderInstanceSummaryDto,
};

use super::logic::ProviderFormDraft;

fn sample_summary() -> Result<ProviderInstanceSummaryDto, Box<dyn std::error::Error>> {
    Ok(ProviderInstanceSummaryDto {
        id: ProviderInstanceId::parse("openrouter-main")?,
        kind: ProviderKind::OpenRouter,
        display_name: String::from("OpenRouter"),
        base_url: String::from("https://openrouter.ai/api/v1"),
        enabled: true,
        has_api_key: true,
        api_key_preview: Some(String::from("sk-...1234")),
        default_wire_format: Some(WireFormat::Responses),
        custom_headers: vec![ProviderHeaderSummaryDto {
            name: String::from("X-Title"),
            value_preview: String::from("****"),
        }],
        declared_capabilities: Some(DeclaredCapabilities {
            input_modalities: Some(BTreeSet::from([Modality::Text, Modality::Video])),
            request_kinds: Some(BTreeSet::from([RequestKind::Chat])),
            supports_tool_calls: Some(false),
            supports_prompt_caching: Some(true),
            max_pdf_bytes: Some(5_000_000),
            ..DeclaredCapabilities::default()
        }),
        discovered_capabilities: None,
        model_count: 1,
        health_status: ProviderHealthStatusWire::Unknown,
        health_message: None,
    })
}

#[test]
fn untouched_declared_capabilities_emits_none_and_edits_preserve_non_ui_fields()
-> Result<(), Box<dyn std::error::Error>> {
    let summary = sample_summary()?;
    let mut draft = ProviderFormDraft::from_summary(&summary);
    let untouched = draft.build_update_request()?;
    assert_eq!(untouched.declared_capabilities, NullablePatch::Unchanged);
    assert_eq!(untouched.custom_headers, None);

    draft.declared_context_window = String::from("128000");
    draft.declared_overrides_dirty = true;
    let edited = draft.build_update_request()?;
    let NullablePatch::Set(merged) = edited.declared_capabilities else {
        return Err("expected NullablePatch::Set(DeclaredCapabilities)".into());
    };
    assert_eq!(merged.context_window, Some(128_000));
    assert_eq!(merged.supports_tool_calls, Some(false));
    assert_eq!(merged.supports_prompt_caching, Some(true));
    assert_eq!(merged.max_pdf_bytes, Some(5_000_000));
    assert_eq!(
        merged.request_kinds,
        Some(BTreeSet::from([RequestKind::Chat]))
    );
    assert!(
        merged
            .input_modalities
            .as_ref()
            .is_some_and(|m| m.contains(&Modality::Video))
    );
    Ok(())
}

#[test]
fn draft_debug_redacts_secrets_and_header_patches_preserve_saved_headers()
-> Result<(), Box<dyn std::error::Error>> {
    let summary = sample_summary()?;
    let mut draft = ProviderFormDraft::from_summary(&summary);
    draft.api_key_input = String::from("sk-or-v1-secret-draft-value");
    draft.new_header_name = String::from("X-Custom");
    draft.new_header_value = String::from("secret-header-draft-value");

    let dbg = format!("{draft:?}");
    assert!(!dbg.contains("sk-or-v1-secret-draft-value"));
    assert!(!dbg.contains("secret-header-draft-value"));
    assert!(dbg.contains("[REDACTED]"));

    draft.add_pending_header()?;
    let update = draft.build_update_request()?;
    let patches = update.custom_headers.ok_or("expected header patches")?;
    assert_eq!(patches.len(), 2);
    assert_eq!(patches[0].name, "X-Title");
    assert_eq!(patches[0].value, None);
    assert_eq!(patches[1].name, "X-Custom");
    assert_eq!(
        patches[1].value.as_deref(),
        Some("secret-header-draft-value")
    );
    Ok(())
}
