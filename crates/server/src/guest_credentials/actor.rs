// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use beamshift_actor::{Actor, ActorContext, Control, Reply};
use beamshift_core::terminal::TabId;
use tokio::task;
use tracing::{debug, warn};

use super::files::{
    legacy_owner_host_file_path, legacy_service_dir, owner_file_name, owner_host_file_path,
    read_optional_file, remove_dir_if_empty, remove_files, service_dir, sweep_untracked_files,
    write_credential_file,
};
use super::{
    CredentialOwner, GuestCredentialsError, GuestService, LoadedFile, ProvisionedFile, SweepScope,
};

pub(super) type KeptTabsSnapshotFn = Box<dyn FnOnce() -> HashSet<TabId> + Send>;

pub(super) enum GuestCredentialsMsg {
    ProvisionHostFile {
        service: GuestService,
        owner: CredentialOwner,
        payload: Vec<u8>,
        reply: Reply<Result<ProvisionedFile, GuestCredentialsError>>,
    },
    ProvisionVmFile {
        service: GuestService,
        vm_id: String,
        payload: Vec<u8>,
        reply: Reply<Result<ProvisionedFile, GuestCredentialsError>>,
    },
    ReadHostFile {
        service: GuestService,
        owner: CredentialOwner,
        reply: Reply<Result<Option<LoadedFile>, GuestCredentialsError>>,
    },
    ReadVmFile {
        service: GuestService,
        vm_id: String,
        reply: Reply<Result<Option<LoadedFile>, GuestCredentialsError>>,
    },
    BindVm {
        service: GuestService,
        tab_id: TabId,
        vm_id: String,
        reply: Reply<()>,
    },
    ReleaseTabHostFile {
        service: GuestService,
        tab_id: TabId,
        reply: Reply<()>,
    },
    RevokeOwner {
        service: GuestService,
        owner: CredentialOwner,
        reply: Reply<()>,
    },
    ReconcileTabs {
        service: GuestService,
        kept_tabs: KeptTabsSnapshotFn,
        live_vm_ids: HashSet<String>,
        reply: Reply<()>,
    },
    SweepStale {
        service: GuestService,
        scope: SweepScope,
        reply: Reply<()>,
    },
}

#[derive(Default)]
struct ServiceFiles {
    active_host_files: HashMap<CredentialOwner, PathBuf>,
    tab_to_vm: HashMap<TabId, String>,
    vm_launch_files: HashMap<String, PathBuf>,
    vm_runtime_files: HashMap<String, PathBuf>,
}

impl ServiceFiles {
    fn active_runtime_filenames(&self, dir: &Path) -> HashSet<OsString> {
        self.active_host_files
            .values()
            .chain(self.vm_launch_files.values())
            .filter(|path| path.parent() == Some(dir))
            .filter_map(|path| path.file_name().map(OsStr::to_os_string))
            .collect()
    }

    fn is_referenced_elsewhere(&self, candidate: &Path) -> bool {
        self.active_host_files
            .values()
            .chain(self.vm_launch_files.values())
            .any(|path| path == candidate)
    }

