// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::process;
use std::sync::Arc;

use beamshift_core::host_command::HostCommandId;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{TabId, TerminalBackend, TerminalSize};
use beamshift_daemon_protocol::protocol::{
    DaemonCapabilities, DaemonErrorWire, LEGACY_WIRE_COMPAT_VERSION, RpcRequest, RpcResponse,
    TabMetaWire, resolve_open_tab_host_files,
};
use beamshift_isolated_vm::VmHostFile;
use beamshift_pty::PtyError;
use tokio::task;
use tracing::warn;

use crate::context::DaemonContext;
use crate::error::pty_error_to_wire;

pub async fn answer(context: &DaemonContext, request: RpcRequest) -> RpcResponse {
    let pty = &context.pty;
    match request {
        RpcRequest::Ping => RpcResponse::Pong {
            protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
            daemon_pid: process::id(),
            capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
            build_hash: Some(crate::DAEMON_BUILD_HASH.to_owned()),
        },
        RpcRequest::ListTabs { project_id } => respond(
            pty.list_tabs(project_id.map(ProjectId::new).as_ref()),
            |tabs| RpcResponse::Tabs(tabs.into_iter().map(TabMetaWire::from).collect()),
        ),
        RpcRequest::GetTab { tab_id } => respond(pty.get_tab(&TabId::new(tab_id)), |tab| {
            RpcResponse::Tab(tab.map(TabMetaWire::from))
        }),
        RpcRequest::OpenTab {
            tab_id,
            spec,
            cols,
            rows,
            host_files,
            clipboard_host_file,
            mcp_host_file,
            agentd_host_file,
            toolchain,
        } => {
            let Some(size) = TerminalSize::new(cols, rows) else {
                return RpcResponse::Failed(DaemonErrorWire::InvalidTerminalSize { cols, rows });
            };
            let toolchain = context.vm_toolchain(*toolchain);
            let vm_host_files: Vec<VmHostFile> = resolve_open_tab_host_files(
                host_files,
                clipboard_host_file,
                mcp_host_file,
                agentd_host_file,
            )
            .into_iter()
            .map(|file| VmHostFile {
                env_var: file.env_var,
                path: file.path,
            })
            .collect();
            let pty = Arc::clone(pty);
            respond_blocking(
                move || {
                    pty.open_tab_with_host_files(
                        TabId::new(tab_id),
                        (*spec).into(),
                        size,
                        &vm_host_files,
                        &toolchain,
                    )
                },
                |meta| RpcResponse::OpenedTab(meta.into()),
            )
            .await
        }
        RpcRequest::CloseTab { tab_id } => {
            respond(pty.close_tab(&TabId::new(tab_id)), RpcResponse::Closed)
        }
        RpcRequest::WriteInput { tab_id, bytes } => {
            respond(pty.write_input(&TabId::new(tab_id), &bytes), unit)
        }
        RpcRequest::Resize { tab_id, cols, rows } => match TerminalSize::new(cols, rows) {
            Some(size) => respond(pty.resize(&TabId::new(tab_id), size), unit),
            None => RpcResponse::Failed(DaemonErrorWire::InvalidTerminalSize { cols, rows }),
        },
        RpcRequest::Scroll {
            tab_id,
            delta_lines,
        } => respond(pty.scroll(&TabId::new(tab_id), delta_lines), unit),
        RpcRequest::StopVm { vm_id, manager_bin } => {
            let pty = Arc::clone(pty);
            respond_blocking(
                move || pty.stop_vm_with_manager(&vm_id, manager_bin.as_deref()),
                unit,
            )
            .await
        }
        RpcRequest::SendClipboardRequest {
            tab_id,
            request_id,
            op,
        } => respond(
            pty.send_clipboard_request(&TabId::new(tab_id), request_id, op),
            RpcResponse::Delivered,
        ),
        RpcRequest::ResolveHostCommand { id, decision } => RpcResponse::Resolved(
            HostCommandId::new(&id).is_ok_and(|id| context.hostdo.resolve(&id, decision.into())),
        ),
        RpcRequest::Unknown { variant } => {
            RpcResponse::Failed(DaemonErrorWire::Unsupported { operation: variant })
        }
    }
}

fn respond<T>(outcome: Result<T, PtyError>, reply: impl FnOnce(T) -> RpcResponse) -> RpcResponse {
    match outcome {
        Ok(value) => reply(value),
        Err(err) => {
            if !matches!(err, PtyError::TabNotFound { .. }) {
                warn!(error = &err as &dyn Error, "terminal request failed");
            }
            RpcResponse::Failed(pty_error_to_wire(&err))
        }
    }
}

async fn respond_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, PtyError> + Send + 'static,
    reply: impl FnOnce(T) -> RpcResponse,
) -> RpcResponse {
    match task::spawn_blocking(work).await {
        Ok(outcome) => respond(outcome, reply),
        Err(err) => RpcResponse::Failed(DaemonErrorWire::TaskFailed {
            message: err.to_string(),
        }),
    }
}

fn unit((): ()) -> RpcResponse {
    RpcResponse::Unit
}
