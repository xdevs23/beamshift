// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::access::{AccessStore, McpSubjectKind};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::McpTabScope;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{
    LaunchSpec, ScratchSession, TabId, TabMeta, TabOwner, TerminalSize,
};
use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_daemon_protocol::protocol::{DaemonErrorWire, HostFileWire};
use beamshift_harness::HarnessAuthCheckTarget;
use beamshift_server::build_info;
use beamshift_server::component_rollout::VmLaunchDaemonBlock;
use tokio::task;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

const OPEN_TAB_REPLACEMENT_MAX_RETRIES: usize = 5;
const OPEN_TAB_REPLACEMENT_RETRY_DELAY: Duration = Duration::from_millis(100);

use crate::api::ApiError;
use crate::harness_auth::ensure_harness_authenticated_for_api;
use crate::harness_consent_api::ensure_entrypoint_allowed_async;
use crate::harness_policy::InvalidEntrypoint;
use crate::mcp_auth::McpAccessPolicy;
use crate::opening_tabs::OpeningTab;
use crate::routes::ServerContext;

pub async fn ensure_entrypoint_authenticated_for_api(
    context: &ServerContext,
    entrypoint: Option<&str>,
    can_run_host_login: bool,
) -> Result<(), ApiError> {
    if let Some(harness) = context
        .harnesses
        .classify_terminal_entrypoint(entrypoint)
        .map_err(InvalidEntrypoint::into_api_error)?
    {
        ensure_harness_authenticated_for_api(
            &context.harnesses,
            context.manager_vms.toolchain(),
            &harness,
            HarnessAuthCheckTarget::default(),
            can_run_host_login,
        )
        .await?;
    }
    Ok(())
}

pub async fn open_terminal_tab(
    context: Arc<ServerContext>,
    spec: LaunchSpec,
    size: TerminalSize,
    policy: Option<McpAccessPolicy>,
) -> Result<TabMeta, ApiError> {
    complete_detached(async move {
        open_reserved_project_tab(&context, spec, size, policy.as_ref()).await
    })
    .await
}

pub async fn open_reserved_project_tab(
    context: &ServerContext,
    spec: LaunchSpec,
    size: TerminalSize,
    policy: Option<&McpAccessPolicy>,
) -> Result<TabMeta, ApiError> {
    let opening = context.opening_tabs.begin(new_tab_id());
    open_reserved_tab(context, &opening, spec, size, policy).await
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
        let store = Arc::clone(&context.store);
        let session = task::spawn_blocking(move || {
            opening_tabs.create_scratch_dir(&tab_id, || {
                crate::scratch_cleanup::create_unique_scratch_session(&store)
            })
        })
        .await
        .map_err(|_| ApiError::internal("scratch session task failed"))?
        .map_err(|err| match err {
            crate::scratch_cleanup::CreateUniqueScratchError::Store(err) => {
                ApiError::from_store(err)
            }
            crate::scratch_cleanup::CreateUniqueScratchError::Scratch(err) => {
                ApiError::from_scratch(&err)
            }
        })?;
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
    open_reserved_tab(context, opening, spec, size, None).await
}

struct AttachedVmCredentials {
    vm_id: String,
    project_mcp: Option<(ProjectId, String)>,
}

pub(crate) fn tab_change_scope(owner: &TabOwner) -> ChangeScope {
    match owner {
        TabOwner::Project(project_id) if project_id.is_implicit_home() => ChangeScope::HomeTerminal,
        TabOwner::Project(project_id) => ChangeScope::Project(project_id.clone()),
        TabOwner::Scratch(_) => ChangeScope::Scratch,
        TabOwner::HostLogin { .. } => ChangeScope::HostHarnesses,
    }
}

async fn open_reserved_tab(
    context: &ServerContext,
    opening: &OpeningTab,
    spec: LaunchSpec,
    size: TerminalSize,
    policy: Option<&McpAccessPolicy>,
) -> Result<TabMeta, ApiError> {
    if let LaunchSpec::LaunchVm { entrypoint, .. } = &spec {
        ensure_entrypoint_allowed_async(&context.store, &context.harnesses, entrypoint.as_deref())
            .await?;
        ensure_daemon_ready_for_vm_launch(context).await?;
    }
    let tab_id = opening.tab_id().clone();
    let attached = attached_vm_credentials(&spec);
    if matches!(
        &spec,
        LaunchSpec::LaunchVm {
            owner: TabOwner::Project(_),
            ..
        } | LaunchSpec::AttachVm {
            owner: TabOwner::Project(_),
            ..
        }
    ) && let Some(role_id) = policy.and_then(|value| value.role_id)
    {
        persist_tab_mcp_binding(context, &tab_id, role_id, policy.and_then(|v| v.link_id)).await;
    }
    let host_files = provision_tab_host_files(context, &tab_id, &spec, policy).await?;
    match open_tab_across_daemon_rollout(context, &tab_id, spec, size, host_files).await {
        Ok(opened) => {
            if let Some(credentials) = attached {
                bind_attached_vm_credentials(context, &opened.id, credentials, policy).await;
            }
            let scope = tab_change_scope(&opened.owner);
            context
                .bus
                .push(ChangeSignal::scoped(ChangeTopic::Tabs, scope));
            Ok(opened)
        }
        Err(OpenTabAttemptError::VmLaunchBlocked(block)) => {
            release_tab_credentials(context, &tab_id).await;
            Err(vm_launch_daemon_block_error(block))
        }
        Err(OpenTabAttemptError::Daemon(err)) => {
            match &err {
                DaemonClientError::Daemon(DaemonErrorWire::DuplicateTabId { .. }) => {}
                DaemonClientError::Daemon(_) => release_tab_credentials(context, &tab_id).await,
                _ => {
                    close_ambiguously_opened_tab(context, &tab_id).await;
                    release_tab_credentials(context, &tab_id).await;
                }
            }
            Err(ApiError::from_daemon(&err))
        }
    }
}

