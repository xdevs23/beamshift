// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use beamshift_contracts::{HarnessId, InvalidHarnessId};
use beamshift_registry::{DuplicateRegistration, LayerRegistry, Registry};
use futures_util::future::join_all;

use crate::descriptor::HarnessDescriptor;
use crate::driver::{HarnessDriver, HarnessModel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessLayerError {
    InvalidHarnessId {
        display_name: &'static str,
        source: InvalidHarnessId,
    },
    DuplicateHarness {
        source: DuplicateRegistration<HarnessId>,
    },
}

impl fmt::Display for HarnessLayerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHarnessId {
                display_name,
                source,
            } => {
                write!(
                    formatter,
                    "invalid harness descriptor id for '{display_name}': {source}"
                )
            }
            Self::DuplicateHarness { source } => {
                write!(formatter, "duplicate harness registration: {source}")
            }
        }
    }
}

impl Error for HarnessLayerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidHarnessId { source, .. } => Some(source),
            Self::DuplicateHarness { source } => Some(source),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHarnessModels {
    pub id: HarnessId,
    pub models: Vec<HarnessModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessProbeError {
    pub harness: HarnessId,
    pub message: String,
}

pub struct HarnessLayer {
    drivers: LayerRegistry<HarnessId, Arc<dyn HarnessDriver>>,
}

impl HarnessLayer {
    pub fn from_registry(registry: &Registry) -> Result<Self, HarnessLayerError> {
        let mut entries: Vec<(HarnessId, Arc<dyn HarnessDriver>)> = Vec::new();
        for driver in registry.all::<dyn HarnessDriver>() {
            let descriptor = driver.descriptor();
            let id =
                descriptor
                    .harness_id()
                    .map_err(|source| HarnessLayerError::InvalidHarnessId {
                        display_name: descriptor.display_name,
                        source,
                    })?;
            entries.push((id, Arc::clone(driver)));
        }

        entries.sort_by(|(left_id, left_driver), (right_id, right_driver)| {
            left_driver
                .descriptor()
                .sort_order
                .cmp(&right_driver.descriptor().sort_order)
                .then_with(|| left_id.as_str().cmp(right_id.as_str()))
        });

        let mut drivers = LayerRegistry::new();
        for (id, driver) in entries {
            drivers
                .register(id, driver)
                .map_err(|source| HarnessLayerError::DuplicateHarness { source })?;
        }

        Ok(Self { drivers })
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.drivers.is_empty()
    }

    #[must_use]
    pub fn all(&self) -> impl ExactSizeIterator<Item = &Arc<dyn HarnessDriver>> {
        self.drivers.values()
    }

    #[must_use]
    pub fn available(&self) -> Vec<Arc<dyn HarnessDriver>> {
        self.all()
            .filter(|driver| driver.is_available())
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn get(&self, id: &HarnessId) -> Option<Arc<dyn HarnessDriver>> {
        self.drivers.get(id).cloned()
    }

    #[must_use]
    pub fn descriptors(&self) -> Vec<&'static HarnessDescriptor> {
        self.drivers
            .values()
            .map(|driver| driver.descriptor())
            .collect()
    }

    pub async fn discover(
        &self,
        requested: &[HarnessId],
    ) -> (Vec<DiscoveredHarnessModels>, Vec<HarnessProbeError>) {
        if requested.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let targets: Vec<HarnessId> = requested.to_vec();

        let futures = targets.into_iter().map(|harness_id| {
            let driver = self.get(&harness_id);
            async move {
                let Some(driver) = driver else {
                    return Err(HarnessProbeError {
                        message: format!("unsupported harness: {harness_id}"),
                        harness: harness_id,
                    });
                };
                match driver.discover_models().await {
                    Ok(models) => Ok(DiscoveredHarnessModels {
                        id: harness_id,
                        models,
                    }),
                    Err(err) => Err(HarnessProbeError {
                        harness: harness_id,
                        message: err.to_string(),
                    }),
                }
            }
        });

        let mut harnesses = Vec::new();
        let mut errors = Vec::new();
        for outcome in join_all(futures).await {
            match outcome {
                Ok(harness) => harnesses.push(harness),
                Err(error) => errors.push(error),
            }
        }
        (harnesses, errors)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
    use beamshift_registry::Registry;

    use crate::descriptor::{
        ForkSupport, HarnessCapabilities, HarnessDescriptor, ImagePromptSupport,
    };
    use crate::driver::{
        BoxFuture, DriverError, HarnessDriver, HarnessModel, SessionStartSpec, StartedSession,
        TurnEventSink,
    };

    use super::{HarnessLayer, HarnessLayerError};

    #[derive(Debug)]
    enum LayerTestError {
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for LayerTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for LayerTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<HarnessLayerError> for LayerTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for LayerTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    const CAPS: HarnessCapabilities = HarnessCapabilities {
        fork: ForkSupport::Unsupported,
        native_compact: false,
        native_session_resume: false,
        image_prompt_support: ImagePromptSupport::Unsupported,
    };

    const ALPHA_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "alpha",
        display_name: "Alpha",
        short_label: "AL",
        vendor: None,
        package_name: "alpha-pkg",
        binary_name: "alpha-bin",
        binary_env_var: "BEAMSHIFT_ALPHA_BIN",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--brand",
        default_nonfree: false,
        sort_order: 20,
        capabilities: CAPS,
    };

    const BETA_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "beta",
        display_name: "Beta",
        short_label: "BE",
        vendor: Some("Beta Corp"),
        package_name: "beta-pkg",
        binary_name: "beta-bin",
        binary_env_var: "BEAMSHIFT_BETA_BIN",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--info",
        default_nonfree: true,
        sort_order: 10,
        capabilities: CAPS,
    };

    const GAMMA_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "gamma",
        display_name: "Gamma",
        short_label: "GA",
        vendor: None,
        package_name: "gamma-pkg",
        binary_name: "gamma-bin",
        binary_env_var: "BEAMSHIFT_GAMMA_BIN",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--live",
        default_nonfree: false,
        sort_order: 20,
        capabilities: CAPS,
    };

    const INVALID_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "Bad/Id",
        display_name: "Bad",
        short_label: "BD",
        vendor: None,
        package_name: "bad-pkg",
        binary_name: "bad-bin",
        binary_env_var: "BEAMSHIFT_BAD_BIN",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--brand",
        default_nonfree: false,
        sort_order: 50,
        capabilities: CAPS,
    };

    struct FakeDriver {
        descriptor: &'static HarnessDescriptor,
        available: bool,
        discover_calls: Arc<AtomicUsize>,
    }

    impl HarnessDriver for FakeDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn is_available(&self) -> bool {
            self.available
        }

        fn discover_models(&self) -> BoxFuture<'_, Result<Vec<HarnessModel>, DriverError>> {
            let calls = Arc::clone(&self.discover_calls);
            let descriptor = self.descriptor;
            Box::pin(async move {
                let prior = calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(prior, 0);
                Ok(vec![HarnessModel {
                    id: format!("{}-model", descriptor.id),
                    name: descriptor.display_name.to_owned(),
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                }])
            })
        }

        fn start_session(
            &self,
            spec: SessionStartSpec,
            events: Arc<dyn TurnEventSink>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            drop(spec);
            drop(events);
            Box::pin(async { Err(DriverError::SessionClosed) })
        }
    }

    #[tokio::test]
    async fn layer_sorts_deterministically_filters_availability_and_probes_requested_only()
    -> Result<(), LayerTestError> {
        let alpha_calls = Arc::new(AtomicUsize::new(0));
        let beta_calls = Arc::new(AtomicUsize::new(0));
        let gamma_calls = Arc::new(AtomicUsize::new(0));

        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &GAMMA_DESC,
            available: false,
            discover_calls: Arc::clone(&gamma_calls),
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &ALPHA_DESC,
            available: true,
            discover_calls: Arc::clone(&alpha_calls),
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &BETA_DESC,
            available: true,
            discover_calls: Arc::clone(&beta_calls),
        }));

        let layer = HarnessLayer::from_registry(&registry)?;
        let ids: Vec<&str> = layer.descriptors().iter().map(|desc| desc.id).collect();
        assert_eq!(ids, vec!["beta", "alpha", "gamma"]);

        let available_ids: Vec<&str> = layer
            .available()
            .iter()
            .map(|driver| driver.descriptor().id)
            .collect();
        assert_eq!(available_ids, vec!["beta", "alpha"]);

        let (empty_harnesses, empty_errors) = layer.discover(&[]).await;
        assert!(empty_harnesses.is_empty());
        assert!(empty_errors.is_empty());
        assert_eq!(alpha_calls.load(Ordering::SeqCst), 0);
        assert_eq!(beta_calls.load(Ordering::SeqCst), 0);
        assert_eq!(gamma_calls.load(Ordering::SeqCst), 0);

        let beta_id = HarnessId::parse("beta")?;
        let (beta_only, beta_errors) = layer.discover(std::slice::from_ref(&beta_id)).await;
        assert!(beta_errors.is_empty());
        assert_eq!(beta_only.len(), 1);
        assert_eq!(beta_only[0].id, beta_id);
        assert_eq!(beta_calls.load(Ordering::SeqCst), 1);
        assert_eq!(alpha_calls.load(Ordering::SeqCst), 0);
        assert_eq!(gamma_calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn layer_rejects_duplicate_and_invalid_harness_ids() {
        let mut dup_registry = Registry::new();
        dup_registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &ALPHA_DESC,
            available: true,
            discover_calls: Arc::new(AtomicUsize::new(0)),
        }));
        dup_registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &ALPHA_DESC,
            available: true,
            discover_calls: Arc::new(AtomicUsize::new(0)),
        }));
        assert!(matches!(
            HarnessLayer::from_registry(&dup_registry),
            Err(HarnessLayerError::DuplicateHarness { .. })
        ));

        let mut invalid_registry = Registry::new();
        invalid_registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &INVALID_DESC,
            available: true,
            discover_calls: Arc::new(AtomicUsize::new(0)),
        }));
        assert!(matches!(
            HarnessLayer::from_registry(&invalid_registry),
            Err(HarnessLayerError::InvalidHarnessId { .. })
        ));
    }
}
