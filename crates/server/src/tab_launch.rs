// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_core::terminal::{
    LaunchSpec, ScratchSession, TabId, TabMeta, TabOwner, TerminalSize,
};
use beamshift_daemon::client::DaemonClientError;
use beamshift_daemon::protocol::DaemonErrorWire;
use beamshift_pty::ClipboardLifecycle;
use tokio::task;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::api::ApiError;
use crate::clipboard::ClipboardBroker;
use crate::opening_tabs::OpeningTab;
use crate::routes::ServerContext;
use crate::scratch;

pub async fn open_terminal_tab(
    context: Arc<ServerContext>,
    spec: LaunchSpec,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    complete_detached(async move {
        let opening = context.opening_tabs.begin(new_tab_id());
        open_reserved_tab(&context, &opening, spec, size).await
    })
    .await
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
        entrypoint,
        label,
    };
    open_reserved_tab(context, opening, spec, size).await
}

async fn open_reserved_tab(
    context: &ServerContext,
    opening: &OpeningTab,
    spec: LaunchSpec,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    let tab_id = opening.tab_id().clone();
    let attached_vm_id = match &spec {
        LaunchSpec::AttachVm { vm_id, .. } => Some(vm_id.clone()),
        LaunchSpec::LaunchVm { .. } | LaunchSpec::LocalShell { .. } => None,
    };
    let clipboard_host_file = match &spec {
        LaunchSpec::LaunchVm { .. } => {
            let provisioned_tab = tab_id.clone();
            with_clipboard(&context.clipboard, move |clipboard| {
                clipboard.provision_tab(&provisioned_tab)
            })
            .await?
        }
        LaunchSpec::AttachVm { .. } | LaunchSpec::LocalShell { .. } => None,
    };
    match context
        .daemon
        .open_tab(tab_id.clone(), spec, size, clipboard_host_file)
        .await
    {
        Ok(opened) => {
            if let Some(vm_id) = attached_vm_id {
                let bound_tab = opened.id.clone();
                with_clipboard(&context.clipboard, move |clipboard| {
                    clipboard.bind_vm(&bound_tab, &vm_id);
                })
                .await?;
            }
            Ok(opened)
        }
        Err(err) => {
            match &err {
                DaemonClientError::Daemon(DaemonErrorWire::DuplicateTabId { .. }) => {}
                DaemonClientError::Daemon(_) => release_tab_clipboard(context, tab_id).await?,
                _ => {
                    close_ambiguously_opened_tab(context, &tab_id).await;
                    release_tab_clipboard(context, tab_id).await?;
                }
            }
            Err(ApiError::from_daemon(&err))
        }
    }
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

async fn release_tab_clipboard(context: &ServerContext, tab_id: TabId) -> Result<(), ApiError> {
    with_clipboard(&context.clipboard, move |clipboard| {
        clipboard.release_tab(&tab_id);
    })
    .await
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
