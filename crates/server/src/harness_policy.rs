// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::{
    HarnessConsentEntryDto, HarnessId, ManagerHarnessDto, SlashCommandDescriptor, VmEntrypoint,
};
use beamshift_core::harness_consent::{HarnessConsentStore, StoredHarnessConsent};
use beamshift_core::manager_catalog::CatalogCommand;
use beamshift_harness::{
    CompactSupport, DiscoveredTerminalSession, ForkSupport, HarnessAuthCheckTarget,
    HarnessAuthSpec, HarnessAuthStatus, HarnessDescriptor, HarnessLayer, ImportedSessionVmMount,
    ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv, TerminalSessionError,
    TerminalSessionTranscript, is_descriptor_available, normalize_slash_commands,
    resolve_harness_program,
};
use beamshift_store::{SqliteStore, StoreError};

use crate::api::ApiError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidEntrypoint {
    raw: String,
}

impl InvalidEntrypoint {
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Self {
        Self { raw: raw.into() }
    }

    #[must_use]
    pub fn into_api_error(self) -> ApiError {
        ApiError::bad_request(
            "unknown_entrypoint",
            format!("Unsupported entrypoint: {}.", self.raw),
        )
    }
}

#[derive(Debug)]
pub enum ConsentPolicyError {
    UnknownHarness,
    CannotDisableFreeHarness { display_name: &'static str },
    Store(StoreError),
}

impl fmt::Display for ConsentPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownHarness => formatter.write_str("unknown harness"),
            Self::CannotDisableFreeHarness { display_name } => {
                write!(formatter, "{display_name} cannot be disabled")
            }
            Self::Store(err) => err.fmt(formatter),
        }
    }
}

impl Error for ConsentPolicyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::UnknownHarness | Self::CannotDisableFreeHarness { .. } => None,
        }
    }
}

impl From<StoreError> for ConsentPolicyError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

pub struct HarnessPolicy {
    layer: Arc<HarnessLayer>,
}

impl HarnessPolicy {
    #[must_use]
    pub const fn new(layer: Arc<HarnessLayer>) -> Self {
        Self { layer }
    }

