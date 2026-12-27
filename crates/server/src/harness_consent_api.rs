// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use beamshift_contracts::{HarnessConsentResponse, HarnessId, SetHarnessConsentRequest};
use beamshift_core::access::Permission;
use beamshift_store::SqliteStore;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::{ConsentPolicyError, HarnessPolicy, InvalidEntrypoint};
use crate::routes::ServerContext;

pub async fn list_consents(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let entries = run_storage(&context.store, move |store| {
        harnesses.list_consents(store).map_err(ApiError::from_store)
    })
    .await?;
    Ok(Json(HarnessConsentResponse { harnesses: entries }))
}

pub async fn set_consent(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_harness): Path<String>,
    Json(payload): Json<SetHarnessConsentRequest>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harness = HarnessId::parse(raw_harness.trim())
        .map_err(|_| ApiError::bad_request("unknown_harness", "Unknown harness."))?;
    let harnesses = Arc::clone(&context.harnesses);
    let target = harness.clone();
    let (newly_allowed, entries) = run_storage(&context.store, move |store| {
        harnesses
            .set_consent(store, &target, payload.allowed)
            .map_err(map_consent_policy_error)
    })
    .await?;

    if newly_allowed {
        let allowed_harnesses = entries
            .iter()
            .filter(|entry| entry.allowed)
            .map(|entry| entry.harness.clone())
            .collect();
        context
            .manager_vms
            .spawn_background_catalog_refresh_for(allowed_harnesses);
    } else if !payload.allowed {
        context
            .manager_vms
            .cancel_discoveries_with_harness(&harness)
            .await;
        context
            .manager_runner
            .cancel_turns_for_harness(&harness)
            .await;
    }
    Ok(Json(HarnessConsentResponse { harnesses: entries }))
}

pub async fn revoke_nonfree(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HarnessConsentResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let entries = run_storage(&context.store, move |store| {
        harnesses
            .revoke_all_nonfree(store)
            .map_err(ApiError::from_store)
    })
    .await?;

    context.manager_vms.cancel_nonfree_discoveries().await;
    context.manager_runner.cancel_turns_for_nonfree().await;
    Ok(Json(HarnessConsentResponse { harnesses: entries }))
}

pub(crate) async fn ensure_entrypoint_allowed_async(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    entrypoint: Option<&str>,
) -> Result<(), ApiError> {
    let harnesses = Arc::clone(harnesses);
    let owned = entrypoint.map(str::to_owned);
    run_storage(store, move |s| {
        ensure_entrypoint_allowed(s, &harnesses, owned.as_deref())
    })
    .await
}

