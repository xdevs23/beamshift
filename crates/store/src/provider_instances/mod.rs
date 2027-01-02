// SPDX-License-Identifier: AGPL-3.0-only

mod atomic;
mod read;

use std::collections::HashSet;

use beamshift_core::llm::{
    DeclaredCapabilities, NewProviderInstance, ProviderConfigError, ProviderHeader,
    ProviderInstanceId, ProviderInstanceRecord, ProviderInstanceStore, SecretString, WireFormat,
};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::provider_instance_error::ProviderInstanceStoreError;
use crate::{SqliteStore, StoreError, unix_millis_now};
use read::{query_provider_instance, query_provider_instances};

pub use atomic::{ProviderInstanceAtomicUpdate, ProviderSecretAction};

pub(super) fn transact_provider<T, F>(
    store: &SqliteStore,
    work: F,
) -> Result<T, ProviderInstanceStoreError>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, ProviderInstanceStoreError> + Send + 'static,
    T: Send + 'static,
{
    store.writer.run_blocking(move |conn| {
        let tx = conn
            .transaction()
            .map_err(|source| StoreError::BeginTransaction { source })?;
        match work(&tx) {
            Ok(value) => {
                tx.commit()
                    .map_err(|source| StoreError::CommitTransaction { source })?;
                Ok(Ok(value))
            }
            Err(err) => Ok(Err(err)),
        }
    })?
}

impl ProviderInstanceStore for SqliteStore {
    type Error = ProviderInstanceStoreError;

    fn list_provider_instances(&self) -> Result<Vec<ProviderInstanceRecord>, Self::Error> {
        transact_provider(self, query_provider_instances)
    }

    fn get_provider_instance(
        &self,
        id: &ProviderInstanceId,
    ) -> Result<Option<ProviderInstanceRecord>, Self::Error> {
        let id = id.clone();
        transact_provider(self, move |tx| query_provider_instance(tx, &id))
    }

    fn upsert_provider_instance(
        &self,
        instance: &NewProviderInstance,
    ) -> Result<ProviderInstanceRecord, Self::Error> {
        let instance = instance.clone();
        let now = unix_millis_now()?;
        transact_provider(self, move |tx| {
            upsert_provider_instance_tx(tx, &instance, now)
        })
    }