    fn prune_for_reconcile(
        &mut self,
        service: GuestService,
        dir: &Path,
        kept: &HashSet<TabId>,
        live_vm_ids: &HashSet<String>,
    ) -> (Vec<PathBuf>, HashSet<String>, HashSet<OsString>) {
        let revoke_stale_vms = service.revoke_stale_vms();
        let mut to_remove = Vec::new();
        let stale_tab_owners: Vec<CredentialOwner> = self
            .active_host_files
            .keys()
            .filter(|owner| matches!(owner, CredentialOwner::Tab(tab_id) if !kept.contains(tab_id)))
            .cloned()
            .collect();
        for owner in stale_tab_owners {
            if let Some(path) = self.active_host_files.remove(&owner) {
                to_remove.push(path);
            }
        }
        self.tab_to_vm
            .retain(|tab_id, vm_id| kept.contains(tab_id) && live_vm_ids.contains(vm_id));

        let stale_launch_vms: Vec<String> = self
            .vm_launch_files
            .keys()
            .filter(|vm_id| !live_vm_ids.contains(*vm_id))
            .cloned()
            .collect();
        for vm_id in &stale_launch_vms {
            if let Some(path) = self.vm_launch_files.remove(vm_id) {
                to_remove.push(path);
            }
        }

        let mut stale_vms = HashSet::new();
        let stale_runtime_vms: Vec<String> = self
            .vm_runtime_files
            .keys()
            .filter(|vm_id| !live_vm_ids.contains(*vm_id))
            .cloned()
            .collect();
        for vm_id in stale_runtime_vms {
            if let Some(path) = self.vm_runtime_files.remove(&vm_id)
                && revoke_stale_vms
            {
                to_remove.push(path);
                if !stale_vms.insert(vm_id) {
                    debug!(
                        ?service,
                        "stale runtime VM already queued for credential removal"
                    );
                }
            }
        }
        if revoke_stale_vms {
            let stale_vm_owners: Vec<String> = self
                .active_host_files
                .keys()
                .filter_map(|owner| match owner {
                    CredentialOwner::Vm(vm_id) if !live_vm_ids.contains(vm_id) => {
                        Some(vm_id.clone())
                    }
                    _ => None,
                })
                .collect();
            for vm_id in stale_vm_owners {
                if let Some(path) = self
                    .active_host_files
                    .remove(&CredentialOwner::Vm(vm_id.clone()))
                {
                    to_remove.push(path);
                }
                if !stale_vms.insert(vm_id) {
                    debug!(
                        ?service,
                        "stale VM owner already queued for credential removal"
                    );
                }
            }
            stale_vms.extend(stale_launch_vms);
        }

        let mut filenames = self.active_runtime_filenames(dir);
        filenames.extend(
            kept.iter().map(|tab_id| {
                OsString::from(owner_file_name(&CredentialOwner::Tab(tab_id.clone())))
            }),
        );
        (to_remove, stale_vms, filenames)
    }
}

pub(super) struct GuestCredentialsActor {
    root_dir: PathBuf,
    services: HashMap<GuestService, ServiceFiles>,
    write_seq: u64,
}

