// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
#[cfg(feature = "terminal-session-import")]
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::{HarnessId, InvalidHarnessId, SlashCommandDescriptor};
use beamshift_registry::{DuplicateRegistration, LayerRegistry, Registry};
use futures_util::future::join_all;

use crate::auth::{HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus};
use crate::descriptor::HarnessDescriptor;
use crate::driver::{HarnessDriver, HarnessModel};
use crate::manifest::HarnessManifest;
use crate::model_identity::HarnessModelAlias;
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    TerminalSessionDiscoveryEnv, TerminalSessionError, TerminalSessionTranscript,
};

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
    pub commands: Option<Vec<SlashCommandDescriptor>>,
    pub model_aliases: Vec<HarnessModelAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessProbeError {
    pub harness: HarnessId,
    pub message: String,
}

pub struct HarnessLayer {
    drivers: LayerRegistry<HarnessId, Arc<dyn HarnessDriver>>,
    manifest: HarnessManifest,
}

impl HarnessLayer {
    pub fn from_registry(
        registry: &Registry,
        manifest: HarnessManifest,
    ) -> Result<Self, HarnessLayerError> {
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

        Ok(Self { drivers, manifest })
    }

    #[must_use]
    pub const fn manifest(&self) -> &HarnessManifest {
        &self.manifest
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
            .filter(|driver| driver.is_available(&self.manifest))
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

    #[must_use]
    pub fn auth_spec(&self, id: &HarnessId) -> Option<HarnessAuthSpec> {
        self.get(id).and_then(|driver| driver.auth_spec())
    }

    #[must_use]
    pub fn login_args_for(&self, id: &HarnessId, provider: Option<&str>) -> Option<Vec<String>> {
        self.get(id)
            .and_then(|driver| driver.login_args_for(provider))
    }

    #[must_use]
    pub fn canonical_model_slug(
        &self,
        id: &HarnessId,
        wire_model_id: &str,
    ) -> crate::model_identity::CanonicalModelSlug {
        self.get(id).map_or_else(
            || {
                crate::model_identity::CanonicalModelSlug::new(
                    crate::model_identity::normalize_wire_model_id(wire_model_id),
                )
            },
            |driver| driver.canonical_model_slug(wire_model_id),
        )
    }

    #[must_use]
    pub fn is_native_canonical_model(
        &self,
        id: &HarnessId,
        canonical_slug: &crate::model_identity::CanonicalModelSlug,
    ) -> bool {
        self.get(id)
            .is_some_and(|driver| driver.is_native_canonical_model(canonical_slug))
    }

    pub async fn check_auth_with_command(
        &self,
        id: &HarnessId,
        program: &OsStr,
        prefix_args: &[OsString],
        target: HarnessAuthCheckTarget<'_>,
    ) -> HarnessAuthStatus {
        let Some(driver) = self.get(id) else {
            return HarnessAuthStatus::Unknown {
                reason: format!("unsupported harness: {id}"),
            };
        };
        driver
            .check_auth_with_command(program, prefix_args, target)
            .await
    }

    #[cfg(feature = "terminal-session-import")]
    #[must_use]
    pub fn discover_terminal_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
        harness_filter: Option<&HarnessId>,
    ) -> Vec<DiscoveredTerminalSession> {
        let mut sessions = Vec::new();
        for driver in self.all() {
            if let Some(filter) = harness_filter
                && driver.descriptor().id != filter.as_str()
            {
                continue;
            }
            if let Some(store) = driver.terminal_session_store() {
                sessions.extend(store.discover_sessions(project_paths, env));
            }
        }
        sessions
    }

    #[cfg(feature = "terminal-session-import")]
    #[must_use]
    pub fn find_terminal_session(
        &self,
        harness: &HarnessId,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        self.get(harness)?
            .terminal_session_store()?
            .find_session(project_paths, session_id, env)
    }

