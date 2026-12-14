// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use beamshift_contracts::{
    HarnessConsentEntryDto, HarnessConsentResponse, ManagerHarnessId, SetHarnessConsentRequest,
};
use beamshift_core::harness_consent::{HarnessConsentRecord, HarnessConsentStore};
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_store::{SqliteStore, StoreError};
use tokio::task;

use crate::api::ApiError;
use crate::manager_catalog::{catalog_to_harness, harness_to_catalog};
use crate::routes::ServerContext;

pub async fn list_consents(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    let records = run_storage(&context.store, |store| {
        store.list_harness_consents().map_err(ApiError::from_store)
    })
    .await?;
    Ok(Json(build_consent_response(records)))
}

pub async fn set_consent(
    State(context): State<Arc<ServerContext>>,
    Path(raw_harness): Path<String>,
    Json(payload): Json<SetHarnessConsentRequest>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    let harness = CatalogHarness::from_str(raw_harness.trim())
        .map_err(|_| ApiError::bad_request("unknown_harness", "Unknown harness."))?;
    let (newly_allowed, records) = run_storage(&context.store, move |store| {
        let newly_allowed = store
            .set_harness_consent(harness, payload.allowed)
            .map_err(map_consent_store_error)?;
        let records = store
            .list_harness_consents()
            .map_err(ApiError::from_store)?;
        Ok((newly_allowed, records))
    })
    .await?;

    if newly_allowed {
        let allowed_harnesses = records
            .iter()
            .filter(|record| record.allowed)
            .map(|record| record.harness)
            .collect();
        context
            .manager_vms
            .spawn_background_catalog_refresh_for(allowed_harnesses);
    } else if !payload.allowed {
        context
            .manager_vms
            .cancel_discoveries_with_harness(harness)
            .await;
        context
            .manager_runner
            .cancel_turns_for_harness(harness)
            .await;
    }
    Ok(Json(build_consent_response(records)))
}

pub async fn revoke_nonfree(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    let records = run_storage(&context.store, |store| {
        store
            .revoke_all_nonfree_harnesses()
            .map_err(ApiError::from_store)?;
        store.list_harness_consents().map_err(ApiError::from_store)
    })
    .await?;

    context.manager_vms.cancel_nonfree_discoveries().await;
    context.manager_runner.cancel_turns_for_nonfree().await;
    Ok(Json(build_consent_response(records)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidEntrypoint {
    raw: String,
}

impl InvalidEntrypoint {
    pub(crate) fn into_api_error(self) -> ApiError {
        ApiError::bad_request(
            "unknown_entrypoint",
            format!("Unsupported entrypoint: {}.", self.raw),
        )
    }
}

pub(crate) fn classify_terminal_entrypoint(
    raw: Option<&str>,
) -> Result<Option<ManagerHarnessId>, InvalidEntrypoint> {
    match raw.map(str::trim) {
        None | Some("" | "shell") => Ok(None),
        Some(trimmed) => ManagerHarnessId::from_entrypoint_id(trimmed)
            .map(Some)
            .ok_or_else(|| InvalidEntrypoint {
                raw: trimmed.to_owned(),
            }),
    }
}

pub(crate) async fn ensure_entrypoint_allowed_async(
    store: &Arc<SqliteStore>,
    entrypoint: Option<&str>,
) -> Result<(), ApiError> {
    let owned = entrypoint.map(str::to_owned);
    run_storage(store, move |s| {
        ensure_entrypoint_allowed(s, owned.as_deref())
    })
    .await
}

pub(crate) fn ensure_entrypoint_allowed(
    store: &SqliteStore,
    entrypoint: Option<&str>,
) -> Result<(), ApiError> {
    let Some(harness) =
        classify_terminal_entrypoint(entrypoint).map_err(InvalidEntrypoint::into_api_error)?
    else {
        return Ok(());
    };
    if !harness.is_nonfree() {
        return Ok(());
    }
    let catalog_harness = harness_to_catalog(harness)
        .map_err(|_| ApiError::bad_request("unknown_harness", "Unknown harness."))?;
    let allowed = store
        .is_harness_allowed(catalog_harness)
        .map_err(ApiError::from_store)?;
    if !allowed {
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{} requires consent before launching",
                harness.display_name()
            ),
        ));
    }
    Ok(())
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, ApiError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
}

fn map_consent_store_error(err: StoreError) -> ApiError {
    match err {
        StoreError::HarnessCannotBeDisabled { harness } => ApiError::bad_request(
            "harness_always_allowed",
            format!(
                "{} cannot be disabled.",
                catalog_to_harness(harness).display_name()
            ),
        ),
        other => ApiError::from_store(other),
    }
}

