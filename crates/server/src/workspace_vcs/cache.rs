// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use beamshift_confined_fs::{ConfinedDir, ConfinedEntryKind, resolve_existing_path};
use tokio::sync::watch;
use tokio::task;
use tracing::warn;

use super::WorkspaceVcsTopology;
use super::discovery::discover_multi_git;
use super::repo_manifest::{
    RepoManifestFingerprint, compute_repo_manifest_fingerprint,
    parse_repo_manifest_with_tracked_files,
};

const MULTI_GIT_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHE_ENTRIES: usize = 256;

#[must_use]
pub(crate) fn global_topology_cache() -> &'static WorkspaceVcsCache {
    static CACHE: OnceLock<WorkspaceVcsCache> = OnceLock::new();
    CACHE.get_or_init(WorkspaceVcsCache::new)
}

pub(crate) async fn inspect_workspace_topology_async(root: &Path) -> Arc<WorkspaceVcsTopology> {
    global_topology_cache().inspect_async(root).await
}

#[must_use]
pub(crate) fn inspect_workspace_topology_sync(root: &Path) -> Arc<WorkspaceVcsTopology> {
    global_topology_cache().inspect_sync(root)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CacheValidation {
    SingleGit,
    RepoManifest(RepoManifestFingerprint),
    Walked {
        root_mtime: Option<SystemTime>,
        cached_at: Instant,
    },
}

struct CachedTopologyEntry {
    topology: Arc<WorkspaceVcsTopology>,
    validation: CacheValidation,
    last_used: Instant,
}

type InFlightRx = watch::Receiver<Option<Arc<WorkspaceVcsTopology>>>;

enum InFlightSlot<'a> {
    Lead(InFlightGuard<'a>),
    Wait(InFlightRx),
}

pub(crate) struct WorkspaceVcsCache {
    entries: Mutex<HashMap<PathBuf, CachedTopologyEntry>>,
    in_flight: Mutex<HashMap<PathBuf, InFlightRx>>,
}

struct InFlightGuard<'a> {
    cache: &'a WorkspaceVcsCache,
    key: PathBuf,
    tx: Option<watch::Sender<Option<Arc<WorkspaceVcsTopology>>>>,
}

impl InFlightGuard<'_> {
    fn complete(mut self, value: Arc<WorkspaceVcsTopology>) {
        self.remove_in_flight();
        if let Some(tx) = self.tx.take() {
            drop(tx.send(Some(value)));
        }
    }

    fn remove_in_flight(&self) {
        let mut map = self
            .cache
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        drop(map.remove(&self.key));
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.remove_in_flight();
    }
}

impl WorkspaceVcsCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) async fn inspect_async(&self, root: &Path) -> Arc<WorkspaceVcsTopology> {
        let raw_key = root.to_path_buf();
        loop {
            let slot = {
                let mut inflight = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(rx) = inflight.get(&raw_key) {
                    InFlightSlot::Wait(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    drop(inflight.insert(raw_key.clone(), rx));
                    InFlightSlot::Lead(InFlightGuard {
                        cache: self,
                        key: raw_key.clone(),
                        tx: Some(tx),
                    })
                }
            };

            match slot {
                InFlightSlot::Lead(guard) => {
                    return self.compute_as_leader(raw_key, guard).await;
                }
                InFlightSlot::Wait(mut rx) => {
                    if let Ok(guard) = rx.wait_for(Option::is_some).await
                        && let Some(topology) = guard.as_ref()
                    {
                        return Arc::clone(topology);
                    }
                }
            }
        }
    }

    async fn compute_as_leader(
        &self,
        raw_key: PathBuf,
        guard: InFlightGuard<'_>,
    ) -> Arc<WorkspaceVcsTopology> {
        let cached_snapshot = {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries
                .get(&raw_key)
                .map(|entry| (Arc::clone(&entry.topology), entry.validation.clone()))
        };

        let key_for_blocking = raw_key.clone();
        let outcome = task::spawn_blocking(move || {
            inspect_or_validate_blocking(&key_for_blocking, cached_snapshot.as_ref())
        })
        .await;

        let (canonical_key, topology, validation) = match outcome {
            Ok(Some((canonical_key, topology, validation))) => {
                (canonical_key, topology, validation)
            }
            Ok(None) => {
                let fallback = Arc::new(WorkspaceVcsTopology::PlainDirectory);
                guard.complete(Arc::clone(&fallback));
                return fallback;
            }
            Err(err) => {
                warn!(path = %raw_key.display(), %err, "workspace topology blocking task failed");
                let fallback = Arc::new(WorkspaceVcsTopology::PlainDirectory);
                guard.complete(Arc::clone(&fallback));
                return fallback;
            }
        };

        self.store_entry(&raw_key, &canonical_key, Arc::clone(&topology), validation);
        guard.complete(Arc::clone(&topology));
        topology
    }

    #[must_use]
    pub(crate) fn inspect_sync(&self, root: &Path) -> Arc<WorkspaceVcsTopology> {
        let raw_key = root.to_path_buf();
        let cached_snapshot = {
            let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries
                .get(&raw_key)
                .map(|entry| (Arc::clone(&entry.topology), entry.validation.clone()))
        };
        let Some((canonical_key, topology, validation)) =
            inspect_or_validate_blocking(&raw_key, cached_snapshot.as_ref())
        else {
            return Arc::new(WorkspaceVcsTopology::PlainDirectory);
        };
        self.store_entry(&raw_key, &canonical_key, Arc::clone(&topology), validation);
        topology
    }

