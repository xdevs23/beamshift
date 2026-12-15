// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod error;
mod manifest;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub use error::RegistryBuildError;
use manifest::{
    CrateManifest, DependencyManifest, DependencySpec, WorkspaceResolver, normalize_path,
    read_toml_manifest, resolve_local_dependency,
};

const DEFAULT_OUTPUT_FILE_NAME: &str = "registry_generated.rs";

const RUST_KEYWORDS: &[&str] = &[
    "Self", "abstract", "as", "async", "await", "become", "box", "break", "const", "continue",
    "crate", "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if",
    "impl", "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "true", "try", "type", "typeof",
    "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanConfig {
    manifest_dir: PathBuf,
    required_prefixes: Vec<String>,
    output_file_name: String,
    target_triple: Option<String>,
}

impl ScanConfig {
    #[must_use]
    pub fn new<I, S>(manifest_dir: impl Into<PathBuf>, required_prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            manifest_dir: manifest_dir.into(),
            required_prefixes: required_prefixes
                .into_iter()
                .map(|prefix| prefix.as_ref().to_owned())
                .collect(),
            output_file_name: String::from(DEFAULT_OUTPUT_FILE_NAME),
            target_triple: None,
        }
    }

    pub fn from_cargo_env<I, S>(required_prefixes: I) -> Result<Self, RegistryBuildError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::from_env_lookup(required_prefixes, |name| env::var_os(name))
    }

    pub(crate) fn from_env_lookup<I, S>(
        required_prefixes: I,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, RegistryBuildError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let manifest_dir =
            lookup("CARGO_MANIFEST_DIR").ok_or(RegistryBuildError::MissingEnvVar {
                name: "CARGO_MANIFEST_DIR",
            })?;
        let mut config = Self::new(PathBuf::from(manifest_dir), required_prefixes);
        if let Some(target) = lookup("TARGET").and_then(|value| value.into_string().ok()) {
            config.target_triple = Some(target);
        }
        Ok(config)
    }

    #[must_use]
    pub fn target_triple(mut self, target_triple: impl Into<String>) -> Self {
        self.target_triple = Some(target_triple.into());
        self
    }

    #[must_use]
    pub fn output_file_name(mut self, file_name: impl Into<String>) -> Self {
        self.output_file_name = file_name.into();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisteredCrate {
    pub(crate) dependency_name: String,
    pub(crate) package_name: String,
    pub(crate) crate_ident: String,
    pub(crate) cfg_guards: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GeneratedRegistry {
    pub(crate) registrations: Vec<RegisteredCrate>,
    pub(crate) rerun_if_changed: Vec<PathBuf>,
    pub(crate) source_code: String,
}

enum TargetScope {
    Active { cfg_guard: Option<String> },
    Inactive,
}

struct ScanContext<'a> {
    config: &'a ScanConfig,
    manifest_dir: &'a Path,
    features: &'a BTreeMap<String, Vec<String>>,
    workspace: &'a mut WorkspaceResolver,
    rerun_if_changed: &'a mut Vec<PathBuf>,
    seen_idents: &'a mut BTreeMap<String, (String, BTreeSet<Option<String>>)>,
    registrations: &'a mut Vec<RegisteredCrate>,
}

pub(crate) fn generate_registry_code(
    config: &ScanConfig,
) -> Result<GeneratedRegistry, RegistryBuildError> {
    let manifest_dir = normalize_path(&config.manifest_dir);
    let crate_manifest_path = manifest_dir.join("Cargo.toml");
    let crate_manifest: CrateManifest = read_toml_manifest(&crate_manifest_path)?;

    let mut rerun_if_changed = vec![crate_manifest_path];
    let explicit_workspace = crate_manifest
        .package
        .as_ref()
        .and_then(|pkg| pkg.workspace.clone());
    let mut workspace = WorkspaceResolver::new(manifest_dir.clone(), explicit_workspace);
    let mut registrations = Vec::new();
    let mut seen_idents = BTreeMap::new();

    let mut ctx = ScanContext {
        config,
        manifest_dir: &manifest_dir,
        features: &crate_manifest.features,
        workspace: &mut workspace,
        rerun_if_changed: &mut rerun_if_changed,
        seen_idents: &mut seen_idents,
        registrations: &mut registrations,
    };

    scan_dependency_table(&mut ctx, &crate_manifest.dependencies, None)?;
    for (target_key, target_table) in &crate_manifest.target {
        if let TargetScope::Active { cfg_guard } =
            parse_target_scope(target_key, config.target_triple.as_deref())
        {
            scan_dependency_table(&mut ctx, &target_table.dependencies, cfg_guard.as_deref())?;
        }
    }

    if let Some(ws_manifest_path) = workspace.loaded_manifest_path() {
        rerun_if_changed.push(ws_manifest_path.to_path_buf());
    }
    rerun_if_changed.sort();
    rerun_if_changed.dedup();

    let source_code = render_registry_source(&registrations);
    Ok(GeneratedRegistry {
        registrations,
        rerun_if_changed,
        source_code,
    })
}

pub(crate) fn write_generated_registry(
    config: &ScanConfig,
    out_dir: &Path,
) -> Result<(PathBuf, GeneratedRegistry), RegistryBuildError> {
    let generated = generate_registry_code(config)?;
    let output_path = out_dir.join(&config.output_file_name);
    fs::write(&output_path, &generated.source_code).map_err(|source| {
        RegistryBuildError::WriteOutput {
            path: output_path.clone(),
            source,
        }
    })?;
    Ok((output_path, generated))
}

pub fn emit_to_out_dir(config: &ScanConfig) -> Result<PathBuf, RegistryBuildError> {
    let mut stdout = io::stdout().lock();
    emit_to_out_dir_with(config, |name| env::var_os(name), &mut stdout)
}

pub(crate) fn emit_to_out_dir_with(
    config: &ScanConfig,
    lookup: impl Fn(&str) -> Option<OsString>,
    writer: &mut impl io::Write,
) -> Result<PathBuf, RegistryBuildError> {
    let out_dir = lookup("OUT_DIR").ok_or(RegistryBuildError::MissingEnvVar { name: "OUT_DIR" })?;
    let (output_path, generated) = write_generated_registry(config, Path::new(&out_dir))?;
    for path in &generated.rerun_if_changed {
        writeln!(writer, "cargo:rerun-if-changed={}", path.display()).map_err(|source| {
            RegistryBuildError::WriteOutput {
                path: output_path.clone(),
                source,
            }
        })?;
    }
    Ok(output_path)
}

fn scan_dependency_table(
    ctx: &mut ScanContext<'_>,
    dependencies: &BTreeMap<String, DependencySpec>,
    target_cfg: Option<&str>,
) -> Result<(), RegistryBuildError> {
    for (dep_key, dep_spec) in dependencies {
        let Some(local_dep) =
            resolve_local_dependency(dep_key, dep_spec, ctx.manifest_dir, ctx.workspace)?
        else {
            continue;
        };

        let dep_manifest_path = local_dep.manifest_dir.join("Cargo.toml");
        ctx.rerun_if_changed.push(dep_manifest_path.clone());
        let dep_manifest: DependencyManifest = read_toml_manifest(&dep_manifest_path)?;

        let package_name = dep_manifest
            .package
            .as_ref()
            .and_then(|pkg| pkg.name.clone())
            .unwrap_or_else(|| dep_key.clone());

        let matches_prefix = ctx.config.required_prefixes.iter().any(|prefix| {
            !prefix.is_empty() && (dep_key.starts_with(prefix) || package_name.starts_with(prefix))
        });

        let src_dir = local_dep.manifest_dir.join("src");
        if src_dir.is_dir() {
            ctx.rerun_if_changed.push(src_dir.clone());
        }

        let register_module_path = src_dir.join("register.rs");
        if register_module_path.is_file() {
            ctx.rerun_if_changed.push(register_module_path);
            let crate_ident = dep_key.replace('-', "_");
            if !is_valid_rust_ident(&crate_ident) {
                return Err(RegistryBuildError::InvalidCrateIdent {
                    dependency: dep_key.clone(),
                    ident: crate_ident,
                });
            }
            record_crate_ident(ctx.seen_idents, &crate_ident, dep_key, target_cfg)?;

            let mut cfg_guards = Vec::new();
            if let Some(cfg_expr) = target_cfg {
                cfg_guards.push(cfg_expr.to_owned());
            }
            if local_dep.optional {
                cfg_guards.push(feature_cfg_guard(dep_key, ctx.features));
            }

            ctx.registrations.push(RegisteredCrate {
                dependency_name: dep_key.clone(),
                package_name,
                crate_ident,
                cfg_guards,
            });
        } else if matches_prefix {
            return Err(RegistryBuildError::MissingRegisterModule {
                dependency: dep_key.clone(),
                package_name,
                expected_path: register_module_path,
            });
        }
    }
    Ok(())
}

fn parse_target_scope(target_key: &str, active_target_triple: Option<&str>) -> TargetScope {
    if let Some(cfg_expr) = target_key
        .strip_prefix("cfg(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let trimmed = cfg_expr.trim();
        if trimmed.is_empty() {
            return TargetScope::Inactive;
        }
        return TargetScope::Active {
            cfg_guard: Some(trimmed.to_owned()),
        };
    }
    if active_target_triple == Some(target_key) {
        TargetScope::Active { cfg_guard: None }
    } else {
        TargetScope::Inactive
    }
}

fn feature_cfg_guard(dep_key: &str, features: &BTreeMap<String, Vec<String>>) -> String {
    let explicit_dep = format!("dep:{dep_key}");
    let slash_prefix = format!("{dep_key}/");
    let mut has_explicit_dep = false;
    let mut activating = Vec::new();

    for (feature_name, items) in features {
        let mut activates = false;
        for item in items {
            if item == &explicit_dep {
                has_explicit_dep = true;
                activates = true;
            } else if item == dep_key || item.starts_with(&slash_prefix) {
                activates = true;
            }
        }
        if activates {
            activating.push(feature_name.as_str());
        }
    }

    if !has_explicit_dep {
        activating.push(dep_key);
    }

    activating.sort_unstable();
    activating.dedup();

    if let [single] = activating.as_slice() {
        format!("feature = {single:?}")
    } else {
        let clauses: Vec<String> = activating
            .iter()
            .map(|feature| format!("feature = {feature:?}"))
            .collect();
        format!("any({})", clauses.join(", "))
    }
}

fn record_crate_ident(
    seen_idents: &mut BTreeMap<String, (String, BTreeSet<Option<String>>)>,
    crate_ident: &str,
    dep_key: &str,
    target_cfg: Option<&str>,
) -> Result<(), RegistryBuildError> {
    let scope = target_cfg.map(str::to_owned);
    match seen_idents.entry(crate_ident.to_owned()) {
        Entry::Vacant(vacant) => {
            let slot = vacant.insert((String::new(), BTreeSet::new()));
            slot.0.push_str(dep_key);
            slot.1 = BTreeSet::from([scope]);
            Ok(())
        }
        Entry::Occupied(mut occupied) => {
            let (first_dependency, scopes) = occupied.get_mut();
            if first_dependency != dep_key
                || scope.is_none()
                || scopes.contains(&None)
                || !scopes.insert(scope)
            {
                return Err(RegistryBuildError::DuplicateCrateIdent {
                    ident: crate_ident.to_owned(),
                    first_dependency: first_dependency.clone(),
                    second_dependency: dep_key.to_owned(),
                });
            }
            Ok(())
        }
    }
}

fn is_valid_rust_ident(ident: &str) -> bool {
    if ident == "_" || RUST_KEYWORDS.contains(&ident) {
        return false;
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn render_registry_source(registrations: &[RegisteredCrate]) -> String {
    let mut source = String::from("pub fn register_all() -> ::beamshift_registry::Registry {\n");
    if registrations.is_empty() {
        source.push_str("    ::beamshift_registry::Registry::new()\n");
    } else {
        source.push_str("    let mut registry = ::beamshift_registry::Registry::new();\n");
        for entry in registrations {
            for guard in &entry.cfg_guards {
                source.push_str("    #[cfg(");
                source.push_str(guard);
                source.push_str(")]\n");
            }
            source.push_str("    ::");
            source.push_str(&entry.crate_ident);
            source.push_str("::register::register(&mut registry);\n");
        }
        source.push_str("    registry\n");
    }
    source.push_str("}\n");
    source
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_compile;
#[cfg(test)]
mod tests_edge_cases;