    fn delete_provider_instance(&self, id: &ProviderInstanceId) -> Result<bool, Self::Error> {
        let id = id.clone();
        transact_provider(self, move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM provider_instances WHERE id = ?1;",
                    params![id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete provider instance",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }

    fn get_provider_instance_secret(
        &self,
        id: &ProviderInstanceId,
    ) -> Result<Option<SecretString>, Self::Error> {
        let id = id.clone();
        transact_provider(self, move |tx| {
            let secret: Option<String> = tx
                .query_row(
                    "SELECT api_key FROM provider_instance_secrets WHERE provider_instance_id = ?1;",
                    params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read provider instance secret",
                    source,
                })?;
            Ok(secret.map(SecretString::new))
        })
    }

    fn set_provider_instance_secret(
        &self,
        id: &ProviderInstanceId,
        secret: Option<&SecretString>,
    ) -> Result<bool, Self::Error> {
        let id = id.clone();
        let secret = secret.cloned();
        let now = unix_millis_now()?;
        transact_provider(self, move |tx| {
            set_provider_instance_secret_tx(tx, &id, secret.as_ref(), now)
        })
    }
}

fn validate_instance(instance: &NewProviderInstance) -> Result<(), ProviderInstanceStoreError> {
    if instance.display_name.trim().is_empty() {
        return Err(ProviderConfigError::EmptyDisplayName.into());
    }
    let mut seen_headers = HashSet::new();
    for header in &instance.config.custom_headers {
        let key = header.name().to_ascii_lowercase();
        if !seen_headers.insert(key) {
            return Err(ProviderConfigError::DuplicateHeaderName {
                name: header.name().to_owned(),
            }
            .into());
        }
    }
    if let Some(secret) = &instance.api_key
        && secret.is_empty()
    {
        return Err(ProviderConfigError::EmptySecret.into());
    }
    Ok(())
}

fn opt_u64_to_i64(
    column: &'static str,
    value: Option<u64>,
) -> Result<Option<i64>, ProviderInstanceStoreError> {
    value
        .map(|raw| {
            i64::try_from(raw).map_err(|_| ProviderInstanceStoreError::IntegerOverflow { column })
        })
        .transpose()
}

fn upsert_provider_instance_tx(
    tx: &Transaction<'_>,
    instance: &NewProviderInstance,
    now: i64,
) -> Result<ProviderInstanceRecord, ProviderInstanceStoreError> {
    validate_instance(instance)?;
    let id = instance.id.as_str();
    let display_name = instance.display_name.trim();
    let default_wire_format = instance.config.default_wire_format.map(WireFormat::as_str);

    let affected = tx
        .execute(
            "INSERT INTO provider_instances
                (id, kind, display_name, enabled, base_url, default_wire_format, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                display_name = excluded.display_name,
                enabled = excluded.enabled,
                base_url = excluded.base_url,
                default_wire_format = excluded.default_wire_format,
                updated_at = excluded.updated_at;",
            params![
                id,
                instance.kind.as_str(),
                display_name,
                instance.enabled,
                instance.config.base_url.as_str(),
                default_wire_format,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert provider instance",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "upsert provider instance",
            expected: 1,
            actual: affected,
        }
        .into());
    }

    replace_provider_headers_tx(tx, id, &instance.config.custom_headers)?;

    upsert_declared_capabilities_tx(tx, id, instance.config.declared_capabilities.as_ref())?;

    if let Some(secret) = &instance.api_key {
        let updated = set_provider_instance_secret_tx(tx, &instance.id, Some(secret), now)?;
        if !updated {
            return Err(StoreError::UnexpectedRowCount {
                operation: "update upserted provider instance secret",
                expected: 1,
                actual: 0,
            }
            .into());
        }
    }

    query_provider_instance(tx, &instance.id)?.ok_or_else(|| {
        StoreError::UnexpectedRowCount {
            operation: "reload upserted provider instance",
            expected: 1,
            actual: 0,
        }
        .into()
    })
}

fn insert_declared_set_item(
    tx: &Transaction<'_>,
    id: &str,
    set_kind: &str,
    value: &str,
) -> Result<(), ProviderInstanceStoreError> {
    let inserted = tx
        .execute(
            "INSERT INTO provider_instance_declared_sets (provider_instance_id, set_kind, value)
             VALUES (?1, ?2, ?3);",
            params![id, set_kind, value],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert provider declared capability set item",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert provider declared capability set item",
            expected: 1,
            actual: inserted,
        }
        .into());
    }
    Ok(())
}

pub(super) fn replace_provider_headers_tx(
    tx: &Transaction<'_>,
    id: &str,
    headers: &[ProviderHeader],
) -> Result<(), ProviderInstanceStoreError> {
    let deleted_headers = tx
        .execute(
            "DELETE FROM provider_instance_headers WHERE provider_instance_id = ?1;",
            params![id],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear provider instance headers",
            source,
        })?;
    tracing::debug!(
        provider_instance_id = id,
        deleted_headers,
        "cleared provider instance headers"
    );
    for (idx, header) in headers.iter().enumerate() {
        let sort_order =
            i64::try_from(idx).map_err(|_| ProviderInstanceStoreError::IntegerOverflow {
                column: "provider_instance_headers.sort_order",
            })?;
        let inserted = tx
            .execute(
                "INSERT INTO provider_instance_headers
                    (provider_instance_id, sort_order, header_name, header_value)
                 VALUES (?1, ?2, ?3, ?4);",
                params![id, sort_order, header.name(), header.value()],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert provider instance header",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert provider instance header",
                expected: 1,
                actual: inserted,
            }
            .into());
        }
    }
    Ok(())
}