impl GuestCredentialsActor {
    pub(super) fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            services: HashMap::new(),
            write_seq: 0,
        }
    }

    fn next_write_seq(&mut self) -> u64 {
        self.write_seq += 1;
        self.write_seq
    }

    fn service_files(&mut self, service: GuestService) -> &mut ServiceFiles {
        self.services.entry(service).or_default()
    }

    async fn provision_host_file(
        &mut self,
        service: GuestService,
        owner: CredentialOwner,
        payload: Vec<u8>,
    ) -> Result<ProvisionedFile, GuestCredentialsError> {
        let dir = service_dir(&self.root_dir, service);
        let path = owner_host_file_path(&self.root_dir, service, &owner);
        write_file_blocking(Some(dir), path.clone(), payload).await?;
        if self
            .service_files(service)
            .active_host_files
            .insert(owner, path.clone())
            .is_some()
        {
            debug!(?service, "refreshed tracked guest credential host file");
        }
        let write_seq = self.next_write_seq();
        Ok(ProvisionedFile { path, write_seq })
    }

    async fn provision_vm_file(
        &mut self,
        service: GuestService,
        vm_id: String,
        payload: Vec<u8>,
    ) -> Result<ProvisionedFile, GuestCredentialsError> {
        let vm_dir = lookup_vm_data_dir(vm_id.clone()).await?;
        let (dir_to_ensure, target_path, is_vm_runtime_file) = match vm_dir {
            Some(dir) => (None, dir.join(service.vm_config_file_name()), true),
            None if service.fallback_to_host_file() => (
                Some(service_dir(&self.root_dir, service)),
                owner_host_file_path(&self.root_dir, service, &CredentialOwner::Vm(vm_id.clone())),
                false,
            ),
            None => return Err(GuestCredentialsError::VmRuntimeDirMissing { vm_id }),
        };

        write_file_blocking(dir_to_ensure, target_path.clone(), payload).await?;

        let stale = {
            let files = self.service_files(service);
            let mut to_remove = Vec::new();
            if is_vm_runtime_file {
                if let Some(prev) = files
                    .vm_runtime_files
                    .insert(vm_id.clone(), target_path.clone())
                    && prev != target_path
                {
                    to_remove.push(prev);
                }
                if let Some(prev_fallback) = files
                    .active_host_files
                    .remove(&CredentialOwner::Vm(vm_id.clone()))
                    && prev_fallback != target_path
                {
                    to_remove.push(prev_fallback);
                }
            } else if let Some(prev) = files
                .active_host_files
                .insert(CredentialOwner::Vm(vm_id.clone()), target_path.clone())
                && prev != target_path
            {
                to_remove.push(prev);
            }
            if let Some(prev_launch) = files.vm_launch_files.remove(&vm_id)
                && prev_launch != target_path
                && !files.is_referenced_elsewhere(&prev_launch)
            {
                to_remove.push(prev_launch);
            }
            to_remove
        };

        if !stale.is_empty() {
            remove_files_blocking(stale, None).await;
        }
        let write_seq = self.next_write_seq();
        Ok(ProvisionedFile {
            path: target_path,
            write_seq,
        })
    }

    async fn read_host_file(
        &mut self,
        service: GuestService,
        owner: CredentialOwner,
    ) -> Result<Option<LoadedFile>, GuestCredentialsError> {
        let canonical = owner_host_file_path(&self.root_dir, service, &owner);
        let legacy = legacy_owner_host_file_path(&self.root_dir, service, &owner);
        let Some((path, bytes)) = read_host_file_with_legacy_blocking(canonical, legacy).await?
        else {
            return Ok(None);
        };
        if self
            .service_files(service)
            .active_host_files
            .insert(owner, path)
            .is_some()
        {
            debug!(?service, "refreshed tracked guest credential host file");
        }
        let write_seq = self.next_write_seq();
        Ok(Some(LoadedFile { bytes, write_seq }))
    }

    async fn read_vm_file(
        &mut self,
        service: GuestService,
        vm_id: String,
    ) -> Result<Option<LoadedFile>, GuestCredentialsError> {
        let Some(vm_dir) = lookup_vm_data_dir(vm_id.clone()).await? else {
            return Ok(None);
        };
        let path = vm_dir.join(service.vm_config_file_name());
        let Some(bytes) = read_file_blocking(path.clone()).await? else {
            return Ok(None);
        };
        if self
            .service_files(service)
            .vm_runtime_files
            .insert(vm_id, path)
            .is_some()
        {
            debug!(?service, "refreshed tracked guest credential VM file");
        }
        let write_seq = self.next_write_seq();
        Ok(Some(LoadedFile { bytes, write_seq }))
    }

    async fn bind_vm(&mut self, service: GuestService, tab_id: TabId, vm_id: String) {
        let vm_runtime_path = match lookup_vm_data_dir(vm_id.clone()).await {
            Ok(Some(dir)) => Some(dir.join(service.vm_config_file_name())),
            Ok(None) => None,
            Err(err) => {
                warn!(%vm_id, %err, "failed to resolve VM runtime directory during bind");
                None
            }
        };

        let stale = {
            let files = self.service_files(service);
            if files
                .tab_to_vm
                .insert(tab_id.clone(), vm_id.clone())
                .is_some()
            {
                debug!(?service, tab = %tab_id, %vm_id, "updated guest credential tab-to-vm binding");
            }
            if let Some(vm_path) = vm_runtime_path
                && !files.vm_runtime_files.contains_key(&vm_id)
                && files
                    .vm_runtime_files
                    .insert(vm_id.clone(), vm_path)
                    .is_some()
            {
                debug!(?service, %vm_id, "replaced tracked guest credential VM file during bind");
            }
            let mut to_remove = Vec::new();
            if let Some(launch_path) = files
                .active_host_files
                .get(&CredentialOwner::Tab(tab_id))
                .cloned()
                && let Some(prev_launch) = files.vm_launch_files.insert(vm_id, launch_path.clone())
                && prev_launch != launch_path
                && !files.is_referenced_elsewhere(&prev_launch)
            {
                to_remove.push(prev_launch);
            }
            to_remove
        };

        if !stale.is_empty() {
            remove_files_blocking(stale, None).await;
        }
    }

    async fn release_tab_host_file(&mut self, service: GuestService, tab_id: TabId) {
        let owner = CredentialOwner::Tab(tab_id.clone());
        let canonical = owner_host_file_path(&self.root_dir, service, &owner);
        let legacy = legacy_owner_host_file_path(&self.root_dir, service, &owner);
        let legacy_dir = legacy_service_dir(&self.root_dir, service);
        let paths = {
            let files = self.service_files(service);
            let mut to_remove = Vec::new();
            if let Some(path) = files.active_host_files.remove(&owner) {
                to_remove.push(path);
            }
            if let Some(vm_id) = files.tab_to_vm.remove(&tab_id) {
                let other_tab_for_vm = files.tab_to_vm.values().any(|bound| bound == &vm_id);
                let remove_launch = files.vm_launch_files.get(&vm_id).is_some_and(|launch| {
                    launch == &canonical || legacy.as_ref() == Some(launch) || !other_tab_for_vm
                });
                if remove_launch && let Some(launch) = files.vm_launch_files.remove(&vm_id) {
                    to_remove.push(launch);
                }
            }
            if !files.is_referenced_elsewhere(&canonical) {
                to_remove.push(canonical);
            }
            if let Some(legacy_path) = legacy
                && !files.is_referenced_elsewhere(&legacy_path)
            {
                to_remove.push(legacy_path);
            }
            to_remove
        };

        if !paths.is_empty() {
            remove_files_blocking(paths, legacy_dir).await;
        }
    }

    async fn revoke_owner(&mut self, service: GuestService, owner: CredentialOwner) {
        let legacy_dir = legacy_service_dir(&self.root_dir, service);
        match owner {
            CredentialOwner::Tab(tab_id) => {
                self.release_tab_host_file(service, tab_id).await;
            }
            CredentialOwner::Vm(vm_id) => {
                let vm_owner = CredentialOwner::Vm(vm_id.clone());
                let canonical_host = owner_host_file_path(&self.root_dir, service, &vm_owner);
                let legacy_host = legacy_owner_host_file_path(&self.root_dir, service, &vm_owner);
                let vm_runtime_path = match lookup_vm_data_dir(vm_id.clone()).await {
                    Ok(Some(dir)) => Some(dir.join(service.vm_config_file_name())),
                    Ok(None) => None,
                    Err(err) => {
                        warn!(%vm_id, %err, "failed to resolve VM runtime directory during revocation");
                        None
                    }
                };
                let paths = {
                    let files = self.service_files(service);
                    let mut to_remove = vec![canonical_host];
                    if let Some(legacy_path) = legacy_host {
                        to_remove.push(legacy_path);
                    }
                    if let Some(vm_path) = vm_runtime_path {
                        to_remove.push(vm_path);
                    }
                    if let Some(path) = files.vm_runtime_files.remove(&vm_id) {
                        to_remove.push(path);
                    }
                    if let Some(path) = files.vm_launch_files.remove(&vm_id) {
                        to_remove.push(path);
                    }
                    if let Some(path) = files.active_host_files.remove(&vm_owner) {
                        to_remove.push(path);
                    }
                    let bound_tabs: Vec<TabId> = files
                        .tab_to_vm
                        .iter()
                        .filter(|&(_, bound_vm)| bound_vm == &vm_id)
                        .map(|(tab_id, _)| tab_id.clone())
                        .collect();
                    for tab_id in bound_tabs {
                        if files.tab_to_vm.remove(&tab_id).is_some()
                            && let Some(path) = files
                                .active_host_files
                                .remove(&CredentialOwner::Tab(tab_id))
                        {
                            to_remove.push(path);
                        }
                    }
                    to_remove
                };
                remove_files_blocking(paths, legacy_dir).await;
            }
            CredentialOwner::ManagerConversation(_) | CredentialOwner::Discovery(_) => {
                let canonical = owner_host_file_path(&self.root_dir, service, &owner);
                let legacy = legacy_owner_host_file_path(&self.root_dir, service, &owner);
                let mut paths = vec![canonical];
                if let Some(legacy_path) = legacy {
                    paths.push(legacy_path);
                }
                if let Some(path) = self.service_files(service).active_host_files.remove(&owner) {
                    paths.push(path);
                }
                remove_files_blocking(paths, legacy_dir).await;
            }
        }
    }

    async fn reconcile_tabs(
        &mut self,
        service: GuestService,
        kept_tabs: KeptTabsSnapshotFn,
        live_vm_ids: HashSet<String>,
    ) {
        let kept = kept_tabs();
        let untracked_kept: Vec<(TabId, PathBuf, Option<PathBuf>)> = {
            let files = self.services.get(&service);
            kept.iter()
                .filter(|tab_id| {
                    !files.is_some_and(|entry| {
                        entry
                            .active_host_files
                            .contains_key(&CredentialOwner::Tab((*tab_id).clone()))
                    })
                })
                .map(|tab_id| {
                    let owner = CredentialOwner::Tab(tab_id.clone());
                    (
                        tab_id.clone(),
                        owner_host_file_path(&self.root_dir, service, &owner),
                        legacy_owner_host_file_path(&self.root_dir, service, &owner),
                    )
                })
                .collect()
        };
        if !untracked_kept.is_empty() {
            let existing_kept_files = find_existing_tab_files_blocking(untracked_kept).await;
            let files = self.service_files(service);
            for (tab_id, path) in existing_kept_files {
                if files
                    .active_host_files
                    .insert(CredentialOwner::Tab(tab_id), path)
                    .is_some()
                {
                    debug!(?service, "refreshed kept tab guest credential host file");
                }
            }
        }

        let dir = service_dir(&self.root_dir, service);
        let legacy_dir = legacy_service_dir(&self.root_dir, service);
        let (mut all_removals, stale_vm_ids, kept_filenames) = self
            .service_files(service)
            .prune_for_reconcile(service, &dir, &kept, &live_vm_ids);
        let legacy_sweep = legacy_dir.map(|path| {
            let kept_legacy = self.service_files(service).active_runtime_filenames(&path);
            (path, kept_legacy)
        });

        if service.revoke_stale_vms() {
            for vm_id in stale_vm_ids {
                match lookup_vm_data_dir(vm_id.clone()).await {
                    Ok(Some(vm_dir)) => {
                        all_removals.push(vm_dir.join(service.vm_config_file_name()));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(
                            ?service,
                            %vm_id,
                            %err,
                            "failed to resolve VM runtime directory while reconciling stale credentials"
                        );
                    }
                }
            }
        }
        reconcile_files_blocking(
            dir,
            kept_filenames,
            all_removals,
            legacy_sweep,
            SweepScope::TabsAndVms,
        )
        .await;
    }

    async fn sweep_stale(&mut self, service: GuestService, scope: SweepScope) {
        let dir = service_dir(&self.root_dir, service);
        let legacy_dir = legacy_service_dir(&self.root_dir, service);
        let (kept_filenames, legacy_sweep) = {
            let files = self.service_files(service);
            let kept = files.active_runtime_filenames(&dir);
            let legacy = legacy_dir.map(|path| {
                let kept_legacy = files.active_runtime_filenames(&path);
                (path, kept_legacy)
            });
            (kept, legacy)
        };
        reconcile_files_blocking(dir, kept_filenames, Vec::new(), legacy_sweep, scope).await;
    }
}