fn build_consent_response(records: Vec<HarnessConsentRecord>) -> HarnessConsentResponse {
    let harnesses = records
        .into_iter()
        .map(|record| {
            let id = catalog_to_harness(record.harness);
            HarnessConsentEntryDto {
                harness: id,
                allowed: record.allowed,
                nonfree: id.is_nonfree(),
                display_name: id.display_name().to_owned(),
                vendor: id.vendor().map(str::to_owned),
                package_name: id.package_name().to_owned(),
                updated_at: record.updated_at,
            }
        })
        .collect();
    HarnessConsentResponse { harnesses }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use beamshift_contracts::ManagerHarnessId;
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::manager_catalog::CatalogHarness;
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{build_consent_response, ensure_entrypoint_allowed};
    use crate::manager_api::{ManagerApiError, ensure_manager_harness_allowed};
    use crate::manager_catalog::catalog_to_harness;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up harness consent test temp dir"
                );
            }
        }
    }

    #[test]
    fn unconsented_nonfree_harnesses_are_omitted_from_discovery_and_rejected_by_manager_and_launcher()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-consent-enforcement")?;
        let store = SqliteStore::open(&dir.path)?;

        let allowed = store.allowed_harnesses()?;
        let discovery_targets: Vec<ManagerHarnessId> =
            allowed.iter().copied().map(catalog_to_harness).collect();
        assert_eq!(discovery_targets, vec![ManagerHarnessId::Pi]);

        assert!(ensure_manager_harness_allowed(&allowed, ManagerHarnessId::Pi).is_ok());
        for blocked in [ManagerHarnessId::Cc, ManagerHarnessId::Agy] {
            let err = ensure_manager_harness_allowed(&allowed, blocked);
            assert!(matches!(
                err,
                Err(ManagerApiError::HarnessConsentRequired { harness }) if harness == blocked
            ));
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::FORBIDDEN);
            }
        }

        assert!(ensure_entrypoint_allowed(&store, None).is_ok());
        assert!(ensure_entrypoint_allowed(&store, Some("")).is_ok());
        assert!(ensure_entrypoint_allowed(&store, Some("shell")).is_ok());
        assert!(ensure_entrypoint_allowed(&store, Some("pi")).is_ok());
        for blocked_ep in ["cc", "10x", "agy"] {
            let err = ensure_entrypoint_allowed(&store, Some(blocked_ep));
            assert!(err.is_err());
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::FORBIDDEN);
            }
        }
        for unknown_ep in ["bash", "bogus"] {
            let err = ensure_entrypoint_allowed(&store, Some(unknown_ep));
            assert!(err.is_err());
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::BAD_REQUEST);
            }
        }
        Ok(())
    }

    #[test]
    fn unlock_persists_across_reopen_and_revoke_blocks_again() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-consent-lifecycle")?;
        {
            let store = SqliteStore::open(&dir.path)?;
            assert!(store.set_harness_consent(CatalogHarness::Cc, true)?);
        }

        let reopened = SqliteStore::open(&dir.path)?;
        let allowed = reopened.allowed_harnesses()?;
        assert_eq!(allowed, vec![CatalogHarness::Pi, CatalogHarness::Cc]);
        assert!(ensure_manager_harness_allowed(&allowed, ManagerHarnessId::Cc).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, Some("cc")).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, Some("10x")).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, Some("agy")).is_err());

        let response = build_consent_response(reopened.list_harness_consents()?);
        assert_eq!(response.harnesses.len(), 3);
        assert_eq!(response.harnesses[0].harness, ManagerHarnessId::Pi);
        assert!(response.harnesses[0].allowed);
        assert!(!response.harnesses[0].nonfree);
        assert_eq!(response.harnesses[1].harness, ManagerHarnessId::Cc);
        assert!(response.harnesses[1].allowed);
        assert!(response.harnesses[1].nonfree);
        assert_eq!(response.harnesses[2].harness, ManagerHarnessId::Agy);
        assert!(!response.harnesses[2].allowed);
        assert!(response.harnesses[2].nonfree);

        reopened.revoke_all_nonfree_harnesses()?;
        let after_revoke = reopened.allowed_harnesses()?;
        assert_eq!(after_revoke, vec![CatalogHarness::Pi]);
        assert!(ensure_manager_harness_allowed(&after_revoke, ManagerHarnessId::Cc).is_err());
        assert!(ensure_entrypoint_allowed(&reopened, Some("cc")).is_err());
        assert!(ensure_entrypoint_allowed(&reopened, Some("10x")).is_err());
        Ok(())
    }
}
