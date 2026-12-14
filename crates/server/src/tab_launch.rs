// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_core::mcp_auth::McpRole;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{
    ClipboardLifecycle, LaunchSpec, ScratchSession, TabId, TabMeta, TabOwner, TerminalSize,
};
use beamshift_daemon_protocol::client::{DaemonClientError, TabHostFiles};
use beamshift_daemon_protocol::protocol::DaemonErrorWire;
use tokio::task;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::api::ApiError;
use crate::clipboard::ClipboardBroker;
use crate::harness_consent_api::ensure_entrypoint_allowed_async;
use crate::mcp_auth::McpTokenBroker;
use crate::opening_tabs::OpeningTab;
use crate::routes::ServerContext;
use crate::scratch;

pub async fn open_terminal_tab(
    context: Arc<ServerContext>,
    spec: LaunchSpec,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    complete_detached(async move { open_reserved_project_tab(&context, spec, size).await }).await
}

pub async fn open_reserved_project_tab(
    context: &ServerContext,
    spec: LaunchSpec,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    let opening = context.opening_tabs.begin(new_tab_id());
    open_reserved_tab(context, &opening, spec, size).await
}

pub async fn launch_scratch_tab(
    context: Arc<ServerContext>,
    entrypoint: Option<String>,
    label: String,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    complete_detached(async move {
        let opening = context.opening_tabs.begin(new_tab_id());
        let opening_tabs = Arc::clone(opening.tabs());
        let tab_id = opening.tab_id().clone();
        let session = task::spawn_blocking(move || {
            opening_tabs.create_scratch_dir(&tab_id, scratch::create_scratch_session)
        })
        .await
        .map_err(|_| ApiError::internal("scratch session task failed"))?
        .map_err(|err| ApiError::from_scratch(&err))?;
        let dir = session.dir.clone();
        let opened =
            open_scratch_launch_tab(&context, &opening, session, entrypoint, label, size).await;
        if opened.is_err()
            && let Err(err) = tokio::fs::remove_dir(&dir).await
        {
            warn!(path = %dir.display(), %err, "failed to remove unused scratch session folder");
        }
        opened
    })
    .await
}

pub async fn complete_detached<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work).await.map_err(|err| {
        error!(%err, "terminal tab task ended abnormally");
        ApiError::internal("terminal tab task failed")
    })?
}

async fn open_scratch_launch_tab(
    context: &ServerContext,
    opening: &OpeningTab,
    session: ScratchSession,
    entrypoint: Option<String>,
    label: String,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    let workdir = session
        .dir
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| ApiError::internal("scratch folder path is not valid UTF-8"))?;
    let spec = LaunchSpec::LaunchVm {
        owner: TabOwner::Scratch(session),
        workdir,
        git_repo_dir: None,
        entrypoint,
        label,
    };
    open_reserved_tab(context, opening, spec, size).await
}

struct AttachedVmCredentials {
    vm_id: String,
    project_mcp: Option<(ProjectId, String)>,
}

async fn open_reserved_tab(
    context: &ServerContext,
    opening: &OpeningTab,
    spec: LaunchSpec,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    if let LaunchSpec::LaunchVm { entrypoint, .. } = &spec {
        ensure_entrypoint_allowed_async(&context.store, entrypoint.as_deref()).await?;
    }
    let tab_id = opening.tab_id().clone();
    let attached = attached_vm_credentials(&spec);
    let host_files = provision_tab_host_files(context, &tab_id, &spec).await?;
    match context
        .daemon
        .open_tab(tab_id.clone(), spec, size, host_files)
        .await
    {
        Ok(opened) => {
            if let Some(credentials) = attached {
                bind_attached_vm_credentials(context, &opened.id, credentials).await?;
            }
            Ok(opened)
        }
        Err(err) => {
            match &err {
                DaemonClientError::Daemon(DaemonErrorWire::DuplicateTabId { .. }) => {}
                DaemonClientError::Daemon(_) => release_tab_credentials(context, tab_id).await?,
                _ => {
                    close_ambiguously_opened_tab(context, &tab_id).await;
                    release_tab_credentials(context, tab_id).await?;
                }
            }
            Err(ApiError::from_daemon(&err))
        }
    }
}

fn attached_vm_credentials(spec: &LaunchSpec) -> Option<AttachedVmCredentials> {
    match spec {
        LaunchSpec::AttachVm {
            owner,
            vm_id,
            label,
        } => {
            let project_mcp = match owner {
                TabOwner::Project(project_id) => Some((project_id.clone(), label.clone())),
                TabOwner::Scratch(_) => None,
            };
            Some(AttachedVmCredentials {
                vm_id: vm_id.clone(),
                project_mcp,
            })
        }
        LaunchSpec::LaunchVm { .. } | LaunchSpec::LocalShell { .. } => None,
    }
}

