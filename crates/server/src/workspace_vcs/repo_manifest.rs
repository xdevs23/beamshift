// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use beamshift_confined_fs::ConfinedDir;
use tracing::warn;

use super::WorkspaceRepoEntry;
use super::repo_manifest_fs::{
    FileStatStamp, is_xml_filename, normalize_repo_rel_path, read_bounded_regular_file,
    resolve_confined_manifest_file, resolve_include_target, stat_stamp_nofollow,
};
use super::repo_worktrees::{read_repo_worktree_metadata, resolve_local_repo_manifest_root};

pub(crate) use super::repo_manifest_fs::RepoManifestError;

const MAX_INCLUDE_DEPTH: usize = 8;
const MAX_MANIFEST_FILES: usize = 128;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RepoManifestFingerprint {
    manifest_link_stamp: Option<FileStatStamp>,
    manifest_target_path: Option<PathBuf>,
    manifest_target_stamp: Option<FileStatStamp>,
    manifests_dir_mtime: Option<SystemTime>,
    local_manifests_dir_mtime: Option<SystemTime>,
    worktree_meta_stamp: Option<FileStatStamp>,
    local_manifest_entries: Vec<(String, FileStatStamp)>,
    tracked_files: Vec<(PathBuf, Option<FileStatStamp>)>,
}

