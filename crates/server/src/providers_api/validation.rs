// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{MAX_PROVIDER_INSTANCE_ID_LEN, ProviderInstanceId, ProviderKind};
use beamshift_contracts::{HarnessId, ProviderHeaderDto};
use beamshift_core::llm::{
    ProviderConfigError, ProviderHeader, ProviderInstanceStore, SecretString,
};
use beamshift_store::{ProviderInstanceStoreError, SqliteStore};

use crate::api::ApiError;
use crate::harness_policy::HarnessPolicy;

pub(super) fn require_non_empty_display_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Err(ApiError::bad_request(
            "empty_display_name",
            "Provider display name is required.",
        ))
    } else {
        Ok(trimmed.to_owned())
    }
}

pub(super) fn parse_headers(raw: &[ProviderHeaderDto]) -> Result<Vec<ProviderHeader>, ApiError> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let header = ProviderHeader::try_new(item.name.as_str(), item.value.as_str())
            .map_err(|err| map_config_error(&err))?;
        out.push(header);
    }
    Ok(out)
}

pub(super) fn parse_optional_secret(raw: Option<String>) -> Option<SecretString> {
    let value = raw?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(SecretString::new(trimmed.to_owned()))
    }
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
        "Unable to allocate a unique provider ID; specify an explicit ID.",
    ))
}

pub(super) fn map_config_error(err: &ProviderConfigError) -> ApiError {
    ApiError::bad_request("invalid_provider_config", err.to_string())
}

pub(super) fn map_provider_store_error(err: ProviderInstanceStoreError) -> ApiError {
    match err {
        ProviderInstanceStoreError::Config(ref cfg) => map_config_error(cfg),
        ProviderInstanceStoreError::Store(store_err) => ApiError::from_store(store_err),
        other => ApiError::internal(other.to_string()),
    }
}