impl Actor for GuestCredentialsActor {
    type Message = GuestCredentialsMsg;

    async fn handle(
        &mut self,
        msg: Self::Message,
        _ctx: &mut ActorContext<Self::Message>,
    ) -> Control {
        match msg {
            GuestCredentialsMsg::ProvisionHostFile {
                service,
                owner,
                payload,
                reply,
            } => {
                reply.send(self.provision_host_file(service, owner, payload).await);
            }
            GuestCredentialsMsg::ProvisionVmFile {
                service,
                vm_id,
                payload,
                reply,
            } => {
                reply.send(self.provision_vm_file(service, vm_id, payload).await);
            }
            GuestCredentialsMsg::ReadHostFile {
                service,
                owner,
                reply,
            } => {
                reply.send(self.read_host_file(service, owner).await);
            }
            GuestCredentialsMsg::ReadVmFile {
                service,
                vm_id,
                reply,
            } => {
                reply.send(self.read_vm_file(service, vm_id).await);
            }
            GuestCredentialsMsg::BindVm {
                service,
                tab_id,
                vm_id,
                reply,
            } => {
                self.bind_vm(service, tab_id, vm_id).await;
                reply.send(());
            }
            GuestCredentialsMsg::ReleaseTabHostFile {
                service,
                tab_id,
                reply,
            } => {
                self.release_tab_host_file(service, tab_id).await;
                reply.send(());
            }
            GuestCredentialsMsg::RevokeOwner {
                service,
                owner,
                reply,
            } => {
                self.revoke_owner(service, owner).await;
                reply.send(());
            }
            GuestCredentialsMsg::ReconcileTabs {
                service,
                kept_tabs,
                live_vm_ids,
                reply,
            } => {
                self.reconcile_tabs(service, kept_tabs, live_vm_ids).await;
                reply.send(());
            }
            GuestCredentialsMsg::SweepStale {
                service,
                scope,
                reply,
            } => {
                self.sweep_stale(service, scope).await;
                reply.send(());
            }
        }
        Control::Continue
    }
}

