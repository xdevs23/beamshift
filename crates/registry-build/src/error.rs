// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

#[derive(Debug)]
pub enum RegistryBuildError {
    MissingEnvVar {
        name: &'static str,
    },
    ReadManifest {
        path: PathBuf,
        source: io::Error,
    },
    ParseManifest {
        path: PathBuf,
        source: toml::de::Error,
    },
    WorkspaceNotFound {
        manifest_dir: PathBuf,
    },
    MissingWorkspaceDependency {
        dependency: String,
        workspace_manifest: PathBuf,
    },
    MissingRegisterModule {
        dependency: String,
        package_name: String,
        expected_path: PathBuf,
    },
    InvalidCrateIdent {
        dependency: String,
        ident: String,
    },
    DuplicateCrateIdent {
        ident: String,
        first_dependency: String,
        second_dependency: String,
    },
    WriteOutput {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for RegistryBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEnvVar { name } => {
                write!(f, "missing required build environment variable {name}")
            }
            Self::ReadManifest { path, .. } => {
                write!(f, "failed to read manifest {}", path.display())
            }
            Self::ParseManifest { path, .. } => {
                write!(f, "failed to parse manifest {}", path.display())
            }
            Self::WorkspaceNotFound { manifest_dir } => write!(
                f,
                "could not locate workspace Cargo.toml for dependency in {}",
                manifest_dir.display()
            ),
            Self::MissingWorkspaceDependency {
                dependency,
                workspace_manifest,
            } => write!(
                f,
                "workspace dependency '{dependency}' not found in {}",
                workspace_manifest.display()
            ),
            Self::MissingRegisterModule {
                dependency,
                package_name,
                expected_path,
            } => write!(
                f,
                "layer crate '{package_name}' (dependency '{dependency}') is missing required registration module at {}",
                expected_path.display()
            ),
            Self::InvalidCrateIdent { dependency, ident } => write!(
                f,
                "dependency '{dependency}' maps to invalid Rust crate identifier '{ident}'"
            ),
            Self::DuplicateCrateIdent {
                ident,
                first_dependency,
                second_dependency,
            } => write!(
                f,
                "dependencies '{first_dependency}' and '{second_dependency}' both map to Rust crate identifier '{ident}'"
            ),
            Self::WriteOutput { path, .. } => {
                write!(f, "failed to write generated registry {}", path.display())
            }
        }
    }
}

impl Error for RegistryBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadManifest { source, .. } | Self::WriteOutput { source, .. } => Some(source),
            Self::ParseManifest { source, .. } => Some(source),
            Self::MissingEnvVar { .. }
            | Self::WorkspaceNotFound { .. }
            | Self::MissingWorkspaceDependency { .. }
            | Self::MissingRegisterModule { .. }
            | Self::InvalidCrateIdent { .. }
            | Self::DuplicateCrateIdent { .. } => None,
        }
    }
}