enum OpenTabAttemptError {
    VmLaunchBlocked(VmLaunchDaemonBlock),
    Daemon(DaemonClientError),
}

async fn ensure_daemon_ready_for_vm_launch(context: &ServerContext) -> Result<(), ApiError> {
    context
        .component_rollouts
        .ensure_daemon_ready_for_vm_launch(&context.daemon, build_info::DAEMON_BUILD_HASH)
        .await
        .map_err(vm_launch_daemon_block_error)
}

fn vm_launch_daemon_block_error(block: VmLaunchDaemonBlock) -> ApiError {
    match block {
        VmLaunchDaemonBlock::Deferred { active_sessions } => {
            let noun = if active_sessions == 1 {
                "open terminal tab or VM"
            } else {
                "open terminal tabs or VMs"
            };
            ApiError::unavailable(
                "daemon_outdated_active_sessions",
                format!(
                    "An outdated terminal daemon is kept alive by {active_sessions} {noun}. Close those tabs or VMs so the daemon can restart before launching a new VM."
                ),
            )
        }
        VmLaunchDaemonBlock::Unsupported => ApiError::unavailable(
            "daemon_outdated_unsupported",
            "The running terminal daemon is outdated and could not be replaced automatically. Restart the terminal daemon before launching a new VM.",
        ),
        VmLaunchDaemonBlock::Retrying => ApiError::unavailable(
            "daemon_rollout_retrying",
            "The terminal daemon update is retrying. Try launching the VM again in a few seconds.",
        ),
        VmLaunchDaemonBlock::Outdated => ApiError::unavailable(
            "daemon_outdated",
            "The terminal daemon update failed. Check server logs or restart the terminal daemon before launching a new VM.",
        ),
        VmLaunchDaemonBlock::DaemonUnavailable => ApiError::unavailable(
            "daemon_unavailable",
            "The terminal daemon is temporarily unreachable. Try again shortly or restart the terminal daemon.",
        ),
    }
}

fn is_daemon_rollout_transient_error(err: &DaemonClientError) -> bool {
    err.is_daemon_absent()
        || matches!(
            err,
            DaemonClientError::Daemon(DaemonErrorWire::ShuttingDown)
                | DaemonClientError::ClosedWithoutReply
                | DaemonClientError::Exchange { .. }
        )
}

async fn open_tab_across_daemon_rollout(
    context: &ServerContext,
    tab_id: &TabId,
    spec: LaunchSpec,
    size: TerminalSize,
    host_files: Vec<HostFileWire>,
) -> Result<TabMeta, OpenTabAttemptError> {
    let mut attempt = 0_usize;
    loop {
        if matches!(spec, LaunchSpec::LaunchVm { .. }) {
            context
                .component_rollouts
                .ensure_daemon_ready_for_vm_launch(&context.daemon, build_info::DAEMON_BUILD_HASH)
                .await
                .map_err(OpenTabAttemptError::VmLaunchBlocked)?;
        }
        let open_guard = context.component_rollouts.acquire_tab_open_guard().await;
        let open_result = context
            .daemon
            .open_tab(tab_id.clone(), spec.clone(), size, host_files.clone())
            .await;
        drop(open_guard);
        match open_result {
            Ok(opened) => return Ok(opened),
            Err(DaemonClientError::Daemon(DaemonErrorWire::DuplicateTabId { .. }))
                if attempt > 0 =>
            {
                if let Ok(Some(existing)) = context.daemon.get_tab(tab_id).await {
                    return Ok(existing);
                }
                return Err(OpenTabAttemptError::Daemon(DaemonClientError::Daemon(
                    DaemonErrorWire::DuplicateTabId {
                        tab_id: tab_id.as_str().to_owned(),
                    },
                )));
            }
            Err(err)
                if attempt < OPEN_TAB_REPLACEMENT_MAX_RETRIES
                    && is_daemon_rollout_transient_error(&err) =>
            {
                attempt += 1;
                debug!(
                    tab = %tab_id,
                    attempt,
                    error = &err as &dyn Error,
                    "retrying terminal tab open across terminal daemon replacement"
                );
                sleep(OPEN_TAB_REPLACEMENT_RETRY_DELAY).await;
                if let Err(ensure_err) = context.daemon.ensure_running().await {
                    debug!(
                        tab = %tab_id,
                        attempt,
                        error = &ensure_err as &dyn Error,
                        "daemon ensure_running failed while retrying terminal tab open"
                    );
                }
            }
            Err(err) => return Err(OpenTabAttemptError::Daemon(err)),
        }
    }
}

