// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;

use beamshift_core::host_command::HostCommandId;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{TabId, TerminalBackend, TerminalSize};
use beamshift_daemon_protocol::protocol::{
    DaemonCapabilities, DaemonErrorWire, HostFileWire, LEGACY_WIRE_COMPAT_VERSION, LaunchSpecWire,
    RpcRequest, RpcResponse, TabMetaWire, VmToolchainWire, resolve_open_tab_host_files,
};
use beamshift_isolated_vm::VmHostFile;
use beamshift_pty::PtyError;
use tokio::task;
use tracing::warn;

use crate::context::DaemonContext;
use crate::error::pty_error_to_wire;

pub struct RpcOutcome {
    pub response: RpcResponse,
    pub trigger_stop: bool,
}

impl RpcOutcome {
    const fn reply(response: RpcResponse) -> Self {
        Self {
            response,
            trigger_stop: false,
        }
    }
}

pub async fn answer(context: &DaemonContext, request: RpcRequest) -> RpcOutcome {
    let pty = &context.pty;
    match request {
        RpcRequest::Ping => RpcOutcome::reply(RpcResponse::Pong {
            protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
            daemon_pid: process::id(),
            capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
            build_hash: Some(crate::DAEMON_BUILD_HASH.to_owned()),
        }),
        RpcRequest::ListTabs { project_id } => RpcOutcome::reply(respond(
            pty.list_tabs(project_id.map(ProjectId::new).as_ref()),
            |tabs| RpcResponse::Tabs(tabs.into_iter().map(TabMetaWire::from).collect()),
        )),
        RpcRequest::GetTab { tab_id } => {
            RpcOutcome::reply(respond(pty.get_tab(&TabId::new(tab_id)), |tab| {
                RpcResponse::Tab(tab.map(TabMetaWire::from))
            }))
        }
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
        } => RpcOutcome::reply(
            open_tab(
                context,
                OpenTabParams {
                    tab_id,
                    spec: *spec,
                    cols,
                    rows,
                    host_files,
                    clipboard_host_file,
                    mcp_host_file,
                    agentd_host_file,
                    toolchain: *toolchain,
                },
            )
            .await,
        ),
        RpcRequest::CloseTab { tab_id } => RpcOutcome::reply(respond(
            pty.close_tab(&TabId::new(tab_id)),
            RpcResponse::Closed,
        )),
        RpcRequest::WriteInput { tab_id, bytes } => {
            RpcOutcome::reply(respond(pty.write_input(&TabId::new(tab_id), &bytes), unit))
        }
        RpcRequest::Resize { tab_id, cols, rows } => match TerminalSize::new(cols, rows) {
            Some(size) => RpcOutcome::reply(respond(pty.resize(&TabId::new(tab_id), size), unit)),
            None => RpcOutcome::reply(RpcResponse::Failed(DaemonErrorWire::InvalidTerminalSize {
                cols,
                rows,
            })),
        },
        RpcRequest::Scroll {
            tab_id,
            delta_lines,
        } => RpcOutcome::reply(respond(pty.scroll(&TabId::new(tab_id), delta_lines), unit)),
        RpcRequest::StopVm { vm_id, manager_bin } => {
            let pty = Arc::clone(pty);
            RpcOutcome::reply(
                respond_blocking(
                    move || pty.stop_vm_with_manager(&vm_id, manager_bin.as_deref()),
                    unit,
                )
                .await,
            )
        }
        RpcRequest::SendClipboardRequest {
            tab_id,
            request_id,
            op,
        } => RpcOutcome::reply(respond(
            pty.send_clipboard_request(&TabId::new(tab_id), request_id, op),
            RpcResponse::Delivered,
        )),
        RpcRequest::ResolveHostCommand { id, decision } => {
            RpcOutcome::reply(RpcResponse::Resolved(
                HostCommandId::new(&id)
                    .is_ok_and(|id| context.hostdo.resolve(&id, decision.into())),
            ))
        }
        RpcRequest::StopIfIdle => stop_if_idle(pty),
        RpcRequest::Unknown { variant } => {
            RpcOutcome::reply(RpcResponse::Failed(DaemonErrorWire::Unsupported {
                operation: variant,
            }))
        }
    }
}

struct OpenTabParams {
    tab_id: String,
    spec: LaunchSpecWire,
    cols: u16,
    rows: u16,
    host_files: Vec<HostFileWire>,
    clipboard_host_file: Option<PathBuf>,
    mcp_host_file: Option<PathBuf>,
    agentd_host_file: Option<PathBuf>,
    toolchain: VmToolchainWire,
}

