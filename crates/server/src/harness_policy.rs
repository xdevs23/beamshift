// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::{HarnessConsentEntryDto, HarnessId, ManagerHarnessDto, VmEntrypoint};
use beamshift_core::harness_consent::{HarnessConsentStore, StoredHarnessConsent};
use beamshift_harness::{ForkSupport, HarnessDescriptor, HarnessLayer};
use beamshift_store::{SqliteStore, StoreError};
use serde::Deserialize;

use crate::api::ApiError;

const HARNESS_MANIFEST_ENV: &str = "BEAMSHIFT_HARNESS_MANIFEST";

#[derive(Debug)]
pub enum HarnessPolicyError {
    ReadManifest {
        path: PathBuf,
        source: io::Error,
    },
    ParseManifest {
        path: PathBuf,
        source: serde_json::Error,
    },
}

impl fmt::Display for HarnessPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadManifest { path, source } => {
                write!(
                    formatter,
                    "failed to read harness manifest {}: {source}",
                    path.display()
                )
            }
            Self::ParseManifest { path, source } => {
                write!(
                    formatter,
                    "failed to parse harness manifest {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl Error for HarnessPolicyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadManifest { source, .. } => Some(source),
            Self::ParseManifest { source, .. } => Some(source),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessLicenseEntry {
    pub nonfree: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessManifest {
    #[serde(default)]
    pub harnesses: HashMap<HarnessId, HarnessLicenseEntry>,
    #[serde(default)]
    pub packages: HashMap<String, HarnessLicenseEntry>,
}

impl HarnessManifest {
    pub fn load_from_env() -> Result<Self, HarnessPolicyError> {
        let Some(path) = env::var_os(HARNESS_MANIFEST_ENV) else {
            return Ok(Self::default());
        };
        if path.is_empty() {
            return Ok(Self::default());
        }
        Self::load_from_path(Path::new(&path))
    }

    pub fn load_from_path(path: &Path) -> Result<Self, HarnessPolicyError> {
        let raw = fs::read_to_string(path).map_err(|source| HarnessPolicyError::ReadManifest {
            path: path.to_path_buf(),
            source,
        })?;
        serde_json::from_str::<Self>(&raw).map_err(|source| HarnessPolicyError::ParseManifest {
            path: path.to_path_buf(),
            source,
        })
    }
}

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
    manifest: HarnessManifest,
}

impl HarnessPolicy {
    #[must_use]
    pub fn with_manifest(layer: Arc<HarnessLayer>, manifest: HarnessManifest) -> Self {
        Self { layer, manifest }
    }

    pub fn load_with_env_manifest(layer: Arc<HarnessLayer>) -> Result<Self, HarnessPolicyError> {
        let manifest = HarnessManifest::load_from_env()?;
        Ok(Self::with_manifest(layer, manifest))
    }

    #[must_use]
    pub fn descriptor(&self, id: &HarnessId) -> Option<&'static HarnessDescriptor> {
        self.layer.get(id).map(|driver| driver.descriptor())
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
    pub fn is_nonfree(&self, id: &HarnessId) -> bool {
        let Some(descriptor) = self.descriptor(id) else {
            return true;
        };
        if let Some(entry) = self.manifest.harnesses.get(id) {
            return entry.nonfree;
        }
        if let Some(entry) = self.manifest.packages.get(descriptor.package_name) {
            return entry.nonfree;
        }
        descriptor.default_nonfree
    }

    #[must_use]
    pub fn fork_support(&self, id: &HarnessId) -> ForkSupport {
        self.descriptor(id)
            .map_or(ForkSupport::Unsupported, |desc| desc.capabilities.fork)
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
    pub fn manager_harness_dtos(&self, allowed: &[HarnessId]) -> Vec<ManagerHarnessDto> {
        let mut out = Vec::new();
        for descriptor in self.layer.descriptors() {
            let Ok(id) = descriptor.harness_id() else {
                continue;
            };
            let nonfree = self.is_nonfree(&id);
            let is_allowed = !nonfree || allowed.contains(&id);
            out.push(ManagerHarnessDto {
                id,
                display_name: descriptor.display_name.to_owned(),
                short_label: descriptor.short_label.to_owned(),
                vendor: descriptor.vendor.map(str::to_owned),
                package_name: descriptor.package_name.to_owned(),
                accent_css_var: descriptor.accent_css_var.to_owned(),
                nonfree,
                allowed: is_allowed,
            });
        }
        out
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use beamshift_harness::{
        BoxFuture, DriverError, ForkSupport, HarnessCapabilities, HarnessDescriptor, HarnessDriver,
        HarnessEntrypoint, HarnessLayer, HarnessLayerError, HarnessModel, ImagePromptSupport,
        SessionStartSpec, StartedSession, TurnEventSink,
    };
    use beamshift_registry::Registry;

    use super::{HarnessManifest, HarnessPolicy};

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
        binary_env_var: "BEAMSHIFT_PI_BIN",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: SYNTHETIC_PI_ENTRYPOINTS,
        accent_css_var: "--live",
        default_nonfree: false,
        sort_order: 10,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Entry {
                session_dir_copy: true,
            },
            native_compact: true,
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Always,
        },
    };

    const SYNTHETIC_CC_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
        id: "cc",
        display_name: "Claude Code",
        short_label: "CC",
        vendor: Some("Anthropic"),
        package_name: "claude-code",
        binary_name: "claude",
        binary_env_var: "BEAMSHIFT_CC_BIN",
        mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
        mcp_schema_path_prefix: None,
        terminal_entrypoints: SYNTHETIC_CC_ENTRYPOINTS,
        accent_css_var: "--brand",
        default_nonfree: true,
        sort_order: 20,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Session {
                session_dir_copy: false,
            },
            native_compact: true,
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Always,
        },
    };

    const SYNTHETIC_AGY_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
        id: "agy",
        display_name: "Antigravity",
        short_label: "AGY",
        vendor: Some("Google"),
        package_name: "antigravity-cli",
        binary_name: "agy",
        binary_env_var: "BEAMSHIFT_AGY_BIN",
        mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
        mcp_schema_path_prefix: Some(".gemini/antigravity-cli/mcp/"),
        terminal_entrypoints: SYNTHETIC_AGY_ENTRYPOINTS,
        accent_css_var: "--info",
        default_nonfree: true,
        sort_order: 30,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Unsupported,
            native_compact: true,
            native_session_resume: true,
            image_prompt_support: ImagePromptSupport::Negotiated,
        },
    };

    struct SyntheticDriver {
        descriptor: &'static HarnessDescriptor,
    }

    impl HarnessDriver for SyntheticDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn discover_models(&self) -> BoxFuture<'_, Result<Vec<HarnessModel>, DriverError>> {
            Box::pin(async { Ok(Vec::new()) })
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

    pub(crate) fn test_harness_layer() -> Result<Arc<HarnessLayer>, HarnessLayerError> {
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
        HarnessLayer::from_registry(&registry).map(Arc::new)
    }

    pub(crate) fn test_harness_policy() -> Result<Arc<HarnessPolicy>, HarnessLayerError> {
        let layer = test_harness_layer()?;
        Ok(Arc::new(HarnessPolicy::with_manifest(
            layer,
            HarnessManifest::default(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_harness::HarnessLayerError;
    use beamshift_store::{SqliteStore, StoreError};
    use uuid::Uuid;

    use super::test_support::test_harness_layer;
    use super::{
        ConsentPolicyError, HarnessLicenseEntry, HarnessManifest, HarnessPolicy, HarnessPolicyError,
    };

    #[derive(Debug)]
    enum PolicyTestError {
        Io(std::io::Error),
        Store(StoreError),
        Layer(HarnessLayerError),
        Policy(HarnessPolicyError),
        Consent(ConsentPolicyError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for PolicyTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::Policy(err) => err.fmt(formatter),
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
                Self::Policy(err) => Some(err),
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

    impl From<HarnessPolicyError> for PolicyTestError {
        fn from(err: HarnessPolicyError) -> Self {
            Self::Policy(err)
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
    fn manifest_load_from_path_parses_valid_and_rejects_missing_malformed_or_unknown_fields()
    -> Result<(), PolicyTestError> {
        let dir = TempDirGuard::new("beamshift-harness-manifest")?;

        let missing = dir.path.join("missing.json");
        let missing_err = HarnessManifest::load_from_path(&missing);
        assert!(matches!(
            missing_err,
            Err(HarnessPolicyError::ReadManifest { ref path, .. }) if path == &missing
        ));
        if let Err(err) = missing_err {
            assert!(err.source().is_some());
        }

        let malformed = dir.path.join("malformed.json");
        fs::write(&malformed, "{ not json")?;
        let malformed_err = HarnessManifest::load_from_path(&malformed);
        assert!(matches!(
            malformed_err,
            Err(HarnessPolicyError::ParseManifest { ref path, .. }) if path == &malformed
        ));
        if let Err(err) = malformed_err {
            assert!(err.source().is_some());
        }

        let unknown_top = dir.path.join("unknown-top.json");
        fs::write(&unknown_top, r#"{"harnesses": {}, "extra_key": true}"#)?;
        assert!(matches!(
            HarnessManifest::load_from_path(&unknown_top),
            Err(HarnessPolicyError::ParseManifest { .. })
        ));

        let unknown_entry = dir.path.join("unknown-entry.json");
        fs::write(
            &unknown_entry,
            r#"{"packages": {"claude-code": {"nonfree": true, "unexpected": 1}}}"#,
        )?;
        assert!(matches!(
            HarnessManifest::load_from_path(&unknown_entry),
            Err(HarnessPolicyError::ParseManifest { .. })
        ));

        let valid = dir.path.join("valid.json");
        fs::write(
            &valid,
            r#"{
                "harnesses": { "pi": { "nonfree": true } },
                "packages": { "claude-code": { "nonfree": false } }
            }"#,
        )?;
        let parsed = HarnessManifest::load_from_path(&valid)?;
        let pi = HarnessId::parse("pi")?;
        assert_eq!(
            parsed.harnesses.get(&pi),
            Some(&HarnessLicenseEntry { nonfree: true })
        );
        assert_eq!(
            parsed.packages.get("claude-code"),
            Some(&HarnessLicenseEntry { nonfree: false })
        );
        Ok(())
    }

    #[test]
    fn manifest_precedence_prefers_harness_override_over_package_and_descriptor_defaults()
    -> Result<(), PolicyTestError> {
        let dir = TempDirGuard::new("beamshift-policy-precedence")?;
        let store = SqliteStore::open(&dir.path)?;
        let layer = test_harness_layer()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let removed = HarnessId::parse("codex")?;

        let mut harnesses = HashMap::new();
        assert!(
            harnesses
                .insert(cc.clone(), HarnessLicenseEntry { nonfree: true })
                .is_none()
        );
        assert!(
            harnesses
                .insert(pi.clone(), HarnessLicenseEntry { nonfree: true })
                .is_none()
        );

        let mut packages = HashMap::new();
        assert!(
            packages
                .insert(
                    String::from("claude-code"),
                    HarnessLicenseEntry { nonfree: false },
                )
                .is_none()
        );
        assert!(
            packages
                .insert(
                    String::from("antigravity-cli"),
                    HarnessLicenseEntry { nonfree: false },
                )
                .is_none()
        );

        let policy = HarnessPolicy::with_manifest(
            layer,
            HarnessManifest {
                harnesses,
                packages,
            },
        );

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
}