pub(super) fn upsert_declared_capabilities_tx(
    tx: &Transaction<'_>,
    id: &str,
    declared: Option<&DeclaredCapabilities>,
) -> Result<(), ProviderInstanceStoreError> {
    let deleted = tx
        .execute(
            "DELETE FROM provider_instance_declared_capabilities WHERE provider_instance_id = ?1;",
            params![id],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear provider declared capabilities",
            source,
        })?;
    tracing::debug!(
        provider_instance_id = id,
        deleted,
        "cleared provider declared capabilities"
    );
    let Some(caps) = declared else {
        return Ok(());
    };
    let text_value = opt_u64_to_i64(
        "provider_instance_declared_capabilities.max_message_text_value",
        caps.max_message_text.map(|limit| limit.value),
    )?;
    let text_unit = caps.max_message_text.map(|limit| limit.unit.as_str());
    let inserted = tx
        .execute(
            "INSERT INTO provider_instance_declared_capabilities (
                provider_instance_id, supports_tool_calls, supports_structured_output,
                supports_reasoning, supports_native_pdf, supports_prompt_caching, priced,
                context_window, max_output_tokens, max_images_per_request,
                max_images_and_documents_per_request, max_image_bytes, max_pdf_bytes,
                max_pdf_pages, max_request_media_bytes, max_message_text_value,
                max_message_text_unit,
                has_input_modalities, has_output_modalities, has_request_kinds,
                has_supported_wire_formats, has_specializations
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22
            );",
            params![
                id,
                caps.supports_tool_calls,
                caps.supports_structured_output,
                caps.supports_reasoning,
                caps.supports_native_pdf,
                caps.supports_prompt_caching,
                caps.priced,
                opt_u64_to_i64("context_window", caps.context_window)?,
                opt_u64_to_i64("max_output_tokens", caps.max_output_tokens)?,
                caps.max_images_per_request.map(i64::from),
                caps.max_images_and_documents_per_request.map(i64::from),
                opt_u64_to_i64("max_image_bytes", caps.max_image_bytes)?,
                opt_u64_to_i64("max_pdf_bytes", caps.max_pdf_bytes)?,
                caps.max_pdf_pages.map(i64::from),
                opt_u64_to_i64("max_request_media_bytes", caps.max_request_media_bytes)?,
                text_value,
                text_unit,
                caps.input_modalities.is_some(),
                caps.output_modalities.is_some(),
                caps.request_kinds.is_some(),
                caps.supported_wire_formats.is_some(),
                caps.specializations.is_some(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert provider declared capabilities",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert provider declared capabilities",
            expected: 1,
            actual: inserted,
        }
        .into());
    }
    if let Some(modalities) = &caps.input_modalities {
        for modality in modalities {
            insert_declared_set_item(tx, id, "input_modality", modality.as_str())?;
        }
    }
    if let Some(modalities) = &caps.output_modalities {
        for modality in modalities {
            insert_declared_set_item(tx, id, "output_modality", modality.as_str())?;
        }
    }
    if let Some(kinds) = &caps.request_kinds {
        for kind in kinds {
            insert_declared_set_item(tx, id, "request_kind", kind.as_str())?;
        }
    }
    if let Some(formats) = &caps.supported_wire_formats {
        for format in formats {
            insert_declared_set_item(tx, id, "wire_format", format.as_str())?;
        }
    }
    if let Some(specializations) = &caps.specializations {
        for spec in specializations {
            insert_declared_set_item(tx, id, "specialization", spec.as_str())?;
        }
    }
    Ok(())
}

pub(super) fn set_provider_instance_secret_tx(
    tx: &Transaction<'_>,
    id: &ProviderInstanceId,
    secret: Option<&SecretString>,
    now: i64,
) -> Result<bool, ProviderInstanceStoreError> {
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM provider_instances WHERE id = ?1);",
            params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check provider instance exists",
            source,
        })?;
    if !exists {
        return Ok(false);
    }
    let preview = if let Some(secret) = secret {
        if secret.is_empty() {
            return Err(ProviderConfigError::EmptySecret.into());
        }
        let affected = tx
            .execute(
                "INSERT INTO provider_instance_secrets (provider_instance_id, api_key, updated_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(provider_instance_id) DO UPDATE SET
                    api_key = excluded.api_key,
                    updated_at = excluded.updated_at;",
                params![id.as_str(), secret.expose_secret(), now],
            )
            .map_err(|source| StoreError::Query {
                operation: "upsert provider instance secret",
                source,
            })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "upsert provider instance secret",
                expected: 1,
                actual: affected,
            }
            .into());
        }
        Some(secret.masked_preview())
    } else {
        let deleted = tx
            .execute(
                "DELETE FROM provider_instance_secrets WHERE provider_instance_id = ?1;",
                params![id.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "delete provider instance secret",
                source,
            })?;
        tracing::debug!(
            provider_instance_id = id.as_str(),
            deleted,
            "deleted provider instance secret"
        );
        None
    };
    let updated = tx
        .execute(
            "UPDATE provider_instances
             SET api_key_preview = ?2, updated_at = ?3
             WHERE id = ?1;",
            params![id.as_str(), preview.as_deref(), now],
        )
        .map_err(|source| StoreError::Query {
            operation: "update provider instance api_key_preview",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "update provider instance api_key_preview",
            expected: 1,
            actual: updated,
        }
        .into());
    }
    Ok(true)
}