async fn open_tab(context: &DaemonContext, params: OpenTabParams) -> RpcResponse {
    let Some(size) = TerminalSize::new(params.cols, params.rows) else {
        return RpcResponse::Failed(DaemonErrorWire::InvalidTerminalSize {
            cols: params.cols,
            rows: params.rows,
        });
    };
    let toolchain = context.vm_toolchain(params.toolchain);
    let vm_host_files: Vec<VmHostFile> = resolve_open_tab_host_files(
        params.host_files,
        params.clipboard_host_file,
        params.mcp_host_file,
        params.agentd_host_file,
    )
    .into_iter()
    .map(|file| VmHostFile {
        env_var: file.env_var,
        path: file.path,
    })
    .collect();
    let pty = Arc::clone(&context.pty);
    respond_blocking(
        move || {
            pty.open_tab_with_host_files(
                TabId::new(params.tab_id),
                params.spec.into(),
                size,
                &vm_host_files,
                &toolchain,
            )
        },
        |meta| RpcResponse::OpenedTab(meta.into()),
    )
    .await
}

fn stop_if_idle(pty: &beamshift_pty::PtyRuntime) -> RpcOutcome {
    match pty.try_begin_idle_shutdown() {
        Ok(()) => RpcOutcome {
            response: RpcResponse::StopIfIdle {
                stopped: true,
                active_sessions: 0,
            },
            trigger_stop: true,
        },
        Err(active_sessions) => RpcOutcome::reply(RpcResponse::StopIfIdle {
            stopped: false,
            active_sessions,
        }),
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use beamshift_core::project::ProjectId;
    use beamshift_core::terminal::{LaunchSpec, TabId, TabState, TerminalBackend};
    use beamshift_daemon_protocol::protocol::{RpcRequest, RpcResponse, VmToolchainWire};
    use tokio::time::sleep;

    use super::answer;
    use crate::context::DaemonContext;

    #[tokio::test]
    async fn stop_if_idle_triggers_stop_when_no_live_sessions_exist() {
        let context = DaemonContext::new(PathBuf::from("/tmp/beamshift-rpc-test-hostdo.sock"));
        let outcome = answer(&context, RpcRequest::StopIfIdle).await;
        assert!(outcome.trigger_stop);
        assert_eq!(
            outcome.response,
            RpcResponse::StopIfIdle {
                stopped: true,
                active_sessions: 0,
            }
        );
    }

    #[tokio::test]
    async fn stop_if_idle_refuses_live_and_exited_unreleased_tabs_until_closed()
    -> Result<(), Box<dyn Error>> {
        let context = DaemonContext::new(PathBuf::from("/tmp/beamshift-rpc-test-hostdo2.sock"));
        let tab_id = TabId::new("rpc-idle-tab");
        let project_path = std::env::temp_dir().to_string_lossy().into_owned();
        let opened = answer(
            &context,
            RpcRequest::OpenTab {
                tab_id: tab_id.as_str().to_owned(),
                spec: Box::new(
                    LaunchSpec::LocalShell {
                        project_id: ProjectId::new("proj-rpc"),
                        project_path,
                        label: String::from("shell"),
                    }
                    .into(),
                ),
                cols: 80,
                rows: 24,
                host_files: Vec::new(),
                clipboard_host_file: None,
                mcp_host_file: None,
                agentd_host_file: None,
                toolchain: Box::new(VmToolchainWire {
                    agentic_vm_flake: None,
                    vm_flake_attr: None,
                    launcher_bin: None,
                    attach_bin: None,
                    manager_bin: None,
                    nix_bin: PathBuf::from("nix"),
                }),
            },
        )
        .await;
        assert!(matches!(opened.response, RpcResponse::OpenedTab(_)));

        let while_live = answer(&context, RpcRequest::StopIfIdle).await;
        assert!(!while_live.trigger_stop);
        assert_eq!(
            while_live.response,
            RpcResponse::StopIfIdle {
                stopped: false,
                active_sessions: 1,
            }
        );

        let write_outcome = answer(
            &context,
            RpcRequest::WriteInput {
                tab_id: tab_id.as_str().to_owned(),
                bytes: b"exit\n".to_vec(),
            },
        )
        .await;
        assert_eq!(write_outcome.response, RpcResponse::Unit);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let meta = context.pty.get_tab(&tab_id)?.ok_or("tab vanished")?;
            if matches!(meta.state, TabState::Exited { .. }) {
                break;
            }
            if Instant::now() >= deadline {
                return Err("shell tab did not exit within timeout".into());
            }
            sleep(Duration::from_millis(25)).await;
        }

        let while_exited_unreleased = answer(&context, RpcRequest::StopIfIdle).await;
        assert!(!while_exited_unreleased.trigger_stop);
        assert_eq!(
            while_exited_unreleased.response,
            RpcResponse::StopIfIdle {
                stopped: false,
                active_sessions: 1,
            }
        );

        let close_outcome = answer(
            &context,
            RpcRequest::CloseTab {
                tab_id: tab_id.as_str().to_owned(),
            },
        )
        .await;
        assert_eq!(close_outcome.response, RpcResponse::Closed(true));

        let after_release = answer(&context, RpcRequest::StopIfIdle).await;
        assert!(after_release.trigger_stop);
        assert_eq!(
            after_release.response,
            RpcResponse::StopIfIdle {
                stopped: true,
                active_sessions: 0,
            }
        );
        Ok(())
    }
}
