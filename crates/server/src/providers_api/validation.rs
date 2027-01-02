// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::llm::{MAX_PROVIDER_INSTANCE_ID_LEN, ProviderInstanceId, ProviderKind};
use beamshift_contracts::{HarnessId, ProviderHeaderDto, ProviderHeaderPatchDto};
use beamshift_core::llm::{
    NormalizedBaseUrl, ProviderConfigError, ProviderHeader, ProviderInstanceStore, SecretString,
};
use beamshift_llm_provider::OpenRouterAttribution;
use beamshift_store::{ProviderInstanceStoreError, SqliteStore};

use crate::api::ApiError;
use crate::harness_policy::HarnessPolicy;

pub(super) const MAX_PROVIDER_INSTANCES: usize = 64;
const MAX_DISPLAY_NAME_CHARS: usize = 128;
const MAX_BASE_URL_BYTES: usize = 512;
const MAX_API_KEY_BYTES: usize = 4096;
const MAX_CUSTOM_HEADERS: usize = 32;
const MAX_HEADER_NAME_BYTES: usize = 128;
const MAX_HEADER_VALUE_BYTES: usize = 2048;

pub(super) fn require_non_empty_display_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "empty_display_name",
            "Provider display name is required.",
        ));
    }
    if trimmed.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(ApiError::bad_request(
            "display_name_too_long",
            format!("Provider display name must be at most {MAX_DISPLAY_NAME_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(super) fn parse_base_url(raw: &str) -> Result<NormalizedBaseUrl, ApiError> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_BASE_URL_BYTES {
        return Err(ApiError::bad_request(
            "base_url_too_long",
            format!("Provider base URL must be at most {MAX_BASE_URL_BYTES} bytes."),
        ));
    }
    NormalizedBaseUrl::parse(trimmed).map_err(|err| map_config_error(&err))
}

fn validate_header_bounds_and_uniqueness(
    headers: &[ProviderHeader],
    kind: ProviderKind,
) -> Result<(), ApiError> {
    if headers.len() > MAX_CUSTOM_HEADERS {
        return Err(ApiError::bad_request(
            "too_many_custom_headers",
            format!("At most {MAX_CUSTOM_HEADERS} custom headers are allowed."),
        ));
    }
    let mut seen = HashSet::with_capacity(headers.len());
    let mut referer: Option<String> = None;
    let mut title: Option<String> = None;
    for header in headers {
        if header.name().len() > MAX_HEADER_NAME_BYTES {
            return Err(ApiError::bad_request(
                "header_name_too_long",
                format!("Custom header name must be at most {MAX_HEADER_NAME_BYTES} bytes."),
            ));
        }
        if header.value().len() > MAX_HEADER_VALUE_BYTES {
            return Err(ApiError::bad_request(
                "header_value_too_long",
                format!("Custom header value must be at most {MAX_HEADER_VALUE_BYTES} bytes."),
            ));
        }
        let lower = header.name().to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            return Err(ApiError::bad_request(
                "duplicate_custom_header",
                format!("Duplicate custom header name: {}.", header.name()),
            ));
        }
        if kind == ProviderKind::OpenRouter {
            if lower == "http-referer" {
                referer = Some(header.value().to_owned());
            } else if lower == "x-title" {
                title = Some(header.value().to_owned());
            }
        }
    }
    if kind == ProviderKind::OpenRouter && (referer.is_some() || title.is_some()) {
        let attribution = OpenRouterAttribution::new(referer, title);
        let validated = attribution.to_headers().map_err(|err| {
            ApiError::bad_request("invalid_openrouter_attribution", err.to_string())
        })?;
        tracing::debug!(
            count = validated.len(),
            "validated OpenRouter attribution headers"
        );
    }
    Ok(())
}

pub(super) fn parse_headers(
    raw: &[ProviderHeaderDto],
    kind: ProviderKind,
) -> Result<Vec<ProviderHeader>, ApiError> {
    if raw.len() > MAX_CUSTOM_HEADERS {
        return Err(ApiError::bad_request(
            "too_many_custom_headers",
            format!("At most {MAX_CUSTOM_HEADERS} custom headers are allowed."),
        ));
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let header = ProviderHeader::try_new(item.name.as_str(), item.value.as_str())
            .map_err(|err| map_config_error(&err))?;
        out.push(header);
    }
    validate_header_bounds_and_uniqueness(&out, kind)?;
    Ok(out)
}

