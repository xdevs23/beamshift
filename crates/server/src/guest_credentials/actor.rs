// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use beamshift_actor::{Actor, ActorContext, Control, Reply};
use beamshift_core::terminal::TabId;
use tokio::task;
use tracing::{debug, warn};

use super::files::{
    owner_file_name, owner_host_file_path, read_optional_file, remove_files, service_dir,
    sweep_untracked_files, write_credential_file,
};
use super::{CredentialOwner, GuestCredentialsError, GuestService};

pub(super) type KeptTabsSnapshotFn = Box<dyn FnOnce() -> HashSet<TabId> + Send>;

pub(super) enum GuestCredentialsMsg {
    ProvisionHostFile {
        service: GuestService,
        owner: CredentialOwner,
        payload: Vec<u8>,
        reply: Reply<Result<PathBuf, GuestCredentialsError>>,
    },
    ProvisionVmFile {
        service: GuestService,
        vm_id: String,
        payload: Vec<u8>,
        fallback_to_host_file: bool,
        reply: Reply<Result<PathBuf, GuestCredentialsError>>,
    },
    ReadHostFile {
        service: GuestService,
        owner: CredentialOwner,
        track_if_found: bool,
        reply: Reply<Result<Option<Vec<u8>>, GuestCredentialsError>>,
    },
    ReadVmFile {
        service: GuestService,
        vm_id: String,
        track_if_found: bool,
        reply: Reply<Result<Option<Vec<u8>>, GuestCredentialsError>>,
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
        revoke_stale_vms: bool,
        reply: Reply<()>,
    },
    SweepStale {
        service: GuestService,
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
        dir: &Path,
        kept: &HashSet<TabId>,
        live_vm_ids: &HashSet<String>,
        revoke_stale_vms: bool,
    ) -> (Vec<PathBuf>, HashSet<String>, HashSet<OsString>) {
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
                stale_vms.extend(std::iter::once(vm_id));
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
                stale_vms.extend(std::iter::once(vm_id));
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
}

impl GuestCredentialsActor {
    pub(super) fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            services: HashMap::new(),
        }
    }

    fn service_files(&mut self, service: GuestService) -> &mut ServiceFiles {
        self.services.entry(service).or_default()
    }

    async fn provision_host_file(
        &mut self,
        service: GuestService,
        owner: CredentialOwner,
        payload: Vec<u8>,
    ) -> Result<PathBuf, GuestCredentialsError> {
        let dir = service_dir(&self.root_dir, service);
        let path = owner_host_file_path(&self.root_dir, service, &owner);
        write_file_blocking(Some(dir), path.clone(), payload).await?;
        let previous = self
            .service_files(service)
            .active_host_files
            .insert(owner, path.clone());
        if let Some(old_path) = previous
            && old_path != path
            && !self
                .service_files(service)
                .is_referenced_elsewhere(&old_path)
        {
            remove_files_blocking(vec![old_path]).await;
        }
        Ok(path)
    }

    async fn provision_vm_file(
        &mut self,
        service: GuestService,
        vm_id: String,
        payload: Vec<u8>,
        fallback_to_host_file: bool,
    ) -> Result<PathBuf, GuestCredentialsError> {
        let vm_dir = lookup_vm_data_dir(vm_id.clone()).await?;
        let (dir_to_ensure, target_path, is_vm_runtime_file) = match vm_dir {
            Some(dir) => (None, dir.join(service.vm_config_file_name()), true),
            None if fallback_to_host_file => (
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
            remove_files_blocking(stale).await;
        }
        Ok(target_path)
    }

    async fn read_host_file(
        &mut self,
        service: GuestService,
        owner: CredentialOwner,
        track_if_found: bool,
    ) -> Result<Option<Vec<u8>>, GuestCredentialsError> {
        let path = owner_host_file_path(&self.root_dir, service, &owner);
        let bytes = read_file_blocking(path.clone()).await?;
        if bytes.is_some()
            && track_if_found
            && self
                .service_files(service)
                .active_host_files
                .insert(owner, path)
                .is_some()
        {
            debug!(?service, "refreshed tracked guest credential host file");
        }
        Ok(bytes)
    }

    async fn read_vm_file(
        &mut self,
        service: GuestService,
        vm_id: String,
        track_if_found: bool,
    ) -> Result<Option<Vec<u8>>, GuestCredentialsError> {
        let Some(vm_dir) = lookup_vm_data_dir(vm_id.clone()).await? else {
            return Ok(None);
        };
        let path = vm_dir.join(service.vm_config_file_name());
        let bytes = read_file_blocking(path.clone()).await?;
        if bytes.is_some()
            && track_if_found
            && self
                .service_files(service)
                .vm_runtime_files
                .insert(vm_id, path)
                .is_some()
        {
            debug!(?service, "refreshed tracked guest credential VM file");
        }
        Ok(bytes)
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
            {
                files
                    .vm_runtime_files
                    .extend(std::iter::once((vm_id.clone(), vm_path)));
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
            remove_files_blocking(stale).await;
        }
    }

    async fn release_tab_host_file(&mut self, service: GuestService, tab_id: TabId) {
        let canonical = owner_host_file_path(
            &self.root_dir,
            service,
            &CredentialOwner::Tab(tab_id.clone()),
        );
        let paths = {
            let files = self.service_files(service);
            let mut to_remove = Vec::new();
            if let Some(path) = files
                .active_host_files
                .remove(&CredentialOwner::Tab(tab_id.clone()))
            {
                to_remove.push(path);
            }
            if let Some(vm_id) = files.tab_to_vm.remove(&tab_id) {
                let other_tab_for_vm = files.tab_to_vm.values().any(|bound| bound == &vm_id);
                let remove_launch = files
                    .vm_launch_files
                    .get(&vm_id)
                    .is_some_and(|launch| launch == &canonical || !other_tab_for_vm);
                if remove_launch && let Some(launch) = files.vm_launch_files.remove(&vm_id) {
                    to_remove.push(launch);
                }
            }
            if !files.is_referenced_elsewhere(&canonical) {
                to_remove.push(canonical);
            }
            to_remove
        };

        if !paths.is_empty() {
            remove_files_blocking(paths).await;
        }
    }

    async fn revoke_owner(&mut self, service: GuestService, owner: CredentialOwner) {
        match owner {
            CredentialOwner::Tab(tab_id) => {
                self.release_tab_host_file(service, tab_id).await;
            }
            CredentialOwner::Vm(vm_id) => {
                let canonical_host = owner_host_file_path(
                    &self.root_dir,
                    service,
                    &CredentialOwner::Vm(vm_id.clone()),
                );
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
                    if let Some(vm_path) = vm_runtime_path {
                        to_remove.push(vm_path);
                    }
                    if let Some(path) = files.vm_runtime_files.remove(&vm_id) {
                        to_remove.push(path);
                    }
                    if let Some(path) = files.vm_launch_files.remove(&vm_id) {
                        to_remove.push(path);
                    }
                    if let Some(path) = files
                        .active_host_files
                        .remove(&CredentialOwner::Vm(vm_id.clone()))
                    {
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
                remove_files_blocking(paths).await;
            }
            CredentialOwner::ManagerConversation(_) | CredentialOwner::Discovery(_) => {
                let canonical = owner_host_file_path(&self.root_dir, service, &owner);
                let mut paths = vec![canonical];
                if let Some(path) = self.service_files(service).active_host_files.remove(&owner) {
                    paths.push(path);
                }
                remove_files_blocking(paths).await;
            }
        }
    }

    async fn reconcile_tabs(
        &mut self,
        service: GuestService,
        kept_tabs: KeptTabsSnapshotFn,
        live_vm_ids: HashSet<String>,
        revoke_stale_vms: bool,
    ) {
        let kept = kept_tabs();
        let dir = service_dir(&self.root_dir, service);
        let (mut all_removals, stale_vm_ids, kept_filenames) = self
            .service_files(service)
            .prune_for_reconcile(&dir, &kept, &live_vm_ids, revoke_stale_vms);

        if revoke_stale_vms {
            for vm_id in stale_vm_ids {
                if let Ok(Some(vm_dir)) = lookup_vm_data_dir(vm_id).await {
                    all_removals.push(vm_dir.join(service.vm_config_file_name()));
                }
            }
        }
        reconcile_files_blocking(dir, kept_filenames, all_removals).await;
    }

    async fn sweep_stale(&mut self, service: GuestService) {
        let dir = service_dir(&self.root_dir, service);
        let kept_filenames = self.service_files(service).active_runtime_filenames(&dir);
        reconcile_files_blocking(dir, kept_filenames, Vec::new()).await;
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
                fallback_to_host_file,
                reply,
            } => {
                reply.send(
                    self.provision_vm_file(service, vm_id, payload, fallback_to_host_file)
                        .await,
                );
            }
            GuestCredentialsMsg::ReadHostFile {
                service,
                owner,
                track_if_found,
                reply,
            } => {
                reply.send(self.read_host_file(service, owner, track_if_found).await);
            }
            GuestCredentialsMsg::ReadVmFile {
                service,
                vm_id,
                track_if_found,
                reply,
            } => {
                reply.send(self.read_vm_file(service, vm_id, track_if_found).await);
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
                revoke_stale_vms,
                reply,
            } => {
                self.reconcile_tabs(service, kept_tabs, live_vm_ids, revoke_stale_vms)
                    .await;
                reply.send(());
            }
            GuestCredentialsMsg::SweepStale { service, reply } => {
                self.sweep_stale(service).await;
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

async fn lookup_vm_data_dir(vm_id: String) -> Result<Option<PathBuf>, GuestCredentialsError> {
    task::spawn_blocking(move || beamshift_isolated_vm::vm_data_dir(&vm_id))
        .await
        .map_err(|source| GuestCredentialsError::BlockingTask { source })
}

async fn remove_files_blocking(paths: Vec<PathBuf>) {
    if let Err(err) = task::spawn_blocking(move || remove_files(&paths)).await {
        warn!(%err, "guest credential file removal task ended abnormally");
    }
}

async fn reconcile_files_blocking(
    dir: PathBuf,
    kept_filenames: HashSet<OsString>,
    explicit_removals: Vec<PathBuf>,
) {
    if let Err(err) = task::spawn_blocking(move || {
        remove_files(&explicit_removals);
        sweep_untracked_files(&dir, &kept_filenames);
    })
    .await
    {
        warn!(%err, "guest credential sweep task ended abnormally");
    }
}