async fn write_file_blocking(
    dir_to_ensure: Option<PathBuf>,
    path: PathBuf,
    payload: Vec<u8>,
) -> Result<(), GuestCredentialsError> {
    task::spawn_blocking(move || write_credential_file(dir_to_ensure.as_deref(), &path, &payload))
        .await
        .map_err(|source| GuestCredentialsError::BlockingTask { source })?
}

async fn read_file_blocking(path: PathBuf) -> Result<Option<Vec<u8>>, GuestCredentialsError> {
    task::spawn_blocking(move || read_optional_file(&path))
        .await
        .map_err(|source| GuestCredentialsError::BlockingTask { source })?
}

async fn read_host_file_with_legacy_blocking(
    canonical: PathBuf,
    legacy: Option<PathBuf>,
) -> Result<Option<(PathBuf, Vec<u8>)>, GuestCredentialsError> {
    task::spawn_blocking(move || {
        if let Some(bytes) = read_optional_file(&canonical)? {
            return Ok(Some((canonical, bytes)));
        }
        if let Some(legacy_path) = legacy
            && let Some(bytes) = read_optional_file(&legacy_path)?
        {
            return Ok(Some((legacy_path, bytes)));
        }
        Ok(None)
    })
    .await
    .map_err(|source| GuestCredentialsError::BlockingTask { source })?
}

