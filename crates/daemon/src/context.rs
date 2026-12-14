// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_core::change::ChangeBus;
use beamshift_core::terminal::{ClipboardLifecycle, TabExitHook};
use beamshift_daemon_protocol::protocol::VmToolchainWire;
use beamshift_isolated_vm::VmToolchain;
use beamshift_pty::PtyRuntime;

use crate::events::ServerEventRelay;
use crate::hostdo::HostdoQueue;

pub struct DaemonContext {
    pub pty: Arc<PtyRuntime>,
    pub relay: Arc<ServerEventRelay>,
    pub hostdo: Arc<HostdoQueue>,
    pub approval_socket: PathBuf,
}

impl DaemonContext {
    pub fn new(approval_socket: PathBuf) -> Self {
        let relay = Arc::new(ServerEventRelay::default());
        let bus: Arc<dyn ChangeBus> = relay.clone();
        let clipboard: Arc<dyn ClipboardLifecycle> = relay.clone();
        let exit_hook: Arc<dyn TabExitHook> = relay.clone();
        let pty = Arc::new(PtyRuntime::new(
            with_approval_socket(VmToolchain::with_default_nix(), &approval_socket),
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
        }
    }

    pub fn vm_toolchain(&self, wire: VmToolchainWire) -> VmToolchain {
        with_approval_socket(wire.into(), &self.approval_socket)
    }
}

fn with_approval_socket(toolchain: VmToolchain, approval_socket: &Path) -> VmToolchain {
    VmToolchain {
        approval_socket: Some(approval_socket.to_path_buf()),
        ..toolchain
    }
}
