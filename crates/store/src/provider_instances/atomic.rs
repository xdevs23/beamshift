// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::HarnessId;
use beamshift_core::llm::{
    ProviderConfigError, ProviderInstanceConfig, ProviderInstanceId, ProviderInstanceRecord,
    SecretString, WireFormat,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogModelWithMetadata};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::provider_instance_error::ProviderInstanceStoreError;
use crate::{SqliteStore, StoreError, unix_millis_now};

use super::read::query_provider_instance;
use super::{
    replace_provider_headers_tx, set_provider_instance_secret_tx, transact_provider,
    upsert_declared_capabilities_tx,
};

#[derive(Clone, PartialEq, Eq)]
pub enum ProviderSecretAction {
    Keep,
    Replace(SecretString),
    Clear,
}

impl std::fmt::Debug for ProviderSecretAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keep => formatter.write_str("Keep"),
            Self::Replace(_) => formatter.write_str("Replace([REDACTED])"),
            Self::Clear => formatter.write_str("Clear"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInstanceAtomicUpdate {
    pub id: ProviderInstanceId,
    pub display_name: String,
    pub enabled: bool,
    pub config: ProviderInstanceConfig,
    pub secret_action: ProviderSecretAction,
}

fn validate_atomic_update(
    update: &ProviderInstanceAtomicUpdate,
) -> Result<(), ProviderInstanceStoreError> {
    if update.display_name.trim().is_empty() {
        return Err(ProviderConfigError::EmptyDisplayName.into());
    }
    let mut seen_headers = HashSet::new();
    for header in &update.config.custom_headers {
        let key = header.name().to_ascii_lowercase();
        if !seen_headers.insert(key) {
            return Err(ProviderConfigError::DuplicateHeaderName {
                name: header.name().to_owned(),
            }
            .into());
        }
    }
    if let ProviderSecretAction::Replace(secret) = &update.secret_action
        && secret.is_empty()
    {
        return Err(ProviderConfigError::EmptySecret.into());
    }
    Ok(())
}

fn apply_atomic_update_tx(
    tx: &Transaction<'_>,
    update: &ProviderInstanceAtomicUpdate,
    now: i64,
) -> Result<Option<ProviderInstanceRecord>, ProviderInstanceStoreError> {
    validate_atomic_update(update)?;
    let id = update.id.as_str();
    let display_name = update.display_name.trim();
    let default_wire_format = update.config.default_wire_format.map(WireFormat::as_str);

    let affected = tx
        .execute(
            "UPDATE provider_instances
             SET display_name = ?2,
                 enabled = ?3,
                 base_url = ?4,
                 default_wire_format = ?5,
                 updated_at = ?6
             WHERE id = ?1;",
            params![
                id,
                display_name,
                update.enabled,
                update.config.base_url.as_str(),
                default_wire_format,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "atomic update provider instance",
            source,
        })?;
    if affected == 0 {
        return Ok(None);
    }

    replace_provider_headers_tx(tx, id, &update.config.custom_headers)?;
    upsert_declared_capabilities_tx(tx, id, update.config.declared_capabilities.as_ref())?;

    match &update.secret_action {
        ProviderSecretAction::Keep => {}
        ProviderSecretAction::Replace(secret) => {
            let updated = set_provider_instance_secret_tx(tx, &update.id, Some(secret), now)?;
            if !updated {
                return Ok(None);
            }
        }
        ProviderSecretAction::Clear => {
            let updated = set_provider_instance_secret_tx(tx, &update.id, None, now)?;
            if !updated {
                return Ok(None);
            }
        }
    }

    query_provider_instance(tx, &update.id)
}

impl SqliteStore {
    pub fn update_provider_instance_atomic(
        &self,
        update: &ProviderInstanceAtomicUpdate,
    ) -> Result<Option<ProviderInstanceRecord>, ProviderInstanceStoreError> {
        let update = update.clone();
        let now = unix_millis_now()?;
        transact_provider(self, move |tx| apply_atomic_update_tx(tx, &update, now))
    }

    pub fn delete_provider_instance_atomic(
        &self,
        id: &ProviderInstanceId,
    ) -> Result<bool, ProviderInstanceStoreError> {
        let id = id.clone();
        transact_provider(self, move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM provider_instances WHERE id = ?1;",
                    params![id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "atomic delete provider instance",
                    source,
                })?;
            if deleted == 0 {
                return Ok(false);
            }
            let cleared_models = tx
                .execute(
                    "DELETE FROM manager_catalog_models WHERE harness = ?1;",
                    params![id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "cascade delete provider catalog models",
                    source,
                })?;
            let cleared_curation = tx
                .execute(
                    "DELETE FROM model_curation_entries WHERE harness = ?1;",
                    params![id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "cascade delete provider curation entries",
                    source,
                })?;
            tracing::debug!(
                provider_instance_id = id.as_str(),
                cleared_models,
                cleared_curation,
                "atomically deleted provider instance and associated catalog/curation rows"
            );
            Ok(true)
        })
    }

    pub fn replace_provider_catalog_if_unchanged(
        &self,
        id: &ProviderInstanceId,
        expected_updated_at: i64,
        models: &[CatalogModelWithMetadata],
    ) -> Result<bool, StoreError> {
        let id = id.clone();
        let harness = HarnessId::parse(id.as_str())
            .map_err(|err| StoreError::from(crate::StoredValueError::HarnessId(err)))?;
        let entries = models.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current_updated_at: Option<i64> = tx
                .query_row(
                    "SELECT updated_at FROM provider_instances WHERE id = ?1;",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "check provider updated_at before catalog replace",
                    source,
                })?;
            if current_updated_at != Some(expected_updated_at) {
                return Ok(false);
            }
            let base_models: Vec<CatalogModel> =
                entries.iter().map(|entry| entry.model.clone()).collect();
            crate::manager_catalog::replace_harness_models_tx(tx, &harness, &base_models, now)?;
            for entry in &entries {
                if let Some(metadata) = &entry.metadata {
                    crate::catalog_metadata::upsert_catalog_metadata_tx(
                        tx,
                        &harness,
                        entry.model.id.trim(),
                        metadata,
                        now,
                    )?;
                }
            }
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::llm::{
        NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceId,
        ProviderInstanceStore, ProviderKind, SecretString,
    };
    use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
    use beamshift_core::model_curation::{
        CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationStore,
    };

    use super::{ProviderInstanceAtomicUpdate, ProviderSecretAction};
    use crate::SqliteStore;

    fn make_temp_dir(prefix: &str) -> Result<PathBuf, Box<dyn Error>> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}")?;
        }
        let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    #[test]
    fn atomic_update_delete_and_gated_catalog_replace_enforce_invariants()
    -> Result<(), Box<dyn Error>> {
        let dir = make_temp_dir("beamshift-provider-atomic")?;
        let store = SqliteStore::open(&dir)?;
        let id = ProviderInstanceId::parse("or-atomic")?;
        let harness = HarnessId::parse("or-atomic")?;

        let created = store.upsert_provider_instance(&NewProviderInstance {
            id: id.clone(),
            kind: ProviderKind::OpenRouter,
            display_name: String::from("OpenRouter"),
            enabled: true,
            config: ProviderInstanceConfig {
                base_url: NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?,
                custom_headers: Vec::new(),
                default_wire_format: None,
                declared_capabilities: None,
            },
            api_key: Some(SecretString::new("sk-or-v1-initial-secret-1234")),
        })?;

        let sample_model = CatalogModel {
            harness: harness.clone(),
            id: String::from("anthropic/claude-sonnet-4"),
            name: String::from("Claude Sonnet 4"),
            provider: Some(String::from("anthropic")),
            context: Some(String::from("200K")),
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        };

        assert!(store.replace_provider_catalog_if_unchanged(
            &id,
            created.updated_at,
            &[sample_model.clone().with_metadata(None)],
        )?);
        assert_eq!(store.list_catalog_models()?.len(), 1);

        let updated = store
            .update_provider_instance_atomic(&ProviderInstanceAtomicUpdate {
                id: id.clone(),
                display_name: String::from("OpenRouter Updated"),
                enabled: true,
                config: created.config.clone(),
                secret_action: ProviderSecretAction::Clear,
            })?
            .ok_or("expected updated provider")?;
        assert!(!updated.has_api_key);
        assert!(store.get_provider_instance_secret(&id)?.is_none());

        assert!(!store.replace_provider_catalog_if_unchanged(
            &id,
            created.updated_at - 1,
            &[sample_model.clone().with_metadata(None)],
        )?);

        let curation1 = store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: harness.clone(),
            model_id: sample_model.id.clone(),
            enabled: Some(false),
            display_name: None,
        })?;
        assert_eq!(curation1.entries.len(), 1);
        let curation2 = store.upsert_custom_model_entry(&CustomModelEntrySpec {
            harness: harness.clone(),
            model_id: String::from("custom/slug"),
            enabled: true,
            display_name: None,
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        })?;
        assert_eq!(curation2.entries.len(), 2);
        assert_eq!(store.get_model_curation_config()?.entries.len(), 2);

        assert!(store.delete_provider_instance_atomic(&id)?);
        assert!(store.list_catalog_models()?.is_empty());
        assert!(store.get_model_curation_config()?.entries.is_empty());

        let missing = store.update_provider_instance_atomic(&ProviderInstanceAtomicUpdate {
            id: id.clone(),
            display_name: String::from("Should Not Resurrect"),
            enabled: true,
            config: created.config,
            secret_action: ProviderSecretAction::Keep,
        })?;
        assert!(missing.is_none());
        assert!(store.get_provider_instance(&id)?.is_none());

        assert!(!store.replace_provider_catalog_if_unchanged(
            &id,
            updated.updated_at,
            &[sample_model.with_metadata(None)],
        )?);

        drop(store);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