async fn find_existing_tab_files_blocking(
    candidates: Vec<(TabId, PathBuf, Option<PathBuf>)>,
) -> Vec<(TabId, PathBuf)> {
    match task::spawn_blocking(move || {
        candidates
            .into_iter()
            .filter_map(|(tab_id, canonical, legacy)| {
                if canonical.is_file() {
                    Some((tab_id, canonical))
                } else {
                    legacy
                        .filter(|path| path.is_file())
                        .map(|path| (tab_id, path))
                }
            })
            .collect()
    })
    .await
    {
        Ok(found) => found,
        Err(err) => {
            warn!(%err, "kept tab guest credential lookup task ended abnormally");
            Vec::new()
        }
    }
}

async fn lookup_vm_data_dir(vm_id: String) -> Result<Option<PathBuf>, GuestCredentialsError> {
    task::spawn_blocking(move || beamshift_isolated_vm::vm_data_dir(&vm_id))
        .await
        .map_err(|source| GuestCredentialsError::BlockingTask { source })
}

async fn remove_files_blocking(paths: Vec<PathBuf>, legacy_dir: Option<PathBuf>) {
    if let Err(err) = task::spawn_blocking(move || {
        remove_files(&paths);
        if let Some(dir) = legacy_dir {
            remove_dir_if_empty(&dir);
        }
    })
    .await
    {
        warn!(%err, "guest credential file removal task ended abnormally");
    }
}

async fn reconcile_files_blocking(
    dir: PathBuf,
    kept_filenames: HashSet<OsString>,
    explicit_removals: Vec<PathBuf>,
    legacy_sweep: Option<(PathBuf, HashSet<OsString>)>,
    scope: SweepScope,
) {
    if let Err(err) = task::spawn_blocking(move || {
        remove_files(&explicit_removals);
        sweep_untracked_files(&dir, &kept_filenames, scope);
        if let Some((legacy_dir, kept_legacy)) = legacy_sweep {
            sweep_untracked_files(&legacy_dir, &kept_legacy, scope);
            remove_dir_if_empty(&legacy_dir);
        }
    })
    .await
    {
        warn!(%err, "guest credential sweep task ended abnormally");
    }
}
