// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_contracts::HarnessId;
use serde::Deserialize;

use crate::descriptor::HarnessDescriptor;

pub const HARNESS_MANIFEST_ENV: &str = "BEAMSHIFT_HARNESS_MANIFEST";

#[derive(Debug)]
pub enum HarnessManifestError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: Option<PathBuf>,
        source: serde_json::Error,
    },
    InvalidBinaryPath {
        key: String,
        value: String,
    },
}

impl fmt::Display for HarnessManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(
                    formatter,
                    "failed to read harness manifest {}: {source}",
                    path.display()
                )
            }
            Self::Parse {
                path: Some(path),
                source,
            } => {
                write!(
                    formatter,
                    "failed to parse harness manifest {}: {source}",
                    path.display()
                )
            }
            Self::Parse { path: None, source } => {
                write!(formatter, "failed to parse harness manifest: {source}")
            }
            Self::InvalidBinaryPath { key, value } => {
                write!(
                    formatter,
                    "invalid binary path for harness manifest entry '{key}': '{value}' must be a non-empty absolute path"
                )
            }
        }
    }
}

impl Error for HarnessManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::InvalidBinaryPath { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessManifestEntry {
    pub nonfree: bool,
    #[serde(default)]
    pub binary: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHarnessManifest {
    #[serde(default)]
    harnesses: BTreeMap<HarnessId, HarnessManifestEntry>,
    #[serde(default)]
    packages: BTreeMap<String, HarnessManifestEntry>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HarnessManifest {
    harnesses: BTreeMap<HarnessId, HarnessManifestEntry>,
    packages: BTreeMap<String, HarnessManifestEntry>,
}

impl HarnessManifest {
    pub fn new(
        harnesses: BTreeMap<HarnessId, HarnessManifestEntry>,
        packages: BTreeMap<String, HarnessManifestEntry>,
    ) -> Result<Self, HarnessManifestError> {
        let manifest = Self {
            harnesses,
            packages,
        };
        manifest.validate()?;
        Ok(manifest)
    }

    #[must_use]
    pub fn from_nonfree_flags(
        harnesses: BTreeMap<HarnessId, bool>,
        packages: BTreeMap<String, bool>,
    ) -> Self {
        let harnesses = harnesses
            .into_iter()
            .map(|(id, nonfree)| {
                (
                    id,
                    HarnessManifestEntry {
                        nonfree,
                        binary: None,
                    },
                )
            })
            .collect();
        let packages = packages
            .into_iter()
            .map(|(name, nonfree)| {
                (
                    name,
                    HarnessManifestEntry {
                        nonfree,
                        binary: None,
                    },
                )
            })
            .collect();
        Self {
            harnesses,
            packages,
        }
    }

    pub fn from_json_str(raw: &str) -> Result<Self, HarnessManifestError> {
        let parsed = serde_json::from_str::<RawHarnessManifest>(raw)
            .map_err(|source| HarnessManifestError::Parse { path: None, source })?;
        Self::new(parsed.harnesses, parsed.packages)
    }

    pub fn load_from_env() -> Result<Self, HarnessManifestError> {
        let Some(path) = env::var_os(HARNESS_MANIFEST_ENV) else {
            return Ok(Self::default());
        };
        if path.is_empty() {
            return Ok(Self::default());
        }
        Self::load_from_path(Path::new(&path))
    }

    pub fn load_from_path(path: &Path) -> Result<Self, HarnessManifestError> {
        let raw = fs::read_to_string(path).map_err(|source| HarnessManifestError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let parsed = serde_json::from_str::<RawHarnessManifest>(&raw).map_err(|source| {
            HarnessManifestError::Parse {
                path: Some(path.to_path_buf()),
                source,
            }
        })?;
        Self::new(parsed.harnesses, parsed.packages)
    }

    pub fn validate(&self) -> Result<(), HarnessManifestError> {
        for (id, entry) in &self.harnesses {
            validate_binary(id.as_str(), entry.binary.as_deref())?;
        }
        for (package, entry) in &self.packages {
            validate_binary(package, entry.binary.as_deref())?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn harnesses(&self) -> &BTreeMap<HarnessId, HarnessManifestEntry> {
        &self.harnesses
    }

    #[must_use]
    pub const fn packages(&self) -> &BTreeMap<String, HarnessManifestEntry> {
        &self.packages
    }

    #[must_use]
    pub fn is_nonfree(&self, descriptor: &HarnessDescriptor) -> bool {
        if let Some(entry) = self.harnesses.get(descriptor.id) {
            return entry.nonfree;
        }
        if let Some(entry) = self.packages.get(descriptor.package_name) {
            return entry.nonfree;
        }
        true
    }

    #[must_use]
    pub fn binary_for(&self, descriptor: &HarnessDescriptor) -> Option<&str> {
        self.harnesses
            .get(descriptor.id)
            .and_then(|entry| entry.binary.as_deref())
            .or_else(|| {
                self.packages
                    .get(descriptor.package_name)
                    .and_then(|entry| entry.binary.as_deref())
            })
    }
}

fn validate_binary(key: &str, binary: Option<&str>) -> Result<(), HarnessManifestError> {
    let Some(raw) = binary else {
        return Ok(());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw || !Path::new(trimmed).is_absolute() {
        return Err(HarnessManifestError::InvalidBinaryPath {
            key: key.to_owned(),
            value: raw.to_owned(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use uuid::Uuid;

    use crate::descriptor::{
        CancelSessionPolicy, CompactSupport, ForkSupport, HarnessCapabilities, HarnessDescriptor,
        ImagePromptSupport,
    };

    use super::{HarnessManifest, HarnessManifestEntry, HarnessManifestError};

    #[derive(Debug)]
    enum ManifestTestError {
        Io(std::io::Error),
        Manifest(HarnessManifestError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for ManifestTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Manifest(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ManifestTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Manifest(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for ManifestTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<HarnessManifestError> for ManifestTestError {
        fn from(err: HarnessManifestError) -> Self {
            Self::Manifest(err)
        }
    }

    impl From<InvalidHarnessId> for ManifestTestError {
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
        sort_order: 10,
        capabilities: CAPS,
    };

    const BETA_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "beta",
        display_name: "Beta",
        short_label: "BE",
        vendor: None,
        package_name: "beta-pkg",
        binary_name: "beta-bin",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--info",
        sort_order: 20,
        capabilities: CAPS,
    };

    #[test]
    fn load_from_path_parses_valid_and_rejects_missing_malformed_or_unknown_fields()
    -> Result<(), ManifestTestError> {
        let dir = TempDirGuard::new("beamshift-harness-manifest")?;

        let missing = dir.path.join("missing.json");
        let missing_err = HarnessManifest::load_from_path(&missing);
        assert!(matches!(
            missing_err,
            Err(HarnessManifestError::Read { ref path, .. }) if path == &missing
        ));
        if let Err(err) = missing_err {
            assert!(err.source().is_some());
        }

        let malformed = dir.path.join("malformed.json");
        fs::write(&malformed, "{ not json")?;
        let malformed_err = HarnessManifest::load_from_path(&malformed);
        assert!(matches!(
            malformed_err,
            Err(HarnessManifestError::Parse {
                path: Some(ref path),
                ..
            }) if path == &malformed
        ));
        if let Err(err) = malformed_err {
            assert!(err.source().is_some());
        }

        let str_malformed = HarnessManifest::from_json_str("{ not json");
        assert!(matches!(
            str_malformed,
            Err(HarnessManifestError::Parse { path: None, .. })
        ));
        if let Err(err) = str_malformed {
            assert!(err.source().is_some());
        }

        let unknown_top = dir.path.join("unknown-top.json");
        fs::write(&unknown_top, r#"{"harnesses": {}, "extra_key": true}"#)?;
        assert!(matches!(
            HarnessManifest::load_from_path(&unknown_top),
            Err(HarnessManifestError::Parse { .. })
        ));

        let unknown_entry = dir.path.join("unknown-entry.json");
        fs::write(
            &unknown_entry,
            r#"{"packages": {"alpha-pkg": {"nonfree": true, "unexpected": 1}}}"#,
        )?;
        assert!(matches!(
            HarnessManifest::load_from_path(&unknown_entry),
            Err(HarnessManifestError::Parse { .. })
        ));

        let valid = dir.path.join("valid.json");
        fs::write(
            &valid,
            r#"{
                "harnesses": { "alpha": { "nonfree": true } },
                "packages": { "beta-pkg": { "nonfree": false, "binary": "/nix/store/demo/bin/beta-bin" } }
            }"#,
        )?;
        let parsed = HarnessManifest::load_from_path(&valid)?;
        let alpha = HarnessId::parse("alpha")?;
        assert_eq!(
            parsed.harnesses().get(&alpha),
            Some(&HarnessManifestEntry {
                nonfree: true,
                binary: None,
            })
        );
        assert_eq!(
            parsed.packages().get("beta-pkg"),
            Some(&HarnessManifestEntry {
                nonfree: false,
                binary: Some(String::from("/nix/store/demo/bin/beta-bin")),
            })
        );
        Ok(())
    }

    #[test]
    fn binary_validation_rejects_empty_whitespace_untrimmed_and_relative_paths()
    -> Result<(), ManifestTestError> {
        let dir = TempDirGuard::new("beamshift-harness-manifest-binary")?;

        let invalid_cases = [
            (
                r#"{"packages": {"alpha-pkg": {"nonfree": false, "binary": ""}}}"#,
                "alpha-pkg",
                "",
            ),
            (
                r#"{"packages": {"alpha-pkg": {"nonfree": false, "binary": "   \t "}}}"#,
                "alpha-pkg",
                "   \t ",
            ),
            (
                r#"{"harnesses": {"alpha": {"nonfree": true, "binary": "bin/alpha"}}}"#,
                "alpha",
                "bin/alpha",
            ),
            (
                r#"{"packages": {"beta-pkg": {"nonfree": false, "binary": "./beta"}}}"#,
                "beta-pkg",
                "./beta",
            ),
            (
                r#"{"packages": {"beta-pkg": {"nonfree": false, "binary": " /usr/bin/beta"}}}"#,
                "beta-pkg",
                " /usr/bin/beta",
            ),
            (
                r#"{"packages": {"beta-pkg": {"nonfree": false, "binary": "/usr/bin/beta "}}}"#,
                "beta-pkg",
                "/usr/bin/beta ",
            ),
        ];

        for (index, (raw_json, expected_key, expected_value)) in invalid_cases.iter().enumerate() {
            let from_str = HarnessManifest::from_json_str(raw_json);
            assert!(matches!(
                from_str,
                Err(HarnessManifestError::InvalidBinaryPath {
                    ref key,
                    ref value,
                }) if key == expected_key && value == expected_value
            ));
            if let Err(err) = from_str {
                assert!(err.source().is_none());
            }

            let file_path = dir.path.join(format!("invalid-{index}.json"));
            fs::write(&file_path, raw_json)?;
            let from_file = HarnessManifest::load_from_path(&file_path);
            assert!(matches!(
                from_file,
                Err(HarnessManifestError::InvalidBinaryPath {
                    ref key,
                    ref value,
                }) if key == expected_key && value == expected_value
            ));
        }

        let alpha = HarnessId::parse("alpha")?;
        let new_err = HarnessManifest::new(
            BTreeMap::from([(
                alpha,
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(String::from("relative-bin")),
                },
            )]),
            BTreeMap::new(),
        );
        assert!(matches!(
            new_err,
            Err(HarnessManifestError::InvalidBinaryPath {
                ref key,
                ref value,
            }) if key == "alpha" && value == "relative-bin"
        ));

        let accepted = HarnessManifest::from_json_str(
            r#"{"packages": {"alpha-pkg": {"nonfree": false, "binary": "/nix/store/alpha/bin/alpha-bin"}}}"#,
        )?;
        assert_eq!(
            accepted.binary_for(&ALPHA_DESC),
            Some("/nix/store/alpha/bin/alpha-bin")
        );
        Ok(())
    }

    #[test]
    fn lookup_prefers_harness_over_package_and_fails_closed() -> Result<(), ManifestTestError> {
        let empty = HarnessManifest::default();
        assert!(empty.is_nonfree(&ALPHA_DESC));
        assert!(empty.is_nonfree(&BETA_DESC));
        assert_eq!(empty.binary_for(&ALPHA_DESC), None);

        let alpha = HarnessId::parse("alpha")?;
        let manifest = HarnessManifest::new(
            BTreeMap::from([(
                alpha.clone(),
                HarnessManifestEntry {
                    nonfree: true,
                    binary: None,
                },
            )]),
            BTreeMap::from([
                (
                    String::from("alpha-pkg"),
                    HarnessManifestEntry {
                        nonfree: false,
                        binary: Some(String::from("/opt/alpha/bin/alpha")),
                    },
                ),
                (
                    String::from("beta-pkg"),
                    HarnessManifestEntry {
                        nonfree: false,
                        binary: None,
                    },
                ),
            ]),
        )?;
        assert!(manifest.is_nonfree(&ALPHA_DESC));
        assert!(!manifest.is_nonfree(&BETA_DESC));
        assert_eq!(
            manifest.binary_for(&ALPHA_DESC),
            Some("/opt/alpha/bin/alpha")
        );
        assert_eq!(manifest.binary_for(&BETA_DESC), None);

        let harness_override_binary = HarnessManifest::new(
            BTreeMap::from([(
                alpha,
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(String::from("/override/alpha")),
                },
            )]),
            BTreeMap::from([(
                String::from("alpha-pkg"),
                HarnessManifestEntry {
                    nonfree: true,
                    binary: Some(String::from("/opt/alpha/bin/alpha")),
                },
            )]),
        )?;
        assert!(!harness_override_binary.is_nonfree(&ALPHA_DESC));
        assert_eq!(
            harness_override_binary.binary_for(&ALPHA_DESC),
            Some("/override/alpha")
        );
        Ok(())
    }
}