pub(super) fn parse_header_patches(
    existing: &[ProviderHeader],
    patches: &[ProviderHeaderPatchDto],
    kind: ProviderKind,
) -> Result<Vec<ProviderHeader>, ApiError> {
    if patches.len() > MAX_CUSTOM_HEADERS {
        return Err(ApiError::bad_request(
            "too_many_custom_headers",
            format!("At most {MAX_CUSTOM_HEADERS} custom headers are allowed."),
        ));
    }
    let mut out = Vec::with_capacity(patches.len());
    for patch in patches {
        let trimmed_name = patch.name.trim();
        let value = match patch.value.as_deref() {
            Some(raw_val) => raw_val.to_owned(),
            None => existing
                .iter()
                .find(|saved| saved.name().eq_ignore_ascii_case(trimmed_name))
                .map(|saved| saved.value().to_owned())
                .ok_or_else(|| {
                    ApiError::bad_request(
                        "missing_header_value",
                        format!("Provide a value for custom header '{trimmed_name}'."),
                    )
                })?,
        };
        let header =
            ProviderHeader::try_new(trimmed_name, value).map_err(|err| map_config_error(&err))?;
        out.push(header);
    }
    validate_header_bounds_and_uniqueness(&out, kind)?;
    Ok(out)
}

pub(super) fn parse_optional_secret(raw: Option<String>) -> Result<Option<SecretString>, ApiError> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_API_KEY_BYTES {
        return Err(ApiError::bad_request(
            "api_key_too_long",
            format!("API key must be at most {MAX_API_KEY_BYTES} bytes."),
        ));
    }
    if !trimmed.bytes().all(|byte| (0x21..=0x7E).contains(&byte)) {
        return Err(ApiError::bad_request(
            "invalid_api_key",
            "API key must contain only printable ASCII characters without spaces or control bytes.",
        ));
    }
    Ok(Some(SecretString::new(trimmed.to_owned())))
}

pub(super) fn enforce_provider_count_limit(store: &SqliteStore) -> Result<(), ApiError> {
    let current = store
        .list_provider_instances()
        .map_err(map_provider_store_error)?;
    if current.len() >= MAX_PROVIDER_INSTANCES {
        return Err(ApiError::bad_request(
            "provider_limit_reached",
            format!("At most {MAX_PROVIDER_INSTANCES} providers may be configured."),
        ));
    }
    Ok(())
}

fn slugify_provider_id(display_name: &str, kind: ProviderKind) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in display_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let base = if trimmed.is_empty() {
        kind.as_str().replace('_', "-")
    } else {
        trimmed.to_owned()
    };
    base.chars().take(MAX_PROVIDER_INSTANCE_ID_LEN).collect()
}

pub(super) fn resolve_new_provider_id(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    explicit: Option<ProviderInstanceId>,
    display_name: &str,
    kind: ProviderKind,
) -> Result<ProviderInstanceId, ApiError> {
    if let Some(id) = explicit {
        if HarnessId::parse(id.as_str()).is_ok_and(|hid| harnesses.is_registered(&hid)) {
            return Err(ApiError::conflict(
                "reserved_harness_id",
                "Provider ID collides with a built-in CLI harness.",
            ));
        }
        if store
            .get_provider_instance(&id)
            .map_err(map_provider_store_error)?
            .is_some()
        {
            return Err(ApiError::conflict(
                "provider_already_exists",
                "A provider with this ID already exists.",
            ));
        }
        return Ok(id);
    }
    let base = slugify_provider_id(display_name, kind);
    for suffix in 0_u32..1000 {
        let candidate_str = if suffix == 0 {
            base.clone()
        } else {
            let suffix_str = format!("-{}", suffix + 1);
            let max_prefix = MAX_PROVIDER_INSTANCE_ID_LEN.saturating_sub(suffix_str.len());
            let prefix: String = base.chars().take(max_prefix).collect();
            format!("{prefix}{suffix_str}")
        };
        let Ok(candidate) = ProviderInstanceId::parse(&candidate_str) else {
            continue;
        };
        if HarnessId::parse(candidate.as_str()).is_ok_and(|hid| harnesses.is_registered(&hid)) {
            continue;
        }
        if store
            .get_provider_instance(&candidate)
            .map_err(map_provider_store_error)?
            .is_none()
        {
            return Ok(candidate);
        }
    }
    Err(ApiError::conflict(
        "provider_id_exhausted",
        "Unable to allocate a unique provider ID. Specify an explicit ID.",
    ))
}

pub(super) fn map_config_error(err: &ProviderConfigError) -> ApiError {
    ApiError::bad_request("invalid_provider_config", err.to_string())
}

pub(crate) fn map_provider_store_error(err: ProviderInstanceStoreError) -> ApiError {
    match err {
        ProviderInstanceStoreError::Config(ref cfg) => map_config_error(cfg),
        ProviderInstanceStoreError::InvalidId(ref invalid) => {
            ApiError::bad_request("invalid_provider_id", invalid.to_string())
        }
        ProviderInstanceStoreError::Store(store_err) => ApiError::from_store(store_err),
        ProviderInstanceStoreError::InvalidStoredValue { column, .. } => {
            tracing::error!(column, "invalid stored provider value");
            ApiError::internal("Failed to access provider storage.")
        }
        ProviderInstanceStoreError::IntegerOverflow { column } => {
            tracing::error!(column, "provider storage integer overflow");
            ApiError::internal("Failed to access provider storage.")
        }
    }
}