async fn persist_tab_mcp_binding(
    context: &ServerContext,
    tab_id: &TabId,
    role_id: beamshift_core::access::RoleId,
    link_id: Option<beamshift_core::access::AccessLinkId>,
) {
    let store = Arc::clone(&context.store);
    let subject_id = tab_id.as_str().to_owned();
    match task::spawn_blocking(move || {
        store.set_mcp_subject_binding(McpSubjectKind::Tab, &subject_id, role_id, link_id)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(tab = %tab_id, role_id = role_id.as_i64(), %err, "failed to persist tab MCP access binding");
        }
        Err(err) => {
            warn!(tab = %tab_id, role_id = role_id.as_i64(), %err, "tab MCP access binding persistence task failed");
        }
    }
}

async fn delete_tab_mcp_binding(context: &ServerContext, tab_id: &TabId) {
    let store = Arc::clone(&context.store);
    let subject_id = tab_id.as_str().to_owned();
    match task::spawn_blocking(move || {
        store.delete_mcp_subject_binding(McpSubjectKind::Tab, &subject_id)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(tab = %tab_id, %err, "failed to delete tab MCP access binding");
        }
        Err(err) => {
            warn!(tab = %tab_id, %err, "tab MCP access binding cleanup task failed");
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
                TabOwner::Scratch(_) | TabOwner::HostLogin { .. } => None,
            };
            Some(AttachedVmCredentials {
                vm_id: vm_id.clone(),
                project_mcp,
            })
        }
        LaunchSpec::LaunchVm { .. }
        | LaunchSpec::LocalShell { .. }
        | LaunchSpec::HostCommand { .. } => None,
    }
}

async fn provision_tab_host_files(
    context: &ServerContext,
    tab_id: &TabId,
    spec: &LaunchSpec,
    policy: Option<&McpAccessPolicy>,
) -> Result<Vec<HostFileWire>, ApiError> {
    let LaunchSpec::LaunchVm {
        owner,
        entrypoint,
        label,
        ..
    } = spec
    else {
        return Ok(Vec::new());
    };
    let clipboard = context.clipboard.provision_tab(tab_id).await;
    let agentd = match context.agentd.provision_tab(tab_id).await {
        Ok(path) => Some(path),
        Err(err) => {
            error!(
                tab = %tab_id,
                error = &err as &dyn Error,
                "failed to provision agentd credentials for VM"
            );
            release_tab_credentials(context, tab_id).await;
            return Err(ApiError::internal("failed to provision agentd credentials"));
        }
    };
    let mcp = match owner {
        TabOwner::Project(project_id) => {
            let author_label = entrypoint.clone().unwrap_or_else(|| label.clone());
            match context
                .mcp_auth
                .provision_tab(
                    tab_id,
                    project_id,
                    McpTabScope::ManualSession,
                    author_label,
                    policy,
                )
                .await
            {
                Ok(path) => Some(path),
                Err(err) => {
                    error!(
                        tab = %tab_id,
                        error = &err as &dyn Error,
                        "failed to provision MCP credentials for project VM"
                    );
                    release_tab_credentials(context, tab_id).await;
                    return Err(ApiError::internal("failed to provision MCP credentials"));
                }
            }
        }
        TabOwner::Scratch(_) | TabOwner::HostLogin { .. } => None,
    };
    Ok(HostFileWire::from_known_files(clipboard, mcp, agentd))
}

async fn bind_attached_vm_credentials(
    context: &ServerContext,
    tab_id: &TabId,
    credentials: AttachedVmCredentials,
    policy: Option<&McpAccessPolicy>,
) {
    context.clipboard.bind_vm(tab_id, &credentials.vm_id).await;
    context.agentd.bind_vm(tab_id, &credentials.vm_id).await;
    if let Some((project_id, author_label)) = credentials.project_mcp
        && let Err(err) = context
            .mcp_auth
            .attach_vm(
                tab_id,
                &credentials.vm_id,
                &project_id,
                McpTabScope::ManualSession,
                author_label,
                policy,
            )
            .await
    {
        warn!(
            tab = %tab_id,
            error = &err as &dyn Error,
            "failed to attach MCP credentials to reattached project VM"
        );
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

async fn release_tab_credentials(context: &ServerContext, tab_id: &TabId) {
    context.clipboard.release_tab(tab_id).await;
    context.mcp_auth.release_tab(tab_id).await;
    context.agentd.release_tab(tab_id).await;
    delete_tab_mcp_binding(context, tab_id).await;
}

fn new_tab_id() -> TabId {
    TabId::new(Uuid::new_v4().to_string())
}