    #[cfg(feature = "terminal-session-import")]
    pub fn read_terminal_session_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        let Some(driver) = self.get(&session.harness) else {
            return Err(TerminalSessionError::Unsupported {
                harness: session.harness.clone(),
            });
        };
        let Some(store) = driver.terminal_session_store() else {
            return Err(TerminalSessionError::Unsupported {
                harness: session.harness.clone(),
            });
        };
        store.read_transcript(session)
    }

    #[cfg(feature = "terminal-session-import")]
    pub fn prepare_imported_session_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        let Some(driver) = self.get(&session.harness) else {
            return Err(TerminalSessionError::Unsupported {
                harness: session.harness.clone(),
            });
        };
        let Some(store) = driver.terminal_session_store() else {
            return Err(TerminalSessionError::Unsupported {
                harness: session.harness.clone(),
            });
        };
        store.prepare_imported_fork(session, conversation_session_dir)
    }

    #[cfg(feature = "terminal-session-import")]
    #[must_use]
    pub fn imported_session_vm_mount(
        &self,
        harness: &HarnessId,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        self.get(harness)?
            .terminal_session_store()?
            .imported_vm_mount(request)
    }

    #[cfg(feature = "terminal-session-import")]
    #[must_use]
    pub fn allowed_terminal_session_source_roots(
        &self,
        harness: &HarnessId,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        self.get(harness)
            .and_then(|driver| {
                driver
                    .terminal_session_store()
                    .map(|store| store.allowed_source_roots(project_paths, env))
            })
            .unwrap_or_default()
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
            let manifest = &self.manifest;
            async move {
                let Some(driver) = driver else {
                    return Err(HarnessProbeError {
                        message: format!("unsupported harness: {harness_id}"),
                        harness: harness_id,
                    });
                };
                match driver.discover(manifest).await {
                    Ok(discovery) => Ok(DiscoveredHarnessModels {
                        id: harness_id,
                        models: discovery.models,
                        commands: discovery.commands,
                        model_aliases: discovery.model_aliases,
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
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::OsString;
    use std::fmt;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
    use beamshift_registry::Registry;
    use uuid::Uuid;

    use crate::descriptor::{
        CancelSessionPolicy, CompactSupport, ForkSupport, HarnessCapabilities, HarnessDescriptor,
        ImagePromptSupport,
    };
    use crate::driver::{
        BoxFuture, DriverError, DriverTurnEvent, HarnessDiscovery, HarnessDriver, HarnessModel,
        SessionStartSpec, StartedSession, TurnEventSink,
    };
    use crate::manifest::{HarnessManifest, HarnessManifestEntry, HarnessManifestError};
    use crate::process::{is_descriptor_available, resolve_harness_program};

    use super::{HarnessLayer, HarnessLayerError};

    #[derive(Debug)]
    enum LayerTestError {
        Io(std::io::Error),
        Layer(HarnessLayerError),
        Manifest(HarnessManifestError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for LayerTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::Manifest(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for LayerTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::Manifest(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for LayerTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<HarnessLayerError> for LayerTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<HarnessManifestError> for LayerTestError {
        fn from(err: HarnessManifestError) -> Self {
            Self::Manifest(err)
        }
    }

    impl From<InvalidHarnessId> for LayerTestError {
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
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    const CAPS: HarnessCapabilities = HarnessCapabilities {
        fork: ForkSupport::Unsupported,
        compact: CompactSupport::Unsupported,
        native_session_resume: false,
        image_prompt_support: ImagePromptSupport::Unsupported,
        loads_guest_vm_prompt_natively: false,
        supports_mid_turn_steer: false,
        cancel_session_policy: CancelSessionPolicy::KeepSession,
    };

    const ALPHA_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "alpha",
        display_name: "Alpha",
        short_label: "AL",
        vendor: None,
        package_name: "alpha-pkg",
        binary_name: "alpha-bin",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--brand",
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
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--info",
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
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--live",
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
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--brand",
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

        fn is_available(&self, manifest: &HarnessManifest) -> bool {
            assert_eq!(manifest.binary_for(self.descriptor), None);
            self.available
        }

        fn discover(
            &self,
            manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
            assert_eq!(manifest.binary_for(self.descriptor), None);
            let calls = Arc::clone(&self.discover_calls);
            let descriptor = self.descriptor;
            Box::pin(async move {
                let prior = calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(prior, 0);
                Ok(HarnessDiscovery {
                    models: vec![HarnessModel {
                        id: format!("{}-model", descriptor.id),
                        name: descriptor.display_name.to_owned(),
                        provider: None,
                        context: None,
                        default_effort: ReasoningEffortLevel::Medium,
                        supported_efforts: vec![ReasoningEffortLevel::Medium],
                    }],
                    commands: None,
                    model_aliases: Vec::new(),
                })
            })
        }

        fn start_session(
            &self,
            spec: SessionStartSpec,
            manifest: &HarnessManifest,
            events: Arc<dyn TurnEventSink>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            assert_eq!(manifest.binary_for(self.descriptor), None);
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

        let layer = HarnessLayer::from_registry(&registry, HarnessManifest::default())?;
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

    struct ManifestRecordingDriver {
        descriptor: &'static HarnessDescriptor,
        discovered_programs: Arc<Mutex<Vec<OsString>>>,
        started_programs: Arc<Mutex<Vec<OsString>>>,
    }

    impl HarnessDriver for ManifestRecordingDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn discover(
            &self,
            manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
            let program = resolve_harness_program(self.descriptor, manifest);
            if let Ok(mut guard) = self.discovered_programs.lock() {
                guard.push(program);
            }
            let descriptor = self.descriptor;
            Box::pin(async move {
                Ok(HarnessDiscovery {
                    models: vec![HarnessModel {
                        id: format!("{}-model", descriptor.id),
                        name: descriptor.display_name.to_owned(),
                        provider: None,
                        context: None,
                        default_effort: ReasoningEffortLevel::Medium,
                        supported_efforts: vec![ReasoningEffortLevel::Medium],
                    }],
                    commands: None,
                    model_aliases: Vec::new(),
                })
            })
        }

        fn start_session(
            &self,
            spec: SessionStartSpec,
            manifest: &HarnessManifest,
            events: Arc<dyn TurnEventSink>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            let program = resolve_harness_program(self.descriptor, manifest);
            if let Ok(mut guard) = self.started_programs.lock() {
                guard.push(program);
            }
            drop(spec);
            drop(events);
            Box::pin(async { Err(DriverError::SessionClosed) })
        }
    }

    struct NoopSink;

    impl TurnEventSink for NoopSink {
        fn emit(&self, event: DriverTurnEvent) {
            tracing::debug!(turn_id = %event.turn_id, "noop test sink received turn event");
        }

        fn update_commands(&self, commands: Vec<beamshift_contracts::SlashCommandDescriptor>) {
            tracing::debug!(
                count = commands.len(),
                "noop test sink received command update"
            );
        }
    }

    fn write_probe_file(path: &std::path::Path, mode: u32) -> Result<String, std::io::Error> {
        fs::write(path, b"#!/bin/sh\n")?;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(path.to_string_lossy().into_owned())
    }

    fn recorded_programs(records: &Mutex<Vec<OsString>>) -> Vec<OsString> {
        records
            .lock()
            .ok()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn layer_passes_populated_manifest_binaries_to_availability_discover_and_get()
    -> Result<(), LayerTestError> {
        let dir = TempDirGuard::new("beamshift-layer-manifest")?;
        let alpha_exec_str = write_probe_file(&dir.path.join("alpha-real"), 0o755)?;
        let beta_non_exec_str = write_probe_file(&dir.path.join("beta-non-exec"), 0o644)?;

        let alpha_id = HarnessId::parse("alpha")?;
        let beta_id = HarnessId::parse("beta")?;
        let manifest = HarnessManifest::new(
            BTreeMap::from([(
                beta_id,
                HarnessManifestEntry {
                    nonfree: true,
                    binary: Some(beta_non_exec_str),
                },
            )]),
            BTreeMap::from([(
                String::from("alpha-pkg"),
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(alpha_exec_str.clone()),
                },
            )]),
        )?;

        assert!(is_descriptor_available(&ALPHA_DESC, &manifest));
        assert!(!is_descriptor_available(&BETA_DESC, &manifest));

        let alpha_discovered = Arc::new(Mutex::new(Vec::new()));
        let alpha_started = Arc::new(Mutex::new(Vec::new()));
        let beta_discovered = Arc::new(Mutex::new(Vec::new()));
        let beta_started = Arc::new(Mutex::new(Vec::new()));

        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(ManifestRecordingDriver {
            descriptor: &ALPHA_DESC,
            discovered_programs: Arc::clone(&alpha_discovered),
            started_programs: Arc::clone(&alpha_started),
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(ManifestRecordingDriver {
            descriptor: &BETA_DESC,
            discovered_programs: Arc::clone(&beta_discovered),
            started_programs: Arc::clone(&beta_started),
        }));

        let layer = HarnessLayer::from_registry(&registry, manifest)?;
        let available_ids: Vec<&str> = layer
            .available()
            .iter()
            .map(|driver| driver.descriptor().id)
            .collect();
        assert_eq!(available_ids, vec!["alpha"]);

        let (discovered, errors) = layer.discover(std::slice::from_ref(&alpha_id)).await;
        assert!(errors.is_empty());
        assert_eq!(discovered.len(), 1);
        assert_eq!(
            recorded_programs(&alpha_discovered),
            vec![OsString::from(&alpha_exec_str)]
        );
        assert!(beta_discovered.lock().is_ok_and(|guard| guard.is_empty()));

        let driver = layer.get(&alpha_id);
        assert!(driver.is_some());
        if let Some(driver) = driver {
            let start_res = driver
                .start_session(
                    SessionStartSpec {
                        harness: alpha_id,
                        cwd: String::from("/tmp"),
                        session_dir: String::from("/tmp"),
                        attachments_root: None,
                        resume_session_id: None,
                        fork_on_resume: false,
                        model: String::from("alpha-model"),
                        reasoning_effort: ReasoningEffortLevel::Medium,
                        system_prompt_append: None,
                        mcp_config_path: None,
                        beamshift_mcp_config_path: None,
                        tool_policy: crate::SessionToolPolicy {
                            disable_subagents: false,
                            disable_tools: false,
                            read_only: false,
                        },
                    },
                    layer.manifest(),
                    Arc::new(NoopSink),
                )
                .await;
            assert!(matches!(start_res, Err(DriverError::SessionClosed)));
        }
        assert_eq!(
            recorded_programs(&alpha_started),
            vec![OsString::from(&alpha_exec_str)]
        );
        assert!(beta_started.lock().is_ok_and(|guard| guard.is_empty()));
        assert!(layer.manifest().is_nonfree(&BETA_DESC));
        assert!(!layer.manifest().is_nonfree(&ALPHA_DESC));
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
            HarnessLayer::from_registry(&dup_registry, HarnessManifest::default()),
            Err(HarnessLayerError::DuplicateHarness { .. })
        ));

        let mut invalid_registry = Registry::new();
        invalid_registry.push::<dyn HarnessDriver>(Arc::new(FakeDriver {
            descriptor: &INVALID_DESC,
            available: true,
            discover_calls: Arc::new(AtomicUsize::new(0)),
        }));
        assert!(matches!(
            HarnessLayer::from_registry(&invalid_registry, HarnessManifest::default()),
            Err(HarnessLayerError::InvalidHarnessId { .. })
        ));
    }
}