    fn store_entry(
        &self,
        raw_key: &Path,
        canonical_key: &Path,
        topology: Arc<WorkspaceVcsTopology>,
        validation: CacheValidation,
    ) {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_CACHE_ENTRIES && !entries.contains_key(canonical_key) {
            evict_oldest_entry(&mut entries);
        }
        drop(entries.insert(
            canonical_key.to_path_buf(),
            CachedTopologyEntry {
                topology: Arc::clone(&topology),
                validation: validation.clone(),
                last_used: now,
            },
        ));
        if raw_key != canonical_key {
            drop(entries.insert(
                raw_key.to_path_buf(),
                CachedTopologyEntry {
                    topology,
                    validation,
                    last_used: now,
                },
            ));
        }
    }
}

fn evict_oldest_entry(entries: &mut HashMap<PathBuf, CachedTopologyEntry>) {
    let oldest_key = entries
        .iter()
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(key, _)| key.clone());
    if let Some(key) = oldest_key {
        drop(entries.remove(&key));
    }
}

fn inspect_or_validate_blocking(
    root: &Path,
    cached: Option<&(Arc<WorkspaceVcsTopology>, CacheValidation)>,
) -> Option<(PathBuf, Arc<WorkspaceVcsTopology>, CacheValidation)> {
    let canonical = resolve_existing_path(root).ok()?;
    let root_dir = ConfinedDir::open_nofollow(&canonical).ok()?;
    if let Some((cached_topo, validation)) = cached
        && is_cache_entry_fresh(&root_dir, validation)
    {
        return Some((canonical, Arc::clone(cached_topo), validation.clone()));
    }
    let (topology, validation) = detect_topology_uncached(&root_dir);
    Some((canonical, Arc::new(topology), validation))
}

fn is_cache_entry_fresh(root_dir: &ConfinedDir, validation: &CacheValidation) -> bool {
    match validation {
        CacheValidation::SingleGit => has_root_git_entry(root_dir),
        CacheValidation::RepoManifest(expected_fp) => {
            if has_root_git_entry(root_dir) {
                return false;
            }
            let Ok(repo_dir) = root_dir.open_subdir_nofollow(OsStr::new(".repo")) else {
                return false;
            };
            let tracked = expected_fp.tracked_paths();
            &compute_repo_manifest_fingerprint(&repo_dir, &tracked) == expected_fp
        }
        CacheValidation::Walked {
            root_mtime,
            cached_at,
        } => {
            if cached_at.elapsed() > MULTI_GIT_CACHE_TTL {
                return false;
            }
            if has_root_git_entry(root_dir) || has_root_repo_dir(root_dir) {
                return false;
            }
            let current_mtime = dir_mtime(root_dir.as_path());
            current_mtime == *root_mtime
        }
    }
}

fn detect_topology_uncached(root_dir: &ConfinedDir) -> (WorkspaceVcsTopology, CacheValidation) {
    if has_root_git_entry(root_dir) {
        return (WorkspaceVcsTopology::SingleGit, CacheValidation::SingleGit);
    }

    if let Ok(repo_dir) = root_dir.open_subdir_nofollow(OsStr::new(".repo")) {
        let (parsed_outcome, tracked_files) = parse_repo_manifest_with_tracked_files(&repo_dir);
        let fingerprint = compute_repo_manifest_fingerprint(&repo_dir, &tracked_files);
        match parsed_outcome {
            Ok(parsed) => {
                return (
                    WorkspaceVcsTopology::RepoManifest {
                        manifest_file: parsed.manifest_file,
                        local_manifests: parsed.local_manifests,
                        default_remote: parsed.default_remote,
                        default_revision: parsed.default_revision,
                        repos: parsed.repos,
                        parse_error: None,
                    },
                    CacheValidation::RepoManifest(fingerprint),
                );
            }
            Err(err) => {
                warn!(
                    path = %repo_dir.as_path().display(),
                    %err,
                    "failed to parse .repo manifest; recording manifest parse error"
                );
                return (
                    WorkspaceVcsTopology::RepoManifest {
                        manifest_file: String::from("manifest.xml"),
                        local_manifests: Vec::new(),
                        default_remote: None,
                        default_revision: None,
                        repos: Vec::new(),
                        parse_error: Some(err.to_string()),
                    },
                    CacheValidation::RepoManifest(fingerprint),
                );
            }
        }
    }

    let root_mtime = dir_mtime(root_dir.as_path());
    let discovered = discover_multi_git(root_dir);
    let validation = CacheValidation::Walked {
        root_mtime,
        cached_at: Instant::now(),
    };
    if discovered.repos.is_empty() {
        (WorkspaceVcsTopology::PlainDirectory, validation)
    } else {
        (
            WorkspaceVcsTopology::MultiGit {
                repos: discovered.repos,
                truncated: discovered.truncated,
            },
            validation,
        )
    }
}

fn has_root_git_entry(root_dir: &ConfinedDir) -> bool {
    matches!(
        root_dir.stat_entry_nofollow(OsStr::new(".git")),
        Ok(Some(stat)) if matches!(stat.kind, ConfinedEntryKind::Directory | ConfinedEntryKind::File)
    )
}

fn has_root_repo_dir(root_dir: &ConfinedDir) -> bool {
    matches!(
        root_dir.stat_entry_nofollow(OsStr::new(".repo")),
        Ok(Some(stat)) if stat.kind == ConfinedEntryKind::Directory
    )
}

fn dir_mtime(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).ok()?.modified().ok()
}