impl RepoManifestFingerprint {
    #[must_use]
    pub(crate) fn tracked_paths(&self) -> Vec<PathBuf> {
        self.tracked_files
            .iter()
            .map(|(path, _)| path.clone())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedRepoManifest {
    pub(crate) manifest_file: String,
    pub(crate) local_manifests: Vec<String>,
    pub(crate) default_remote: Option<String>,
    pub(crate) default_revision: Option<String>,
    pub(crate) repos: Vec<WorkspaceRepoEntry>,
    pub(crate) parsed_files: Vec<PathBuf>,
}

#[derive(Default)]
struct ManifestAccumulator {
    default_remote: Option<String>,
    default_revision: Option<String>,
    remotes: HashSet<String>,
    projects_by_path: BTreeMap<String, WorkspaceRepoEntry>,
    parsed_files: usize,
    tracked_files: BTreeSet<PathBuf>,
}

pub(crate) fn compute_repo_manifest_fingerprint(
    repo_dir: &ConfinedDir,
    extra_files: &[PathBuf],
) -> RepoManifestFingerprint {
    let repo_root = repo_dir.as_path();
    let allowed_roots = resolve_allowed_manifest_roots(repo_dir);
    let manifest_xml = repo_root.join("manifest.xml");
    let manifest_link_stamp = stat_stamp_nofollow(&manifest_xml);
    let manifest_target_path = resolve_confined_manifest_file(&allowed_roots, &manifest_xml).ok();
    let manifest_target_stamp = manifest_target_path
        .as_deref()
        .and_then(stat_stamp_nofollow);
    let manifests_dir_mtime = fs::symlink_metadata(repo_root.join("manifests"))
        .ok()
        .and_then(|meta| meta.modified().ok());
    let local_dir = repo_root.join("local_manifests");
    let local_manifests_dir_mtime = fs::symlink_metadata(&local_dir)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let worktree_meta_stamp = stat_stamp_nofollow(&repo_root.join("beamshift-worktree.json"));

    let mut local_manifest_entries = Vec::new();
    if let Ok(local_confined) = repo_dir.open_subdir_nofollow(OsStr::new("local_manifests"))
        && let Ok(names) = local_confined.list_entry_names()
    {
        let mut xml_names: Vec<String> = names
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .filter(|name| is_xml_filename(name))
            .collect();
        xml_names.sort();
        for name in xml_names {
            let full = local_confined.as_path().join(&name);
            if let Some(stamp) = stat_stamp_nofollow(&full) {
                local_manifest_entries.push((name, stamp));
            }
        }
    }

    let unique_files: BTreeSet<&PathBuf> = extra_files.iter().collect();
    let tracked_files: Vec<(PathBuf, Option<FileStatStamp>)> = unique_files
        .into_iter()
        .map(|path| (path.clone(), stat_stamp_nofollow(path)))
        .collect();

    RepoManifestFingerprint {
        manifest_link_stamp,
        manifest_target_path,
        manifest_target_stamp,
        manifests_dir_mtime,
        local_manifests_dir_mtime,
        worktree_meta_stamp,
        local_manifest_entries,
        tracked_files,
    }
}

#[cfg(test)]
pub(crate) fn parse_repo_manifest(
    repo_dir: &ConfinedDir,
) -> Result<ParsedRepoManifest, RepoManifestError> {
    parse_repo_manifest_with_tracked_files(repo_dir).0
}

pub(crate) fn parse_repo_manifest_with_tracked_files(
    repo_dir: &ConfinedDir,
) -> (Result<ParsedRepoManifest, RepoManifestError>, Vec<PathBuf>) {
    let mut acc = ManifestAccumulator::default();
    let result = parse_repo_manifest_inner(repo_dir, &mut acc);
    let tracked: Vec<PathBuf> = acc.tracked_files.into_iter().collect();
    match result {
        Ok(mut parsed) => {
            parsed.parsed_files.clone_from(&tracked);
            (Ok(parsed), tracked)
        }
        Err(err) => (Err(err), tracked),
    }
}

fn parse_repo_manifest_inner(
    repo_dir: &ConfinedDir,
    acc: &mut ManifestAccumulator,
) -> Result<ParsedRepoManifest, RepoManifestError> {
    let repo_root = repo_dir.as_path();
    let allowed_roots = resolve_allowed_manifest_roots(repo_dir);
    let entry_path = repo_root.join("manifest.xml");
    let resolved_entry = resolve_confined_manifest_file(&allowed_roots, &entry_path)?;
    let manifest_file = allowed_roots
        .iter()
        .find_map(|root| resolved_entry.strip_prefix(root).ok())
        .and_then(Path::to_str)
        .map_or_else(|| String::from("manifest.xml"), str::to_owned);

    let manifests_root = repo_root.join("manifests");
    let mut active_stack = HashSet::new();
    parse_manifest_file_recursive(
        &allowed_roots,
        &manifests_root,
        &resolved_entry,
        0,
        &mut active_stack,
        acc,
    )?;

    let mut local_manifests = Vec::new();
    if let Ok(local_dir) = repo_dir.open_subdir_nofollow(OsStr::new("local_manifests"))
        && let Ok(names) = local_dir.list_entry_names()
    {
        let mut xml_names: Vec<String> = names
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .filter(|name| is_xml_filename(name))
            .collect();
        xml_names.sort();
        for name in xml_names {
            let candidate = local_dir.as_path().join(&name);
            let resolved_local = match resolve_confined_manifest_file(&allowed_roots, &candidate) {
                Ok(path) => path,
                Err(err) => {
                    warn!(
                        file = %candidate.display(),
                        %err,
                        "skipping invalid or escaping local manifest entry"
                    );
                    continue;
                }
            };
            parse_manifest_file_recursive(
                &allowed_roots,
                &manifests_root,
                &resolved_local,
                0,
                &mut active_stack,
                acc,
            )?;
            local_manifests.push(format!("local_manifests/{name}"));
        }
    }

    let repos = std::mem::take(&mut acc.projects_by_path)
        .into_values()
        .collect();
    Ok(ParsedRepoManifest {
        manifest_file,
        local_manifests,
        default_remote: acc.default_remote.take(),
        default_revision: acc.default_revision.take(),
        repos,
        parsed_files: Vec::new(),
    })
}

fn resolve_allowed_manifest_roots(repo_dir: &ConfinedDir) -> Vec<PathBuf> {
    let repo_root = repo_dir.as_path();
    let canonical_repo = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut roots = vec![canonical_repo.clone()];
    if let Some(primary_repo) = resolve_verified_worktree_primary_repo_root(&canonical_repo)
        && primary_repo != canonical_repo
    {
        roots.push(primary_repo);
    }
    roots
}

fn resolve_verified_worktree_primary_repo_root(wt_repo_dir: &Path) -> Option<PathBuf> {
    let wt_root = wt_repo_dir.parent()?;
    let meta = read_repo_worktree_metadata(wt_root)?;
    let primary_path = Path::new(&meta.primary_root);
    if !primary_path.is_absolute() {
        return None;
    }
    let canonical_primary = resolve_local_repo_manifest_root(primary_path)?;
    let primary_repo = canonical_primary.join(".repo");
    let primary_repo_meta = fs::symlink_metadata(&primary_repo).ok()?;
    if primary_repo_meta.file_type().is_symlink() || !primary_repo_meta.is_dir() {
        return None;
    }
    let canonical_primary_repo = fs::canonicalize(&primary_repo).ok()?;
    if canonical_primary_repo == wt_repo_dir {
        return None;
    }

    let wt_manifest_link = wt_repo_dir.join("manifest.xml");
    let link_meta = fs::symlink_metadata(&wt_manifest_link).ok()?;
    if !link_meta.file_type().is_symlink() {
        return None;
    }
    let resolved_target = resolve_confined_manifest_file(
        std::slice::from_ref(&canonical_primary_repo),
        &wt_manifest_link,
    )
    .ok()?;
    resolved_target
        .starts_with(&canonical_primary_repo)
        .then_some(canonical_primary_repo)
}

fn parse_manifest_file_recursive(
    allowed_roots: &[PathBuf],
    manifests_root: &Path,
    file_path: &Path,
    depth: usize,
    active_stack: &mut HashSet<PathBuf>,
    acc: &mut ManifestAccumulator,
) -> Result<(), RepoManifestError> {
    if acc.parsed_files >= MAX_MANIFEST_FILES {
        return Err(RepoManifestError::TooManyManifestFiles);
    }
    let canonical = file_path.to_path_buf();
    acc.tracked_files.extend([canonical.clone()]);
    if !active_stack.insert(canonical.clone()) {
        return Err(RepoManifestError::IncludeCycle { path: canonical });
    }
    acc.parsed_files = acc.parsed_files.saturating_add(1);

    let outcome = (|| {
        let xml_text = read_bounded_regular_file(file_path)?;
        let doc = roxmltree::Document::parse(&xml_text).map_err(|source| {
            RepoManifestError::XmlParse {
                path: file_path.to_path_buf(),
                source,
            }
        })?;
        let root = doc.root_element();
        if root.tag_name().name() != "manifest" {
            return Ok(());
        }
        let current_dir = file_path.parent().unwrap_or(manifests_root);
        for child in root.children().filter(roxmltree::Node::is_element) {
            match child.tag_name().name() {
                "default" => {
                    if let Some(remote) = non_empty_attr(child, "remote") {
                        acc.default_remote = Some(remote.to_owned());
                    }
                    if let Some(revision) = non_empty_attr(child, "revision") {
                        acc.default_revision = Some(revision.to_owned());
                    }
                }
                "remote" => {
                    if let Some(name) = non_empty_attr(child, "name") {
                        acc.remotes.extend([name.to_owned()]);
                    }
                }
                "include" => {
                    if let Some(name) = non_empty_attr(child, "name") {
                        if depth >= MAX_INCLUDE_DEPTH {
                            return Err(RepoManifestError::IncludeDepthExceeded {
                                include: name.to_owned(),
                            });
                        }
                        let include_path = resolve_include_target(
                            allowed_roots,
                            manifests_root,
                            current_dir,
                            name,
                        )?;
                        parse_manifest_file_recursive(
                            allowed_roots,
                            manifests_root,
                            &include_path,
                            depth + 1,
                            active_stack,
                            acc,
                        )?;
                    }
                }
                "project" => apply_project_node(child, acc)?,
                "remove-project" => apply_remove_project_node(child, acc)?,
                "extend-project" => apply_extend_project_node(child, acc)?,
                _ => {}
            }
        }
        Ok(())
    })();

    active_stack.retain(|item| item != &canonical);
    outcome
}

fn apply_project_node(
    node: roxmltree::Node<'_, '_>,
    acc: &mut ManifestAccumulator,
) -> Result<(), RepoManifestError> {
    let Some(name) = non_empty_attr(node, "name") else {
        return Ok(());
    };
    let raw_path = non_empty_attr(node, "path").unwrap_or(name);
    let rel_path = normalize_repo_rel_path(raw_path)?;
    let remote = non_empty_attr(node, "remote")
        .map(str::to_owned)
        .or_else(|| acc.default_remote.clone());
    let revision = non_empty_attr(node, "revision")
        .map(str::to_owned)
        .or_else(|| acc.default_revision.clone());
    let groups = parse_groups_attr(node.attribute("groups"));

    drop(acc.projects_by_path.insert(
        rel_path.clone(),
        WorkspaceRepoEntry {
            rel_path,
            name: Some(name.to_owned()),
            remote,
            revision,
            groups,
        },
    ));
    Ok(())
}

fn apply_remove_project_node(
    node: roxmltree::Node<'_, '_>,
    acc: &mut ManifestAccumulator,
) -> Result<(), RepoManifestError> {
    let name = non_empty_attr(node, "name");
    let path = match non_empty_attr(node, "path") {
        Some(raw) => Some(normalize_repo_rel_path(raw)?),
        None => None,
    };
    match (name, path) {
        (Some(target_name), Some(target_path)) => {
            acc.projects_by_path.retain(|rel_path, entry| {
                !(rel_path == &target_path && entry.name.as_deref() == Some(target_name))
            });
        }
        (None, Some(target_path)) => {
            drop(acc.projects_by_path.remove(&target_path));
        }
        (Some(target_name), None) => {
            acc.projects_by_path
                .retain(|_, entry| entry.name.as_deref() != Some(target_name));
        }
        (None, None) => {}
    }
    Ok(())
}

fn apply_extend_project_node(
    node: roxmltree::Node<'_, '_>,
    acc: &mut ManifestAccumulator,
) -> Result<(), RepoManifestError> {
    let target_name = non_empty_attr(node, "name");
    let target_path = match non_empty_attr(node, "path") {
        Some(raw) => Some(normalize_repo_rel_path(raw)?),
        None => None,
    };
    let remote_override = non_empty_attr(node, "remote").map(str::to_owned);
    let revision_override = non_empty_attr(node, "revision").map(str::to_owned);
    let groups_attr = node.attribute("groups");

    for entry in acc.projects_by_path.values_mut() {
        let name_matches = target_name.is_none_or(|n| entry.name.as_deref() == Some(n));
        let path_matches = target_path.as_deref().is_none_or(|p| entry.rel_path == p);
        if !(name_matches && path_matches) {
            continue;
        }
        if let Some(ref remote) = remote_override {
            entry.remote = Some(remote.clone());
        }
        if let Some(ref revision) = revision_override {
            entry.revision = Some(revision.clone());
        }
        if let Some(raw_groups) = groups_attr {
            merge_groups(&mut entry.groups, raw_groups);
        }
    }
    Ok(())
}

fn non_empty_attr<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attribute(name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_groups_attr(raw: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(text) = raw {
        merge_groups(&mut out, text);
    }
    out
}

fn merge_groups(target: &mut Vec<String>, raw: &str) {
    for token in raw.split([',', ' ', '\t', '\n', '\r']) {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(removed) = trimmed.strip_prefix('-') {
            target.retain(|item| item != removed);
        } else if !target.iter().any(|item| item == trimmed) {
            target.push(trimmed.to_owned());
        }
    }
}