pub(crate) fn ensure_entrypoint_allowed(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    entrypoint: Option<&str>,
) -> Result<(), ApiError> {
    let Some(harness) = harnesses
        .classify_terminal_entrypoint(entrypoint)
        .map_err(InvalidEntrypoint::into_api_error)?
    else {
        return Ok(());
    };
    if !harnesses.is_nonfree(&harness) {
        return Ok(());
    }
    let allowed = harnesses
        .is_harness_allowed(store, &harness)
        .map_err(ApiError::from_store)?;
    if !allowed {
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{} requires consent before launching",
                harnesses.display_name(&harness)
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

fn map_consent_policy_error(err: ConsentPolicyError) -> ApiError {
    match err {
        ConsentPolicyError::UnknownHarness => {
            ApiError::bad_request("unknown_harness", "Unknown harness.")
        }
        ConsentPolicyError::CannotDisableFreeHarness { display_name } => ApiError::bad_request(
            "harness_always_allowed",
            format!("{display_name} cannot be disabled."),
        ),
        ConsentPolicyError::Store(source) => ApiError::from_store(source),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use std::sync::Arc;

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_harness::{HarnessLayerError, HarnessManifest};
    use beamshift_store::{SqliteStore, StoreError};
    use uuid::Uuid;

    use super::ensure_entrypoint_allowed;
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::harness_policy::{ConsentPolicyError, HarnessPolicy};
    use crate::manager_api::{ManagerApiError, ensure_manager_harness_allowed};

    #[derive(Debug)]
    enum ConsentApiTestError {
        Io(std::io::Error),
        Store(StoreError),
        Policy(ConsentPolicyError),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for ConsentApiTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Policy(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ConsentApiTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Policy(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for ConsentApiTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for ConsentApiTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<ConsentPolicyError> for ConsentApiTestError {
        fn from(err: ConsentPolicyError) -> Self {
            Self::Policy(err)
        }
    }

    impl From<HarnessLayerError> for ConsentApiTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for ConsentApiTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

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
    fn cold_start_consents_and_entrypoints_derive_from_registered_descriptors()
    -> Result<(), ConsentApiTestError> {
        let dir = TempDirGuard::new("beamshift-consent-cold-start")?;
        let store = SqliteStore::open(&dir.path)?;
        let layer = Arc::new(beamshift_harnesses::load_harness_layer(
            HarnessManifest::default(),
        )?);
        let descriptors = layer.descriptors();
        let policy = HarnessPolicy::new(layer);

        let consents = policy.list_consents(&store)?;
        let descriptor_ids: Vec<&str> = descriptors.iter().map(|desc| desc.id).collect();
        let consent_ids: Vec<&str> = consents
            .iter()
            .map(|entry| entry.harness.as_str())
            .collect();
        assert_eq!(consent_ids, descriptor_ids);
        assert_ne!(
            consents,
            [] as [beamshift_contracts::HarnessConsentEntryDto; 0]
        );

        let entrypoints = policy.terminal_entrypoints();
        assert_eq!(
            entrypoints.last().map(|ep| (ep.id.as_str(), &ep.harness)),
            Some(("shell", &None))
        );
        let expected_ep_count: usize = descriptors
            .iter()
            .map(|desc| desc.terminal_entrypoints.len())
            .sum::<usize>()
            + 1;
        assert_eq!(entrypoints.len(), expected_ep_count);
        for ep in &entrypoints[..entrypoints.len() - 1] {
            assert!(
                ep.harness
                    .as_ref()
                    .is_some_and(|id| policy.is_registered(id))
            );
        }
        Ok(())
    }

    #[test]
    fn unconsented_nonfree_harnesses_are_omitted_from_discovery_and_rejected_by_manager_and_launcher()
    -> Result<(), ConsentApiTestError> {
        let dir = TempDirGuard::new("beamshift-consent-enforcement")?;
        let store = SqliteStore::open(&dir.path)?;
        let policy = test_harness_policy()?;

        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let allowed = policy.allowed_harnesses(&store)?;
        assert_eq!(allowed, vec![pi.clone()]);

        assert!(ensure_manager_harness_allowed(&policy, &allowed, &pi).is_ok());
        for blocked in [&cc, &agy] {
            let err = ensure_manager_harness_allowed(&policy, &allowed, blocked);
            assert!(matches!(
                err,
                Err(ManagerApiError::HarnessConsentRequired { ref harness, ref display_name })
                    if harness == blocked && display_name == policy.display_name(blocked)
            ));
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::FORBIDDEN);
            }
        }

        assert!(ensure_entrypoint_allowed(&store, &policy, None).is_ok());
        assert!(ensure_entrypoint_allowed(&store, &policy, Some("")).is_ok());
        assert!(ensure_entrypoint_allowed(&store, &policy, Some("shell")).is_ok());
        assert!(ensure_entrypoint_allowed(&store, &policy, Some("pi")).is_ok());
        for blocked_ep in ["cc", "10x", "agy"] {
            let err = ensure_entrypoint_allowed(&store, &policy, Some(blocked_ep));
            assert!(err.is_err());
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::FORBIDDEN);
            }
        }
        for unknown_ep in ["bash", "bogus"] {
            let err = ensure_entrypoint_allowed(&store, &policy, Some(unknown_ep));
            assert!(err.is_err());
            if let Err(api_err) = err {
                assert_eq!(api_err.into_response().status(), StatusCode::BAD_REQUEST);
            }
        }
        Ok(())
    }

    #[test]
    fn unlock_persists_across_reopen_and_revoke_blocks_again() -> Result<(), ConsentApiTestError> {
        let dir = TempDirGuard::new("beamshift-consent-lifecycle")?;
        let policy = test_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        {
            let store = SqliteStore::open(&dir.path)?;
            let (newly_allowed, _) = policy.set_consent(&store, &cc, true)?;
            assert!(newly_allowed);
            assert!(matches!(
                policy.set_consent(&store, &pi, false),
                Err(ConsentPolicyError::CannotDisableFreeHarness { .. })
            ));
        }

        let reopened = SqliteStore::open(&dir.path)?;
        let allowed = policy.allowed_harnesses(&reopened)?;
        assert_eq!(allowed, vec![pi.clone(), cc.clone()]);
        assert!(ensure_manager_harness_allowed(&policy, &allowed, &cc).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, &policy, Some("cc")).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, &policy, Some("10x")).is_ok());
        assert!(ensure_entrypoint_allowed(&reopened, &policy, Some("agy")).is_err());

        let entries = policy.list_consents(&reopened)?;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].harness, pi);
        assert!(entries[0].allowed);
        assert!(!entries[0].nonfree);
        assert_eq!(entries[1].harness, cc);
        assert!(entries[1].allowed);
        assert!(entries[1].nonfree);
        assert_eq!(entries[2].harness, agy);
        assert!(!entries[2].allowed);
        assert!(entries[2].nonfree);

        let after_revoke_entries = policy.revoke_all_nonfree(&reopened)?;
        assert!(!after_revoke_entries[1].allowed);
        let after_revoke = policy.allowed_harnesses(&reopened)?;
        assert_eq!(after_revoke, vec![pi]);
        assert!(ensure_manager_harness_allowed(&policy, &after_revoke, &cc).is_err());
        assert!(ensure_entrypoint_allowed(&reopened, &policy, Some("cc")).is_err());
        assert!(ensure_entrypoint_allowed(&reopened, &policy, Some("10x")).is_err());
        Ok(())
    }
}
