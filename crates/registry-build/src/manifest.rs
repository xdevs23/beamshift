// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::RegistryBuildError;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CrateManifest {
    pub(crate) package: Option<CratePackage>,
    #[serde(default)]
    pub(crate) features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) dependencies: BTreeMap<String, DependencySpec>,
    #[serde(default)]
    pub(crate) target: BTreeMap<String, TargetTable>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CratePackage {
    pub(crate) workspace: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TargetTable {
    #[serde(default)]
    pub(crate) dependencies: BTreeMap<String, DependencySpec>,
}

#[derive(Debug, Default, Deserialize)]
struct WorkspaceManifest {
    workspace: Option<WorkspaceSection>,
}

#[derive(Debug, Default, Deserialize)]
struct WorkspaceSection {
    #[serde(default)]
    dependencies: BTreeMap<String, DependencySpec>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum DependencySpec {
    Detailed(DetailedDependency),
    Version(serde::de::IgnoredAny),
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DetailedDependency {
    path: Option<PathBuf>,
    #[serde(default)]
    workspace: bool,
    #[serde(default)]
    optional: bool,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DependencyManifest {
    pub(crate) package: Option<DependencyPackage>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct DependencyPackage {
    pub(crate) name: Option<String>,
}

pub(crate) struct WorkspaceInfo {
    root_dir: PathBuf,
    manifest_path: PathBuf,
    section: WorkspaceSection,
}

pub(crate) enum WorkspaceResolver {
    Unloaded {
        manifest_dir: PathBuf,
        explicit_workspace: Option<PathBuf>,
    },
    Loaded(Option<WorkspaceInfo>),
}

impl WorkspaceResolver {
    pub(crate) fn new(manifest_dir: PathBuf, explicit_workspace: Option<PathBuf>) -> Self {
        Self::Unloaded {
            manifest_dir,
            explicit_workspace,
        }
    }

    fn get_or_load(&mut self) -> Result<Option<&WorkspaceInfo>, RegistryBuildError> {
        if let Self::Unloaded {
            manifest_dir,
            explicit_workspace,
        } = self
        {
            let loaded = if let Some(workspace_rel) = explicit_workspace.as_deref() {
                Some(load_explicit_workspace(manifest_dir, workspace_rel)?)
            } else {
                find_workspace(manifest_dir)?
            };
            *self = Self::Loaded(loaded);
        }
        match self {
            Self::Loaded(info) => Ok(info.as_ref()),
            Self::Unloaded { .. } => Ok(None),
        }
    }

    pub(crate) fn loaded_manifest_path(&self) -> Option<&Path> {
        match self {
            Self::Loaded(Some(info)) => Some(&info.manifest_path),
            Self::Loaded(None) | Self::Unloaded { .. } => None,
        }
    }
}

pub(crate) struct ResolvedLocalDependency {
    pub(crate) manifest_dir: PathBuf,
    pub(crate) optional: bool,
}

pub(crate) fn read_toml_manifest<T: for<'de> Deserialize<'de>>(
    path: &Path,
) -> Result<T, RegistryBuildError> {
    let raw = fs::read_to_string(path).map_err(|source| RegistryBuildError::ReadManifest {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&raw).map_err(|source| RegistryBuildError::ParseManifest {
        path: path.to_path_buf(),
        source,
    })
}

fn load_explicit_workspace(
    manifest_dir: &Path,
    workspace_rel: &Path,
) -> Result<WorkspaceInfo, RegistryBuildError> {
    let root_dir = normalize_path(&manifest_dir.join(workspace_rel));
    let manifest_path = root_dir.join("Cargo.toml");
    let parsed: WorkspaceManifest = read_toml_manifest(&manifest_path)?;
    let Some(section) = parsed.workspace else {
        return Err(RegistryBuildError::WorkspaceNotFound {
            manifest_dir: manifest_dir.to_path_buf(),
        });
    };
    Ok(WorkspaceInfo {
        root_dir,
        manifest_path,
        section,
    })
}

fn find_workspace(manifest_dir: &Path) -> Result<Option<WorkspaceInfo>, RegistryBuildError> {
    for ancestor in manifest_dir.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if !candidate.is_file() {
            continue;
        }
        let parsed: WorkspaceManifest = read_toml_manifest(&candidate)?;
        if let Some(section) = parsed.workspace {
            return Ok(Some(WorkspaceInfo {
                root_dir: ancestor.to_path_buf(),
                manifest_path: candidate,
                section,
            }));
        }
    }
    Ok(None)
}

pub(crate) fn resolve_local_dependency(
    dep_key: &str,
    dep_spec: &DependencySpec,
    manifest_dir: &Path,
    workspace: &mut WorkspaceResolver,
) -> Result<Option<ResolvedLocalDependency>, RegistryBuildError> {
    let DependencySpec::Detailed(detailed) = dep_spec else {
        return Ok(None);
    };
    if let Some(relative_path) = &detailed.path {
        return Ok(Some(ResolvedLocalDependency {
            manifest_dir: normalize_path(&manifest_dir.join(relative_path)),
            optional: detailed.optional,
        }));
    }
    if !detailed.workspace {
        return Ok(None);
    }
    let Some(ws) = workspace.get_or_load()? else {
        return Err(RegistryBuildError::WorkspaceNotFound {
            manifest_dir: manifest_dir.to_path_buf(),
        });
    };
    let ws_spec = ws.section.dependencies.get(dep_key).ok_or_else(|| {
        RegistryBuildError::MissingWorkspaceDependency {
            dependency: dep_key.to_owned(),
            workspace_manifest: ws.manifest_path.clone(),
        }
    })?;
    let DependencySpec::Detailed(ws_detailed) = ws_spec else {
        return Ok(None);
    };
    let Some(ws_path) = &ws_detailed.path else {
        return Ok(None);
    };
    Ok(Some(ResolvedLocalDependency {
        manifest_dir: normalize_path(&ws.root_dir.join(ws_path)),
        optional: detailed.optional,
    }))
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(parts.last(), Some(Component::Normal(_))) {
                    parts.truncate(parts.len() - 1);
                } else if !matches!(parts.last(), Some(Component::RootDir)) {
                    parts.push(component);
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                parts.push(component);
            }
        }
    }
    parts.iter().collect()
}
