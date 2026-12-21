// SPDX-License-Identifier: AGPL-3.0-only

mod actor;
mod files;

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::hint::black_box;
use std::io;
use std::path::PathBuf;

use beamshift_actor::{ActorError, ActorHandle, ActorRunner, spawn_actor};
use beamshift_core::ledger::ConversationId;
use beamshift_core::terminal::TabId;
use beamshift_guest_wire::{
    AGENTD_CONFIG_FILE_NAME, CLIPBOARD_CONFIG_FILE_NAME, MCP_CONFIG_FILE_NAME,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tracing::{error, warn};
use uuid::Uuid;

use actor::{GuestCredentialsActor, GuestCredentialsMsg};
use files::init_credential_dirs;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GuestService {
    Clipboard,
    Mcp,
    Agentd,
}

impl GuestService {
    pub const ALL: [Self; 3] = [Self::Clipboard, Self::Mcp, Self::Agentd];

    #[must_use]
    pub const fn dir_name(self) -> &'static str {
        match self {
            Self::Clipboard => "clipboard",
            Self::Mcp => "mcp",
            Self::Agentd => "agentd",
        }
    }

    #[must_use]
    pub const fn legacy_dir_name(self) -> &'static str {
        match self {
            Self::Clipboard => "clipboard-runtime",
            Self::Mcp => "mcp-runtime",
            Self::Agentd => "agentd-runtime",
        }
    }

    #[must_use]
    pub const fn vm_config_file_name(self) -> &'static str {
        match self {
            Self::Clipboard => CLIPBOARD_CONFIG_FILE_NAME,
            Self::Mcp => MCP_CONFIG_FILE_NAME,
            Self::Agentd => AGENTD_CONFIG_FILE_NAME,
        }
    }

    #[must_use]
    pub const fn fallback_to_host_file(self) -> bool {
        matches!(self, Self::Agentd)
    }

    #[must_use]
    pub const fn revoke_stale_vms(self) -> bool {
        matches!(self, Self::Agentd)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepScope {
    TabsAndVms,
    ManagerOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvisionedFile {
    pub path: PathBuf,
    pub write_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    pub bytes: Vec<u8>,
    pub write_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CredentialOwner {
    Tab(TabId),
    Vm(String),
    ManagerConversation(ConversationId),
    Discovery(Uuid),
}

#[derive(Debug)]
pub enum GuestCredentialsError {
    CreateDir { path: PathBuf, source: io::Error },
    WriteFile { path: PathBuf, source: io::Error },
    ReadFile { path: PathBuf, source: io::Error },
    VmRuntimeDirMissing { vm_id: String },
    BlockingTask { source: task::JoinError },
    ActorUnavailable(ActorError),
}

impl fmt::Display for GuestCredentialsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create guest credential directory {}",
                    path.display()
                )
            }
            Self::WriteFile { path, .. } => {
                write!(
                    formatter,
                    "failed to write guest credential file {}",
                    path.display()
                )
            }
            Self::ReadFile { path, .. } => {
                write!(
                    formatter,
                    "failed to read guest credential file {}",
                    path.display()
                )
            }
            Self::VmRuntimeDirMissing { vm_id } => {
                write!(formatter, "VM runtime directory unavailable for {vm_id}")
            }
            Self::BlockingTask { .. } => {
                formatter.write_str("guest credential I/O task terminated abnormally")
            }
            Self::ActorUnavailable(err) => {
                write!(formatter, "guest credential actor unavailable: {err}")
            }
        }
    }
}

impl Error for GuestCredentialsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateDir { source, .. }
            | Self::WriteFile { source, .. }
            | Self::ReadFile { source, .. } => Some(source),
            Self::BlockingTask { source } => Some(source),
            Self::ActorUnavailable(source) => Some(source),
            Self::VmRuntimeDirMissing { .. } => None,
        }
    }
}

pub struct GuestCredentials {
    handle: GuestCredentialsHandle,
    runner: AsyncMutex<Option<ActorRunner>>,
}

impl GuestCredentials {
    pub async fn start(root_dir: PathBuf) -> Result<Self, GuestCredentialsError> {
        let (handle, runner) = GuestCredentialsHandle::spawn(root_dir).await?;
        Ok(Self {
            handle,
            runner: AsyncMutex::new(Some(runner)),
        })
    }

    #[must_use]
    pub fn handle(&self) -> GuestCredentialsHandle {
        self.handle.clone()
    }

    pub async fn shutdown(&self) {
        let runner = self.runner.lock().await.take();
        if let Some(runner) = runner
            && let Err(err) = runner.stop().await
        {
            error!(%err, "guest credentials actor stopped abnormally");
        }
    }
}

