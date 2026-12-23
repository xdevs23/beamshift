// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::change::ChangeBus;
use beamshift_core::terminal::{ClipboardLifecycle, TabExitHook};
use beamshift_daemon_protocol::protocol::VmToolchainWire;
use beamshift_isolated_vm::VmToolchain;
use beamshift_pty::PtyRuntime;
use tokio_util::sync::CancellationToken;

use crate::events::ServerEventRelay;
use crate::hostdo::HostdoQueue;

pub struct DaemonContext {
    pub pty: Arc<PtyRuntime>,
    pub relay: Arc<ServerEventRelay>,
    pub hostdo: Arc<HostdoQueue>,
    pub approval_socket: PathBuf,
    pub stop_signal: CancellationToken,
}

impl DaemonContext {
    pub fn new(approval_socket: PathBuf) -> Self {
        let relay = Arc::new(ServerEventRelay::default());
        let bus: Arc<dyn ChangeBus> = relay.clone();
        let clipboard: Arc<dyn ClipboardLifecycle> = relay.clone();
        let exit_hook: Arc<dyn TabExitHook> = relay.clone();
        let default_toolchain = VmToolchain {
            approval_socket: Some(approval_socket.clone()),
            ..VmToolchain::with_default_nix()
        };
        let pty = Arc::new(PtyRuntime::new(
            default_toolchain,
            bus,
            Some(clipboard),
            exit_hook,
        ));
        let hostdo = Arc::new(HostdoQueue::new(Arc::clone(&relay)));
        Self {
            pty,
            relay,
            hostdo,
            approval_socket,
            stop_signal: CancellationToken::new(),
        }
    }

    pub fn vm_toolchain(&self, wire: VmToolchainWire) -> VmToolchain {
        VmToolchain {
            agentic_vm_flake: wire.agentic_vm_flake,
            vm_flake_attr: wire.vm_flake_attr,
            launcher_bin: wire.launcher_bin,
            attach_bin: wire.attach_bin,
            manager_bin: wire.manager_bin,
            nix_bin: wire.nix_bin,
            approval_socket: Some(self.approval_socket.clone()),
        }
    }
}