    #[must_use]
    pub fn descriptor(&self, id: &HarnessId) -> Option<&'static HarnessDescriptor> {
        self.layer.get(id).map(|driver| driver.descriptor())
    }

    #[must_use]
    pub fn auth_spec(&self, id: &HarnessId) -> Option<HarnessAuthSpec> {
        self.layer.auth_spec(id)
    }

    #[must_use]
    pub fn login_args_for(&self, id: &HarnessId, provider: Option<&str>) -> Option<Vec<String>> {
        self.layer.login_args_for(id, provider)
    }

    #[must_use]
    pub fn canonical_model_slug(
        &self,
        id: &HarnessId,
        wire_model_id: &str,
    ) -> beamshift_harness::CanonicalModelSlug {
        self.layer.canonical_model_slug(id, wire_model_id)
    }

    #[must_use]
    pub fn is_native_canonical_model(
        &self,
        id: &HarnessId,
        canonical_slug: &beamshift_harness::CanonicalModelSlug,
    ) -> bool {
        self.layer.is_native_canonical_model(id, canonical_slug)
    }

    #[must_use]
    pub fn is_available_on_host(&self, id: &HarnessId) -> bool {
        self.descriptor(id)
            .is_some_and(|desc| is_descriptor_available(desc, self.layer.manifest()))
    }

    #[must_use]
    pub fn resolve_program(&self, id: &HarnessId) -> Option<OsString> {
        self.descriptor(id)
            .map(|desc| resolve_harness_program(desc, self.layer.manifest()))
    }

    pub async fn check_auth_with_command(
        &self,
        id: &HarnessId,
        program: &OsStr,
        prefix_args: &[OsString],
        target: HarnessAuthCheckTarget<'_>,
    ) -> HarnessAuthStatus {
        self.layer
            .check_auth_with_command(id, program, prefix_args, target)
            .await
    }

    #[must_use]
    pub fn is_registered(&self, id: &HarnessId) -> bool {
        self.layer.get(id).is_some()
    }

    #[must_use]
    pub fn display_name<'a>(&self, id: &'a HarnessId) -> &'a str {
        self.descriptor(id)
            .map_or_else(|| id.as_str(), |desc| desc.display_name)
    }

    #[must_use]
    pub fn short_label<'a>(&self, id: &'a HarnessId) -> &'a str {
        self.descriptor(id)
            .map_or_else(|| id.as_str(), |desc| desc.short_label)
    }

    #[must_use]
    pub fn discover_terminal_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
        harness_filter: Option<&HarnessId>,
    ) -> Vec<DiscoveredTerminalSession> {
        self.layer
            .discover_terminal_sessions(project_paths, env, harness_filter)
    }

    #[must_use]
    pub fn find_terminal_session(
        &self,
        harness: &HarnessId,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        self.layer
            .find_terminal_session(harness, project_paths, session_id, env)
    }

    pub fn read_terminal_session_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        self.layer.read_terminal_session_transcript(session)
    }

    pub fn prepare_imported_session_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        self.layer
            .prepare_imported_session_fork(session, conversation_session_dir)
    }

    #[must_use]
    pub fn imported_session_vm_mount(
        &self,
        harness: &HarnessId,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        self.layer.imported_session_vm_mount(harness, request)
    }

    #[must_use]
    pub fn allowed_terminal_session_source_roots(
        &self,
        harness: &HarnessId,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        self.layer
            .allowed_terminal_session_source_roots(harness, project_paths, env)
    }

    #[must_use]
    pub fn is_nonfree(&self, id: &HarnessId) -> bool {
        let Some(descriptor) = self.descriptor(id) else {
            return true;
        };
        self.layer.manifest().is_nonfree(descriptor)
    }

    #[must_use]
    pub fn fork_support(&self, id: &HarnessId) -> ForkSupport {
        self.descriptor(id)
            .map_or(ForkSupport::Unsupported, |desc| desc.capabilities.fork)
    }

    #[must_use]
    pub fn compact_support(&self, id: &HarnessId) -> CompactSupport {
        self.descriptor(id)
            .map_or(CompactSupport::Unsupported, |desc| {
                desc.capabilities.compact
            })
    }

    #[must_use]
    pub fn supports_handoff_compact(&self, id: &HarnessId) -> bool {
        self.compact_support(id).supports_handoff_compact()
    }

    #[must_use]
    pub fn supports_in_place_compact(&self, id: &HarnessId) -> bool {
        self.compact_support(id).supports_in_place_compact()
    }

    #[must_use]
    pub fn in_place_compact_accepts_instructions(&self, id: &HarnessId) -> bool {
        self.compact_support(id).in_place_accepts_instructions()
    }

    #[must_use]
    pub fn supports_mid_turn_steer(&self, id: &HarnessId) -> bool {
        self.descriptor(id)
            .is_some_and(|desc| desc.capabilities.supports_mid_turn_steer)
    }

    #[must_use]
    pub fn recycle_session_after_cancel(&self, id: &HarnessId) -> bool {
        self.descriptor(id)
            .is_some_and(|desc| desc.capabilities.recycle_session_after_cancel())
    }

    #[must_use]
    pub fn registered_harness_ids(&self) -> Vec<HarnessId> {
        self.layer
            .descriptors()
            .into_iter()
            .filter_map(|desc| desc.harness_id().ok())
            .collect()
    }

    #[must_use]
    pub fn nonfree_harness_ids(&self) -> Vec<HarnessId> {
        self.registered_harness_ids()
            .into_iter()
            .filter(|id| self.is_nonfree(id))
            .collect()
    }

    #[must_use]
    pub fn sort_index(&self, id: &HarnessId) -> usize {
        self.layer
            .descriptors()
            .iter()
            .position(|desc| desc.id == id.as_str())
            .unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn mcp_schema_path_prefixes(&self) -> Vec<&'static str> {
        self.layer
            .descriptors()
            .into_iter()
            .filter_map(|desc| desc.mcp_schema_path_prefix)
            .collect()
    }

    #[must_use]
    pub fn terminal_entrypoints(&self) -> Vec<VmEntrypoint> {
        let mut entrypoints = Vec::new();
        for descriptor in self.layer.descriptors() {
            let harness = descriptor.harness_id().ok();
            for ep in descriptor.terminal_entrypoints {
                entrypoints.push(VmEntrypoint {
                    id: ep.id.to_owned(),
                    label: ep.label.to_owned(),
                    flag: ep.flag.to_owned(),
                    harness: harness.clone(),
                });
            }
        }
        entrypoints.push(VmEntrypoint {
            id: String::from("shell"),
            label: String::from("Shell"),
            flag: String::from("login shell"),
            harness: None,
        });
        entrypoints
    }

    pub fn classify_terminal_entrypoint(
        &self,
        raw: Option<&str>,
    ) -> Result<Option<HarnessId>, InvalidEntrypoint> {
        match raw.map(str::trim) {
            None | Some("" | "shell") => Ok(None),
            Some(trimmed) => {
                for descriptor in self.layer.descriptors() {
                    if descriptor.matches_entrypoint(trimmed)
                        && let Ok(id) = descriptor.harness_id()
                    {
                        return Ok(Some(id));
                    }
                }
                Err(InvalidEntrypoint::new(trimmed))
            }
        }
    }

    #[must_use]
    pub fn evaluate_consents(
        &self,
        stored: &[StoredHarnessConsent],
    ) -> Vec<HarnessConsentEntryDto> {
        let by_id: HashMap<&HarnessId, &StoredHarnessConsent> =
            stored.iter().map(|row| (&row.harness, row)).collect();
        let mut entries = Vec::new();
        for descriptor in self.layer.descriptors() {
            let Ok(id) = descriptor.harness_id() else {
                continue;
            };
            let nonfree = self.is_nonfree(&id);
            let (allowed, updated_at) = if nonfree {
                match by_id.get(&id) {
                    Some(row) => (row.allowed, Some(row.updated_at)),
                    None => (false, None),
                }
            } else {
                (true, None)
            };
            entries.push(HarnessConsentEntryDto {
                harness: id,
                allowed,
                nonfree,
                display_name: descriptor.display_name.to_owned(),
                short_label: descriptor.short_label.to_owned(),
                vendor: descriptor.vendor.map(str::to_owned),
                package_name: descriptor.package_name.to_owned(),
                accent_css_var: descriptor.accent_css_var.to_owned(),
                updated_at,
            });
        }
        entries
    }

    pub fn list_consents(
        &self,
        store: &SqliteStore,
    ) -> Result<Vec<HarnessConsentEntryDto>, StoreError> {
        let stored = store.list_stored_harness_consents()?;
        Ok(self.evaluate_consents(&stored))
    }

    pub fn allowed_harnesses(&self, store: &SqliteStore) -> Result<Vec<HarnessId>, StoreError> {
        let entries = self.list_consents(store)?;
        Ok(entries
            .into_iter()
            .filter(|entry| entry.allowed)
            .map(|entry| entry.harness)
            .collect())
    }

    pub fn is_harness_allowed(
        &self,
        store: &SqliteStore,
        id: &HarnessId,
    ) -> Result<bool, StoreError> {
        if !self.is_registered(id) {
            return Ok(false);
        }
        if !self.is_nonfree(id) {
            return Ok(true);
        }
        Ok(store
            .get_stored_harness_consent(id)?
            .is_some_and(|row| row.allowed))
    }

    pub fn set_consent(
        &self,
        store: &SqliteStore,
        id: &HarnessId,
        allowed: bool,
    ) -> Result<(bool, Vec<HarnessConsentEntryDto>), ConsentPolicyError> {
        let Some(descriptor) = self.descriptor(id) else {
            return Err(ConsentPolicyError::UnknownHarness);
        };
        if !self.is_nonfree(id) {
            if !allowed {
                return Err(ConsentPolicyError::CannotDisableFreeHarness {
                    display_name: descriptor.display_name,
                });
            }
            return Ok((false, self.list_consents(store)?));
        }
        let newly_allowed = store.set_stored_harness_consent(id, allowed)?;
        Ok((newly_allowed, self.list_consents(store)?))
    }

    pub fn revoke_all_nonfree(
        &self,
        store: &SqliteStore,
    ) -> Result<Vec<HarnessConsentEntryDto>, StoreError> {
        let nonfree = self.nonfree_harness_ids();
        store.revoke_stored_harness_consents(&nonfree)?;
        self.list_consents(store)
    }

    #[must_use]
    pub fn manager_harness_dtos(
        &self,
        allowed: &[HarnessId],
        catalog_commands: &[CatalogCommand],
    ) -> Vec<ManagerHarnessDto> {
        let mut out = Vec::new();
        for descriptor in self.layer.descriptors() {
            let Ok(id) = descriptor.harness_id() else {
                continue;
            };
            let nonfree = self.is_nonfree(&id);
            let is_allowed = !nonfree || allowed.contains(&id);
            let commands = normalize_slash_commands(
                catalog_commands
                    .iter()
                    .filter(|cmd| cmd.harness == id)
                    .map(|cmd| SlashCommandDescriptor {
                        name: cmd.name.clone(),
                        description: cmd.description.clone(),
                        argument_hint: cmd.argument_hint.clone(),
                    }),
                descriptor.capabilities.compact,
            );
            out.push(ManagerHarnessDto {
                id,
                display_name: descriptor.display_name.to_owned(),
                short_label: descriptor.short_label.to_owned(),
                vendor: descriptor.vendor.map(str::to_owned),
                package_name: descriptor.package_name.to_owned(),
                accent_css_var: descriptor.accent_css_var.to_owned(),
                nonfree,
                allowed: is_allowed,
                commands,
            });
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use beamshift_harness::{
        BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
        HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint,
        HarnessLayer, HarnessLayerError, HarnessManifest, ImagePromptSupport, SessionStartSpec,
        StartedSession, TurnEventSink,
    };
    use beamshift_registry::Registry;

    use super::HarnessPolicy;

    const SYNTHETIC_PI_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
        id: "pi",
        label: "Pi",
        flag: "--entrypoint pi",
        package_name: None,
    }];

    const SYNTHETIC_CC_ENTRYPOINTS: &[HarnessEntrypoint] = &[
        HarnessEntrypoint {
            id: "cc",
            label: "Claude Code",
            flag: "--entrypoint cc",
            package_name: None,
        },
        HarnessEntrypoint {
            id: "10x",
            label: "Claude Code 10x",
            flag: "--entrypoint 10x",
            package_name: Some("claude-code-10x"),
        },
    ];

    const SYNTHETIC_AGY_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
        id: "agy",
        label: "Antigravity",
        flag: "--entrypoint agy",
        package_name: None,
    }];

    const SYNTHETIC_PI_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
        id: "pi",
        display_name: "Pi",
        short_label: "PI",
        vendor: None,
        package_name: "pi-coding-agent",
        binary_name: "pi",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: SYNTHETIC_PI_ENTRYPOINTS,
        accent_css_var: "--live",
        sort_order: 10,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Entry {
                session_dir_copy: true,
            },
            compact: CompactSupport::InPlace {
                accepts_instructions: true,
            },
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Always,
            loads_guest_vm_prompt_natively: false,
            supports_mid_turn_steer: true,
            cancel_session_policy: CancelSessionPolicy::KeepSession,
        },
    };

    const SYNTHETIC_CC_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
        id: "cc",
        display_name: "Claude Code",
        short_label: "CC",
        vendor: Some("Anthropic"),
        package_name: "claude-code",
        binary_name: "claude",
        mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
        mcp_schema_path_prefix: None,
        terminal_entrypoints: SYNTHETIC_CC_ENTRYPOINTS,
        accent_css_var: "--brand",
        sort_order: 20,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Session {
                session_dir_copy: false,
            },
            compact: CompactSupport::InPlace {
                accepts_instructions: true,
            },
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Always,
            loads_guest_vm_prompt_natively: false,
            supports_mid_turn_steer: true,
            cancel_session_policy: CancelSessionPolicy::KeepSession,
        },
    };

    const SYNTHETIC_AGY_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
        id: "agy",
        display_name: "Antigravity",
        short_label: "AGY",
        vendor: Some("Google"),
        package_name: "antigravity-cli",
        binary_name: "agy",
        mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
        mcp_schema_path_prefix: Some(".gemini/antigravity-cli/mcp/"),
        terminal_entrypoints: SYNTHETIC_AGY_ENTRYPOINTS,
        accent_css_var: "--info",
        sort_order: 30,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Unsupported,
            compact: CompactSupport::HandoffOnly,
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Negotiated,
            loads_guest_vm_prompt_natively: true,
            supports_mid_turn_steer: true,
            cancel_session_policy: CancelSessionPolicy::KeepSession,
        },
    };

    struct SyntheticDriver {
        descriptor: &'static HarnessDescriptor,
    }

    impl HarnessDriver for SyntheticDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn discover(
            &self,
            manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
            assert_eq!(manifest.binary_for(self.descriptor), None);
            Box::pin(async { Ok(HarnessDiscovery::default()) })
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

    pub(crate) fn test_harness_layer_with_manifest(
        manifest: HarnessManifest,
    ) -> Result<Arc<HarnessLayer>, HarnessLayerError> {
        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(SyntheticDriver {
            descriptor: &SYNTHETIC_PI_DESCRIPTOR,
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(SyntheticDriver {
            descriptor: &SYNTHETIC_CC_DESCRIPTOR,
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(SyntheticDriver {
            descriptor: &SYNTHETIC_AGY_DESCRIPTOR,
        }));
        HarnessLayer::from_registry(&registry, manifest).map(Arc::new)
    }

    pub(crate) fn test_harness_policy() -> Result<Arc<HarnessPolicy>, HarnessLayerError> {
        let packages = BTreeMap::from([
            (String::from("pi-coding-agent"), false),
            (String::from("claude-code"), true),
            (String::from("antigravity-cli"), true),
        ]);
        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), packages);
        let layer = test_harness_layer_with_manifest(manifest)?;
        Ok(Arc::new(HarnessPolicy::new(layer)))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_harness::{HarnessLayerError, HarnessManifest};
    use beamshift_store::{SqliteStore, StoreError};
    use uuid::Uuid;

    use super::test_support::test_harness_layer_with_manifest;
    use super::{ConsentPolicyError, HarnessPolicy};

    #[derive(Debug)]
    enum PolicyTestError {
        Io(std::io::Error),
        Store(StoreError),
        Layer(HarnessLayerError),
        Consent(ConsentPolicyError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for PolicyTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::Consent(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for PolicyTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::Consent(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for PolicyTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for PolicyTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<HarnessLayerError> for PolicyTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<ConsentPolicyError> for PolicyTestError {
        fn from(err: ConsentPolicyError) -> Self {
            Self::Consent(err)
        }
    }

    impl From<InvalidHarnessId> for PolicyTestError {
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
                    "failed to clean up harness policy test temp dir"
                );
            }
        }
    }

    #[test]
    fn missing_manifest_entries_fail_closed_as_nonfree() -> Result<(), PolicyTestError> {
        let layer = test_harness_layer_with_manifest(HarnessManifest::default())?;
        let policy = HarnessPolicy::new(layer);
        for raw_id in ["pi", "cc", "agy", "codex"] {
            let id = HarnessId::parse(raw_id)?;
            assert!(policy.is_nonfree(&id));
        }
        Ok(())
    }

    #[test]
    fn manifest_precedence_prefers_harness_override_over_package() -> Result<(), PolicyTestError> {
        let dir = TempDirGuard::new("beamshift-policy-precedence")?;
        let store = SqliteStore::open(&dir.path)?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let removed = HarnessId::parse("codex")?;

        let harnesses = BTreeMap::from([(cc.clone(), true), (pi.clone(), true)]);
        let packages = BTreeMap::from([
            (String::from("claude-code"), false),
            (String::from("antigravity-cli"), false),
        ]);
        let layer = test_harness_layer_with_manifest(HarnessManifest::from_nonfree_flags(
            harnesses, packages,
        ))?;
        let policy = HarnessPolicy::new(layer);

        assert!(policy.is_nonfree(&cc));
        assert!(policy.is_nonfree(&pi));
        assert!(!policy.is_nonfree(&agy));
        assert!(policy.is_nonfree(&removed));

        assert!(!policy.is_harness_allowed(&store, &cc)?);
        assert!(!policy.is_harness_allowed(&store, &pi)?);
        assert!(policy.is_harness_allowed(&store, &agy)?);
        assert!(!policy.is_harness_allowed(&store, &removed)?);

        assert!(matches!(
            policy.set_consent(&store, &agy, false),
            Err(ConsentPolicyError::CannotDisableFreeHarness {
                display_name: "Antigravity"
            })
        ));
        assert!(matches!(
            policy.set_consent(&store, &removed, true),
            Err(ConsentPolicyError::UnknownHarness)
        ));

        let (newly_allowed, entries) = policy.set_consent(&store, &pi, true)?;
        assert!(newly_allowed);
        assert!(
            entries
                .iter()
                .find(|entry| entry.harness == pi)
                .is_some_and(|entry| entry.nonfree && entry.allowed)
        );
        assert!(
            entries
                .iter()
                .find(|entry| entry.harness == agy)
                .is_some_and(|entry| !entry.nonfree && entry.allowed)
        );

        let after_revoke = policy.revoke_all_nonfree(&store)?;
        assert!(
            after_revoke
                .iter()
                .find(|entry| entry.harness == pi)
                .is_some_and(|entry| entry.nonfree && !entry.allowed)
        );
        assert!(
            after_revoke
                .iter()
                .find(|entry| entry.harness == agy)
                .is_some_and(|entry| !entry.nonfree && entry.allowed)
        );
        Ok(())
    }

    #[test]
    fn cancel_session_policy_keeps_agy_and_recycles_only_opt_in_harnesses()
    -> Result<(), PolicyTestError> {
        use std::sync::Arc;

        use beamshift_harness::{
            BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
            HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessLayer,
            ImagePromptSupport, SessionStartSpec, StartedSession, TurnEventSink,
        };
        use beamshift_registry::Registry;

        const RECYCLING_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
            id: "recycler",
            display_name: "Recycler",
            short_label: "REC",
            vendor: None,
            package_name: "recycler-pkg",
            binary_name: "recycler",
            mcp_config_env_var: None,
            mcp_schema_path_prefix: None,
            terminal_entrypoints: &[],
            accent_css_var: "--info",
            sort_order: 99,
            capabilities: HarnessCapabilities {
                fork: ForkSupport::Unsupported,
                compact: CompactSupport::Unsupported,
                native_session_resume: false,
                image_prompt_support: ImagePromptSupport::Unsupported,
                loads_guest_vm_prompt_natively: false,
                supports_mid_turn_steer: false,
                cancel_session_policy: CancelSessionPolicy::RecycleSession,
            },
        };

        struct RecyclingDriver;

        impl HarnessDriver for RecyclingDriver {
            fn descriptor(&self) -> &'static HarnessDescriptor {
                &RECYCLING_DESCRIPTOR
            }

            fn discover(
                &self,
                manifest: &HarnessManifest,
            ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
                assert_eq!(manifest.binary_for(self.descriptor()), None);
                Box::pin(async { Ok(HarnessDiscovery::default()) })
            }

            fn start_session(
                &self,
                spec: SessionStartSpec,
                manifest: &HarnessManifest,
                events: Arc<dyn TurnEventSink>,
            ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
                assert_eq!(manifest.binary_for(self.descriptor()), None);
                drop(spec);
                drop(events);
                Box::pin(async { Err(DriverError::SessionClosed) })
            }
        }

        let policy = super::test_support::test_harness_policy()?;
        for id_str in ["pi", "cc", "agy"] {
            let id = HarnessId::parse(id_str)?;
            assert!(!policy.recycle_session_after_cancel(&id));
        }

        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(RecyclingDriver));
        let custom_layer = Arc::new(HarnessLayer::from_registry(
            &registry,
            HarnessManifest::default(),
        )?);
        let custom_policy = HarnessPolicy::new(custom_layer);
        let recycler = HarnessId::parse("recycler")?;
        assert!(custom_policy.recycle_session_after_cancel(&recycler));
        Ok(())
    }
}