#[derive(Clone, Debug)]
pub struct GuestCredentialsHandle {
    handle: ActorHandle<GuestCredentialsMsg>,
}

impl GuestCredentialsHandle {
    pub async fn spawn(root_dir: PathBuf) -> Result<(Self, ActorRunner), GuestCredentialsError> {
        let init_dir = root_dir.clone();
        task::spawn_blocking(move || init_credential_dirs(&init_dir))
            .await
            .map_err(|source| GuestCredentialsError::BlockingTask { source })??;
        let (handle, runner) = spawn_actor(GuestCredentialsActor::new(root_dir));
        Ok((Self { handle }, runner))
    }

    pub async fn provision_host_file(
        &self,
        service: GuestService,
        owner: CredentialOwner,
        payload: Vec<u8>,
    ) -> Result<ProvisionedFile, GuestCredentialsError> {
        self.handle
            .ask(|reply| GuestCredentialsMsg::ProvisionHostFile {
                service,
                owner,
                payload,
                reply,
            })
            .await
            .map_err(GuestCredentialsError::ActorUnavailable)?
    }

    pub async fn provision_vm_file(
        &self,
        service: GuestService,
        vm_id: String,
        payload: Vec<u8>,
    ) -> Result<ProvisionedFile, GuestCredentialsError> {
        self.handle
            .ask(|reply| GuestCredentialsMsg::ProvisionVmFile {
                service,
                vm_id,
                payload,
                reply,
            })
            .await
            .map_err(GuestCredentialsError::ActorUnavailable)?
    }

    pub async fn read_host_file(
        &self,
        service: GuestService,
        owner: CredentialOwner,
    ) -> Result<Option<LoadedFile>, GuestCredentialsError> {
        self.handle
            .ask(|reply| GuestCredentialsMsg::ReadHostFile {
                service,
                owner,
                reply,
            })
            .await
            .map_err(GuestCredentialsError::ActorUnavailable)?
    }

    pub async fn read_vm_file(
        &self,
        service: GuestService,
        vm_id: String,
    ) -> Result<Option<LoadedFile>, GuestCredentialsError> {
        self.handle
            .ask(|reply| GuestCredentialsMsg::ReadVmFile {
                service,
                vm_id,
                reply,
            })
            .await
            .map_err(GuestCredentialsError::ActorUnavailable)?
    }

    pub async fn bind_vm(&self, service: GuestService, tab_id: TabId, vm_id: String) {
        if let Err(err) = self
            .handle
            .ask(|reply| GuestCredentialsMsg::BindVm {
                service,
                tab_id,
                vm_id,
                reply,
            })
            .await
        {
            warn!(?service, %err, "guest credential actor stopped before bind_vm");
        }
    }

    pub async fn release_tab_host_file(&self, service: GuestService, tab_id: TabId) {
        if let Err(err) = self
            .handle
            .ask(|reply| GuestCredentialsMsg::ReleaseTabHostFile {
                service,
                tab_id,
                reply,
            })
            .await
        {
            warn!(?service, %err, "guest credential actor stopped before release_tab_host_file");
        }
    }

    pub async fn revoke_owner(&self, service: GuestService, owner: CredentialOwner) {
        if let Err(err) = self
            .handle
            .ask(|reply| GuestCredentialsMsg::RevokeOwner {
                service,
                owner,
                reply,
            })
            .await
        {
            warn!(?service, %err, "guest credential actor stopped before revoke_owner");
        }
    }

    pub async fn reconcile_tabs(
        &self,
        service: GuestService,
        kept_tabs: impl FnOnce() -> HashSet<TabId> + Send + 'static,
        live_vm_ids: HashSet<String>,
    ) {
        if let Err(err) = self
            .handle
            .ask(|reply| GuestCredentialsMsg::ReconcileTabs {
                service,
                kept_tabs: Box::new(kept_tabs),
                live_vm_ids,
                reply,
            })
            .await
        {
            warn!(?service, %err, "guest credential actor stopped before reconcile_tabs");
        }
    }

    pub async fn sweep_stale(&self, service: GuestService, scope: SweepScope) {
        if let Err(err) = self
            .handle
            .ask(|reply| GuestCredentialsMsg::SweepStale {
                service,
                scope,
                reply,
            })
            .await
        {
            warn!(?service, %err, "guest credential actor stopped before sweep_stale");
        }
    }
}

#[must_use]
pub fn tokens_equal(left: &str, right: &str) -> bool {
    let left_bytes = left.as_bytes();
    let right_bytes = right.as_bytes();
    if left_bytes.len() != right_bytes.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left_bytes.iter().zip(right_bytes.iter()) {
        diff |= black_box(a ^ b);
    }
    black_box(diff) == 0
}

#[cfg(test)]
mod tests;