async fn provision_tab_host_files(
    context: &ServerContext,
    tab_id: &TabId,
    spec: &LaunchSpec,
) -> Result<TabHostFiles, ApiError> {
    let LaunchSpec::LaunchVm {
        owner,
        entrypoint,
        label,
        ..
    } = spec
    else {
        return Ok(TabHostFiles::default());
    };
    let provisioned_tab = tab_id.clone();
    let clipboard = with_clipboard(&context.clipboard, move |clipboard| {
        clipboard.provision_tab(&provisioned_tab)
    })
    .await?;
    let provisioned_tab = tab_id.clone();
    let agentd = match with_agentd(&context.agentd, move |agentd| {
        agentd.provision_tab(&provisioned_tab)
    })
    .await
    {
        Ok(Ok(path)) => Some(path),
        Ok(Err(err)) => {
            error!(
                tab = %tab_id,
                error = &err as &dyn Error,
                "failed to provision agentd credentials for VM"
            );
            release_tab_credentials(context, tab_id.clone()).await?;
            return Err(ApiError::internal("failed to provision agentd credentials"));
        }
        Err(err) => {
            release_tab_credentials(context, tab_id.clone()).await?;
            return Err(err);
        }
    };
    let mcp = match owner {
        TabOwner::Project(project_id) => {
            let provisioned_tab = tab_id.clone();
            let provisioned_project = project_id.clone();
            let author_label = entrypoint.clone().unwrap_or_else(|| label.clone());
            match with_mcp_auth(&context.mcp_auth, move |mcp_auth| {
                mcp_auth.provision_tab(
                    &provisioned_tab,
                    &provisioned_project,
                    McpRole::ManualSession,
                    author_label,
                )
            })
            .await
            {
                Ok(Ok(path)) => Some(path),
                Ok(Err(err)) => {
                    error!(
                        tab = %tab_id,
                        error = &err as &dyn Error,
                        "failed to provision MCP credentials for project VM"
                    );
                    release_tab_credentials(context, tab_id.clone()).await?;
                    return Err(ApiError::internal("failed to provision MCP credentials"));
                }
                Err(err) => {
                    release_tab_credentials(context, tab_id.clone()).await?;
                    return Err(err);
                }
            }
        }
        TabOwner::Scratch(_) => None,
    };
    Ok(TabHostFiles {
        clipboard,
        mcp,
        agentd,
    })
}

async fn bind_attached_vm_credentials(
    context: &ServerContext,
    tab_id: &TabId,
    credentials: AttachedVmCredentials,
) -> Result<(), ApiError> {
    let bound_tab = tab_id.clone();
    let vm_id = credentials.vm_id.clone();
    with_clipboard(&context.clipboard, move |clipboard| {
        clipboard.bind_vm(&bound_tab, &vm_id);
    })
    .await?;
    let bound_tab = tab_id.clone();
    let agentd_vm_id = credentials.vm_id.clone();
    with_agentd(&context.agentd, move |agentd| {
        agentd.bind_vm(&bound_tab, &agentd_vm_id);
    })
    .await?;
    if let Some((project_id, author_label)) = credentials.project_mcp {
        let bound_tab = tab_id.clone();
        let vm_id = credentials.vm_id;
        let outcome = with_mcp_auth(&context.mcp_auth, move |mcp_auth| {
            mcp_auth.attach_vm(
                &bound_tab,
                &vm_id,
                &project_id,
                McpRole::ManualSession,
                author_label,
            )
        })
        .await?;
        if let Err(err) = outcome {
            warn!(
                tab = %tab_id,
                error = &err as &dyn Error,
                "failed to attach MCP credentials to reattached project VM"
            );
        }
    }
    Ok(())
}

async fn close_ambiguously_opened_tab(context: &ServerContext, tab_id: &TabId) {
    match context.daemon.close_tab(tab_id).await {
        Ok(true) => {
            info!(tab = %tab_id, "closed a terminal tab the daemon opened without confirming");
        }
        Ok(false) => {}
        Err(err) => warn!(
            tab = %tab_id,
            error = &err as &dyn Error,
            "failed to close a terminal tab the daemon may have opened"
        ),
    }
}

async fn release_tab_credentials(context: &ServerContext, tab_id: TabId) -> Result<(), ApiError> {
    let clipboard = Arc::clone(&context.clipboard);
    let mcp_auth = Arc::clone(&context.mcp_auth);
    let agentd = Arc::clone(&context.agentd);
    task::spawn_blocking(move || {
        clipboard.release_tab(&tab_id);
        mcp_auth.release_tab(&tab_id);
        agentd.release_tab(&tab_id);
    })
    .await
    .map_err(|_| ApiError::internal("tab credential cleanup task failed"))
}

fn new_tab_id() -> TabId {
    TabId::new(Uuid::new_v4().to_string())
}

async fn with_clipboard<T: Send + 'static>(
    clipboard: &Arc<ClipboardBroker>,
    work: impl FnOnce(&ClipboardBroker) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let clipboard = Arc::clone(clipboard);
    task::spawn_blocking(move || work(&clipboard))
        .await
        .map_err(|_| ApiError::internal("clipboard credential task failed"))
}

async fn with_mcp_auth<T: Send + 'static>(
    mcp_auth: &Arc<McpTokenBroker>,
    work: impl FnOnce(&McpTokenBroker) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let mcp_auth = Arc::clone(mcp_auth);
    task::spawn_blocking(move || work(&mcp_auth))
        .await
        .map_err(|_| ApiError::internal("MCP credential task failed"))
}

async fn with_agentd<T: Send + 'static>(
    agentd: &Arc<AgentdBroker>,
    work: impl FnOnce(&AgentdBroker) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let agentd = Arc::clone(agentd);
    task::spawn_blocking(move || work(&agentd))
        .await
        .map_err(|_| ApiError::internal("agentd credential task failed"))
}
