// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod error;
mod grid;
mod host_memory;
mod osc52;
mod registry;
mod runtime_tabs;
mod scrollback;

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver, SendError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::term::{ClipboardType, TermMode};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use beamshift_contracts::{ClipboardOp, TermRow, TermServerMessage};
use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{
    LaunchSpec, TabId, TabKind, TabMeta, TabOwner, TabState, TerminalBackend, TerminalSize,
};
use portable_pty::{Child, ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{debug, warn};
use uuid::Uuid;

pub use error::PtyError;
use grid::{GridDimensions, capture_frame};
use host_memory::HostMemoryMonitor;
pub use osc52::ClipboardStoreUpdate;
pub use registry::vm_data_dir;
use runtime_tabs::{OpeningReservation, RuntimeTabs};
use scrollback::{
    PrimaryScrollback, reclaim_scrollback_under_pressure, scroll_within_history,
    unbounded_term_config,
};

// Product decision: coalesce terminal bursts into ~60 Hz viewport diffs.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const BROADCAST_CAPACITY: usize = 64;
// Linux coalesces back-to-back SIGWINCH signals before a guest observes TIOCGWINSZ; hold the
// 1-column narrower size briefly so resize-driven TUIs observe both sizes and repaint cleanly.
const NARROWER_SIZE_HELD: Duration = Duration::from_millis(50);
const BOOT_HANDOFF_POLL_INTERVAL: Duration = Duration::from_millis(500);
// Brief grace window after `<vmDir>/handed-off` appears so launcher.sh sets HANDOFF=1 and
// execs isolated-vm-attach before a detached tab terminates the attach client.
const BOOT_HANDOFF_DETACH_GRACE: Duration = Duration::from_millis(250);

/// Lifecycle hook for per-tab clipboard bridge credentials and VM re-attachment bindings.
pub trait ClipboardLifecycle: Send + Sync {
    /// Writes a protected host credential file for a newly launched VM tab and returns its path.
    fn provision_tab(&self, tab_id: &TabId) -> Option<PathBuf>;
    /// Associates a discovered or attached VM ID with the active tab hosting its terminal.
    fn bind_vm(&self, tab_id: &TabId, vm_id: &str);
    /// Cleans up temporary host launch files when a tab closes.
    fn release_tab(&self, tab_id: &TabId);
}

pub trait TabExitHook: Send + Sync {
    fn tab_exited(&self, meta: &TabMeta);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct VmHostFiles<'a> {
    pub clipboard: Option<&'a Path>,
    pub mcp: Option<&'a Path>,
    pub agentd: Option<&'a Path>,
}

#[derive(Debug, Clone)]
pub struct VmLauncherCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub allow_unfree: bool,
}

#[derive(Debug, Clone, Default)]
pub struct VmToolchain {
    pub agentic_vm_flake: Option<String>,
    pub vm_flake_attr: Option<String>,
    pub launcher_bin: Option<PathBuf>,
    pub attach_bin: Option<PathBuf>,
    pub manager_bin: Option<PathBuf>,
    pub nix_bin: PathBuf,
    pub approval_socket: Option<PathBuf>,
}

impl VmToolchain {
    #[must_use]
    pub fn with_default_nix() -> Self {
        Self {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
            approval_socket: None,
        }
    }

    #[must_use]
    pub fn launcher_command(&self, entrypoint: Option<&str>) -> Option<VmLauncherCommand> {
        if let Some(launcher) = self.launcher_bin.as_ref() {
            let mut args = Vec::new();
            if let Some(ep) = entrypoint {
                args.push(String::from("--entrypoint"));
                args.push(ep.to_owned());
            }
            Some(VmLauncherCommand {
                program: launcher.clone(),
                args,
                allow_unfree: false,
            })
        } else if let Some(flake_ref) = self.agentic_vm_flake.as_deref() {
            let attr = self.vm_flake_attr.as_deref().unwrap_or("multi");
            let mut args = vec![
                String::from("run"),
                String::from("--impure"),
                format!("{flake_ref}#{attr}"),
            ];
            if let Some(ep) = entrypoint {
                args.push(String::from("--"));
                args.push(String::from("--entrypoint"));
                args.push(ep.to_owned());
            }
            Some(VmLauncherCommand {
                program: self.nix_bin.clone(),
                args,
                allow_unfree: true,
            })
        } else {
            None
        }
    }
}

pub struct PtyRuntime {
    toolchain: Mutex<VmToolchain>,
    bus: Arc<dyn ChangeBus>,
    clipboard: Option<Arc<dyn ClipboardLifecycle>>,
    exit_hook: Arc<dyn TabExitHook>,
    tabs: Arc<Mutex<RuntimeTabs>>,
    host_memory: Arc<Mutex<HostMemoryMonitor>>,
}

impl PtyRuntime {
    #[must_use]
    pub fn new(
        toolchain: VmToolchain,
        bus: Arc<dyn ChangeBus>,
        clipboard: Option<Arc<dyn ClipboardLifecycle>>,
        exit_hook: Arc<dyn TabExitHook>,
    ) -> Self {
        Self {
            toolchain: Mutex::new(toolchain),
            bus,
            clipboard,
            exit_hook,
            tabs: Arc::new(Mutex::new(RuntimeTabs::default())),
            host_memory: Arc::new(Mutex::new(HostMemoryMonitor::default())),
        }
    }

    pub fn update_toolchain(&self, toolchain: VmToolchain) {
        *lock_unpoison(&self.toolchain) = toolchain;
    }

    /// Subscribes a WebSocket client to a live terminal tab, returning its current snapshot, the
    /// subsequent row-diff stream and the OSC 52 clipboard text stored after this call.
    ///
    /// # Errors
    /// Returns [`PtyError::TabNotFound`] if the tab does not exist.
    pub fn subscribe(&self, id: &TabId) -> Result<TermSubscription, PtyError> {
        let session = self.get_session(id)?;
        let updates = session.tx.subscribe();
        let clipboard_stores = session.clipboard_stores.subscribe();
        let snapshot = {
            let guard = lock_unpoison(&session.inner);
            let frame = capture_frame(&guard.term);
            frame.into_snapshot(guard.meta.title.clone())
        };
        Ok(TermSubscription {
            snapshot,
            updates,
            clipboard_stores,
        })
    }

    /// Dispatches an on-demand clipboard request to every browser connected to this tab.
    /// Returns the number of connected WebSocket clients notified (`0` when no browser is attached).
    ///
    /// # Errors
    /// Returns [`PtyError::TabNotFound`] if the tab does not exist.
    pub fn send_clipboard_request(
        &self,
        id: &TabId,
        request_id: String,
        op: ClipboardOp,
    ) -> Result<usize, PtyError> {
        let session = self.get_session(id)?;
        if session.tx.receiver_count() == 0 {
            return Ok(0);
        }
        Ok(session
            .tx
            .send(TermServerMessage::ClipboardRequest { request_id, op })
            .unwrap_or(0))
    }

    /// Closes all active tabs cleanly on server shutdown, detaching VMs without stopping them.
    pub fn shutdown_all(&self) {
        let drained = lock_unpoison(&self.tabs).begin_shutdown();
        for (tab_id, session) in drained {
            session.terminate_child();
            if let Some(cb) = self.clipboard.as_ref() {
                cb.release_tab(&tab_id);
            }
        }
    }

    /// # Errors
    /// Returns [`PtyError`] if the command cannot be built or the PTY or child cannot start.
    pub fn open_tab_with_host_files(
        &self,
        tab_id: TabId,
        spec: LaunchSpec,
        size: TerminalSize,
        host_files: VmHostFiles<'_>,
        toolchain: &VmToolchain,
    ) -> Result<TabMeta, PtyError> {
        let reservation = self.reserve_opening(tab_id)?;
        self.open_reserved_tab(reservation, spec, size, host_files, toolchain)
    }

    fn reserve_opening(&self, tab_id: TabId) -> Result<OpeningReservation<'_>, PtyError> {
        let cancelled_tab = tab_id.clone();
        OpeningReservation::reserve(&self.tabs, tab_id).inspect_err(|err| {
            if matches!(err, PtyError::OpenCancelled { .. }) {
                self.release_clipboard(&cancelled_tab);
            }
        })
    }

    fn open_reserved_tab(
        &self,
        reservation: OpeningReservation<'_>,
        spec: LaunchSpec,
        size: TerminalSize,
        host_files: VmHostFiles<'_>,
        toolchain: &VmToolchain,
    ) -> Result<TabMeta, PtyError> {
        let tab_id = reservation.tab_id().clone();
        let created_at = unix_millis_now().inspect_err(|_| self.release_clipboard(&tab_id))?;
        let (command, command_label) =
            self.prepare_clipboard_command(&tab_id, &spec, host_files, toolchain)?;
        let (meta, watch_workdir) = build_initial_meta(spec, tab_id.clone(), created_at);

        let prior_vm_ids = watch_workdir
            .as_deref()
            .map(registry::live_vm_ids_for_project)
            .unwrap_or_default();

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: size.rows(),
                cols: size.cols(),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| {
                self.release_clipboard(&tab_id);
                PtyError::OpenPty {
                    detail: err.to_string(),
                }
            })?;

        let mut child = pair.slave.spawn_command(command).map_err(|err| {
            self.release_clipboard(&tab_id);
            PtyError::SpawnCommand {
                command: command_label,
                detail: err.to_string(),
            }
        })?;
        drop(pair.slave);

        let mut killer = child.clone_killer();
        let (reader, writer_tx) = match open_pty_streams(&tab_id, &*pair.master) {
            Ok(streams) => streams,
            Err(err) => {
                self.abandon_spawned_child(&tab_id, &mut *killer, &mut *child);
                return Err(err);
            }
        };

        let event_queue = Arc::new(Mutex::new(Vec::<TermSideEffect>::new()));
        let event_proxy = TermEventProxy {
            queue: Arc::clone(&event_queue),
        };
        let dims = GridDimensions::from_terminal_size(size);
        let term = Term::new(unbounded_term_config(), &dims, event_proxy);

        let is_launch = watch_workdir.is_some();
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        let clipboard_stores = watch::Sender::new(None);
        let notify = Arc::new(Notify::new());
        let handle = Arc::new(SessionHandle {
            inner: Mutex::new(SessionInner {
                meta: meta.clone(),
                term,
                master: pair.master,
                killer,
                last_size: size,
                last_rows: Vec::new(),
                scrollback: PrimaryScrollback::default(),
                watch_workdir,
                prior_vm_ids,
                boot_phase: if is_launch {
                    BootPhase::Booting
                } else {
                    BootPhase::Attached
                },
                closed: false,
            }),
            writer_tx,
            tx,
            clipboard_stores,
            notify: Arc::clone(&notify),
        });

        if let Err(err) = reservation.commit(&handle) {
            handle.terminate_child();
            if let Err(wait_err) = child.wait() {
                warn!(tab = %tab_id, %wait_err, "failed to reap PTY child of a refused terminal tab");
            }
            self.release_clipboard(&tab_id);
            return Err(err);
        }

        spawn_frame_broadcaster(Arc::clone(&handle), Arc::clone(&notify));
        spawn_reader_thread(ReaderContext {
            tab_id,
            reader,
            child,
            handle,
            event_queue,
            bus: Arc::clone(&self.bus),
            clipboard: self.clipboard.clone(),
            exit_hook: Arc::clone(&self.exit_hook),
            tabs: Arc::clone(&self.tabs),
            host_memory: Arc::clone(&self.host_memory),
        });

        self.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
        Ok(meta)
    }

    /// # Errors
    /// Returns [`PtyError`] if no VM manager is given or it fails to stop the VM.
    pub fn stop_vm_with_manager(
        &self,
        vm_id: &str,
        manager_bin: Option<&Path>,
    ) -> Result<(), PtyError> {
        let Some(manager) = manager_bin else {
            return Err(PtyError::ToolchainNotConfigured {
                tool: "isolated-vm-manager",
            });
        };

        let output = Command::new(manager)
            .args(["stop", vm_id])
            .output()
            .map_err(|err| PtyError::StopVm {
                vm_id: vm_id.to_owned(),
                detail: err.to_string(),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                format!("exited with status {}", output.status)
            } else {
                stderr
            };
            return Err(PtyError::StopVm {
                vm_id: vm_id.to_owned(),
                detail,
            });
        }

        let matching_ids: Vec<TabId> = {
            let tabs = lock_unpoison(&self.tabs);
            tabs.sessions
                .iter()
                .filter_map(|(id, handle)| {
                    let guard = lock_unpoison(&handle.inner);
                    (guard.meta.vm_id.as_deref() == Some(vm_id)).then(|| id.clone())
                })
                .collect()
        };

        for tab_id in matching_ids {
            if let Err(err) = self.close_tab(&tab_id) {
                warn!(
                    tab = %tab_id,
                    vm_id,
                    error = &err as &dyn Error,
                    "failed to close a terminal tab of a stopped VM"
                );
            }
        }
        self.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
        Ok(())
    }

    #[must_use]
    pub fn snapshot_attach_tabs(&self) -> (Vec<TabMeta>, Vec<TabMeta>) {
        let (live_handles, booting_handles): (Vec<Arc<SessionHandle>>, Vec<Arc<SessionHandle>>) = {
            let tabs = lock_unpoison(&self.tabs);
            (
                tabs.sessions.values().cloned().collect(),
                tabs.background_boots.values().cloned().collect(),
            )
        };
        (
            sorted_tab_metas(&live_handles),
            sorted_tab_metas(&booting_handles),
        )
    }

    fn get_session(&self, id: &TabId) -> Result<Arc<SessionHandle>, PtyError> {
        let tabs = lock_unpoison(&self.tabs);
        tabs.sessions
            .get(id)
            .cloned()
            .ok_or_else(|| PtyError::TabNotFound {
                id: id.as_str().to_owned(),
            })
    }

    fn build_command(
        spec: &LaunchSpec,
        host_files: VmHostFiles<'_>,
        toolchain: &VmToolchain,
    ) -> Result<(CommandBuilder, String), PtyError> {
        match spec {
            LaunchSpec::LaunchVm {
                workdir,
                git_repo_dir,
                entrypoint,
                ..
            } => {
                let Some(launcher) = toolchain.launcher_command(entrypoint.as_deref()) else {
                    return Err(PtyError::ToolchainNotConfigured {
                        tool: "agentic-vm flake input",
                    });
                };
                let mut cmd = CommandBuilder::new(&launcher.program);
                if launcher.allow_unfree {
                    cmd.env("NIXPKGS_ALLOW_UNFREE", "1");
                }
                cmd.args(launcher.args);

                cmd.cwd(workdir);
                cmd.env("TERM", "xterm-256color");
                cmd.env("COLORTERM", "truecolor");
                if let Some(file_path) = host_files.clipboard {
                    cmd.env("BEAMSHIFT_CLIPBOARD_HOST_FILE", file_path);
                }
                if let Some(file_path) = host_files.mcp {
                    cmd.env("BEAMSHIFT_MCP_HOST_FILE", file_path);
                }
                if let Some(file_path) = host_files.agentd {
                    cmd.env("BEAMSHIFT_AGENTD_HOST_FILE", file_path);
                }
                if let Some(repo_dir) = git_repo_dir.as_ref() {
                    cmd.env("BEAMSHIFT_GIT_REPO_DIR", repo_dir);
                }
                if let Some(socket_path) = toolchain.approval_socket.as_ref() {
                    cmd.env("ULTRA_VM_APPROVAL_SOCKET", socket_path);
                }
                Ok((cmd, String::from("agentic-vm#multi")))
            }
            LaunchSpec::AttachVm { vm_id, .. } => {
                let Some(attach) = toolchain.attach_bin.as_ref() else {
                    return Err(PtyError::ToolchainNotConfigured {
                        tool: "isolated-vm-attach",
                    });
                };
                let mut cmd = CommandBuilder::new(attach);
                cmd.arg(vm_id);
                cmd.env("TERM", "xterm-256color");
                cmd.env("COLORTERM", "truecolor");
                Ok((cmd, format!("isolated-vm-attach {vm_id}")))
            }
            LaunchSpec::LocalShell { project_path, .. } => {
                let (shell_path, shell_name) = resolve_host_shell();
                let mut cmd = CommandBuilder::new(&shell_path);
                if supports_login_flag(&shell_name) {
                    cmd.arg("-l");
                }
                cmd.cwd(project_path);
                cmd.env("TERM", "xterm-256color");
                cmd.env("COLORTERM", "truecolor");
                Ok((cmd, shell_name))
            }
        }
    }
    fn prepare_clipboard_command(
        &self,
        tab_id: &TabId,
        spec: &LaunchSpec,
        host_files: VmHostFiles<'_>,
        toolchain: &VmToolchain,
    ) -> Result<(CommandBuilder, String), PtyError> {
        if let (LaunchSpec::AttachVm { vm_id, .. }, Some(cb)) = (spec, self.clipboard.as_ref()) {
            cb.bind_vm(tab_id, vm_id);
        }
        match Self::build_command(spec, host_files, toolchain) {
            Ok(built) => Ok(built),
            Err(err) => {
                self.release_clipboard(tab_id);
                Err(err)
            }
        }
    }

    fn release_clipboard(&self, tab_id: &TabId) {
        if let Some(cb) = self.clipboard.as_ref() {
            cb.release_tab(tab_id);
        }
    }

    fn abandon_spawned_child(
        &self,
        tab_id: &TabId,
        killer: &mut dyn ChildKiller,
        child: &mut dyn Child,
    ) {
        if let Err(err) = killer.kill() {
            warn!(tab = %tab_id, %err, "failed to terminate PTY child after stream setup failed");
        }
        if let Err(err) = child.wait() {
            warn!(tab = %tab_id, %err, "failed to reap PTY child after stream setup failed");
        }
        self.release_clipboard(tab_id);
    }
}

impl TerminalBackend for PtyRuntime {
    type Error = PtyError;

    fn is_ready(&self) -> Result<bool, Self::Error> {
        Ok(true)
    }

    fn list_tabs(&self, project_id: Option<&ProjectId>) -> Result<Vec<TabMeta>, Self::Error> {
        let handles: Vec<Arc<SessionHandle>> = lock_unpoison(&self.tabs)
            .sessions
            .values()
            .cloned()
            .collect();
        let mut list = sorted_tab_metas(&handles);
        list.retain(|meta| project_id.is_none_or(|wanted| meta.owner.project_id() == Some(wanted)));
        Ok(list)
    }

    fn get_tab(&self, id: &TabId) -> Result<Option<TabMeta>, Self::Error> {
        let handle = lock_unpoison(&self.tabs).sessions.get(id).cloned();
        Ok(handle.map(|session| lock_unpoison(&session.inner).meta.clone()))
    }

    fn open_tab(&self, spec: LaunchSpec, size: TerminalSize) -> Result<TabMeta, Self::Error> {
        let reservation = self.reserve_opening(TabId::new(Uuid::new_v4().to_string()))?;
        let clipboard_host_file = match (&spec, self.clipboard.as_ref()) {
            (LaunchSpec::LaunchVm { .. }, Some(cb)) => cb.provision_tab(reservation.tab_id()),
            _ => None,
        };
        let toolchain = lock_unpoison(&self.toolchain).clone();
        self.open_reserved_tab(
            reservation,
            spec,
            size,
            VmHostFiles {
                clipboard: clipboard_host_file.as_deref(),
                mcp: None,
                agentd: None,
            },
            &toolchain,
        )
    }

    fn close_tab(&self, id: &TabId) -> Result<bool, Self::Error> {
        let (session, parked) = {
            let mut tabs = lock_unpoison(&self.tabs);
            let Some(session) = tabs.sessions.remove(id) else {
                return Ok(tabs.cancel_opening(id));
            };
            let parked = session.is_launch_still_booting();
            if parked {
                drop(
                    tabs.background_boots
                        .insert(id.clone(), Arc::clone(&session)),
                );
            }
            (session, parked)
        };

        let keep_booting = parked
            && {
                let mut guard = lock_unpoison(&session.inner);
                if refresh_vm_boot_state(&mut guard, id, self.clipboard.as_deref()) {
                    debug!(tab = %id, vm_id = ?guard.meta.vm_id, "VM boot state advanced while closing the tab");
                }
                let still_booting = guard.boot_phase == BootPhase::Booting && !guard.closed;
                if still_booting {
                    guard.boot_phase = BootPhase::DetachedWhileBooting;
                }
                still_booting
            };

        if keep_booting {
            session.notify.notify_one();
            spawn_boot_handoff_watcher(id.clone(), session, self.clipboard.clone());
        } else {
            if parked && !lock_unpoison(&self.tabs).remove_background_boot(id, &session) {
                debug!(tab = %id, "closed tab left background boots before its boot state refreshed");
            }
            session.terminate_child();
            self.release_clipboard(id);
        }

        self.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
        Ok(true)
    }

    fn write_input(&self, id: &TabId, bytes: &[u8]) -> Result<(), Self::Error> {
        let session = self.get_session(id)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let snapped = {
            let mut guard = lock_unpoison(&session.inner);
            let was_scrolled = guard.term.grid().display_offset() != 0;
            if was_scrolled {
                guard.term.scroll_display(Scroll::Bottom);
            }
            was_scrolled
        };
        if snapped {
            session.notify.notify_one();
        }
        session
            .enqueue_write(bytes.to_vec())
            .map_err(|err| PtyError::WriteInput {
                id: id.as_str().to_owned(),
                source: io::Error::new(io::ErrorKind::BrokenPipe, err),
            })
    }

    fn resize(&self, id: &TabId, size: TerminalSize) -> Result<(), Self::Error> {
        let session = self.get_session(id)?;
        let needs_nudge = {
            let mut guard = lock_unpoison(&session.inner);
            if guard.last_size == size {
                let nudged_cols = if size.cols() > 2 {
                    size.cols() - 1
                } else {
                    size.cols().saturating_add(1)
                };
                if let Some(nudged) = TerminalSize::new(nudged_cols, size.rows()) {
                    apply_pty_resize(&mut guard, id, nudged)?;
                    true
                } else {
                    apply_pty_resize(&mut guard, id, size)?;
                    false
                }
            } else {
                guard.last_size = size;
                apply_pty_resize(&mut guard, id, size)?;
                false
            }
        };
        session.notify.notify_one();

        if needs_nudge {
            let session_clone = Arc::clone(&session);
            let tab_id = id.clone();
            let _task = tokio::spawn(async move {
                tokio::time::sleep(NARROWER_SIZE_HELD).await;
                let restored = {
                    let mut guard = lock_unpoison(&session_clone.inner);
                    if !guard.closed && guard.last_size == size {
                        let _res = apply_pty_resize(&mut guard, &tab_id, size);
                        true
                    } else {
                        false
                    }
                };
                if restored {
                    session_clone.notify.notify_one();
                }
            });
        }
        Ok(())
    }

    fn scroll(&self, id: &TabId, delta_lines: i32) -> Result<(), Self::Error> {
        let session = self.get_session(id)?;
        let scrolled = {
            let mut guard = lock_unpoison(&session.inner);
            if guard.term.mode().contains(TermMode::ALT_SCREEN) {
                false
            } else {
                if delta_lines == 0 {
                    guard.term.scroll_display(Scroll::Bottom);
                } else {
                    let scroll = scroll_within_history(guard.term.grid(), delta_lines);
                    guard.term.scroll_display(scroll);
                }
                true
            }
        };
        if scrolled {
            session.notify.notify_one();
        }
        Ok(())
    }

    fn stop_vm(&self, vm_id: &str) -> Result<(), Self::Error> {
        let manager_bin = lock_unpoison(&self.toolchain).manager_bin.clone();
        self.stop_vm_with_manager(vm_id, manager_bin.as_deref())
    }
}

/// A browser's view of one live terminal tab.
pub struct TermSubscription {
    /// The screen at subscription time.
    pub snapshot: TermServerMessage,
    /// Screen changes and other terminal messages after the snapshot.
    pub updates: broadcast::Receiver<TermServerMessage>,
    /// OSC 52 clipboard text stored after the subscription, with any earlier text marked seen.
    pub clipboard_stores: watch::Receiver<Option<ClipboardStoreUpdate>>,
}

struct SessionHandle {
    inner: Mutex<SessionInner>,
    writer_tx: Arc<Mutex<Option<Sender<Vec<u8>>>>>,
    tx: broadcast::Sender<TermServerMessage>,
    clipboard_stores: watch::Sender<Option<ClipboardStoreUpdate>>,
    notify: Arc<Notify>,
}

impl SessionHandle {
    fn is_launch_still_booting(&self) -> bool {
        let guard = lock_unpoison(&self.inner);
        guard.boot_phase == BootPhase::Booting && !guard.closed
    }

    fn terminate_child(&self) {
        let mut guard = lock_unpoison(&self.inner);
        guard.closed = true;
        if let Err(err) = guard.killer.kill() {
            debug!(%err, "child killer returned after exit");
        }
        drop(guard);
        self.close_writer();
        self.notify.notify_one();
    }

    fn enqueue_write(&self, bytes: Vec<u8>) -> Result<(), SendError<Vec<u8>>> {
        match lock_unpoison(&self.writer_tx).as_ref() {
            Some(writer_tx) => writer_tx.send(bytes),
            None => Err(SendError(bytes)),
        }
    }

    fn close_writer(&self) {
        *lock_unpoison(&self.writer_tx) = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootPhase {
    Booting,
    DetachedWhileBooting,
    DetachedHandedOff,
    Attached,
}

impl BootPhase {
    const fn is_detached(self) -> bool {
        matches!(self, Self::DetachedWhileBooting | Self::DetachedHandedOff)
    }
}

struct SessionInner {
    meta: TabMeta,
    term: Term<TermEventProxy>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    last_size: TerminalSize,
    last_rows: Vec<TermRow>,
    scrollback: PrimaryScrollback,
    watch_workdir: Option<String>,
    prior_vm_ids: HashSet<String>,
    boot_phase: BootPhase,
    closed: bool,
}

fn apply_pty_resize(
    guard: &mut SessionInner,
    id: &TabId,
    size: TerminalSize,
) -> Result<(), PtyError> {
    guard
        .master
        .resize(PtySize {
            rows: size.rows(),
            cols: size.cols(),
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| PtyError::Resize {
            id: id.as_str().to_owned(),
            detail: err.to_string(),
        })?;
    guard.term.resize(GridDimensions::from_terminal_size(size));
    guard.scrollback.sync(&guard.term);
    guard.last_rows.clear();
    Ok(())
}

enum TermSideEffect {
    Title(String),
    ResetTitle,
    PtyWrite(String),
    ClipboardStore(String),
}

#[derive(Clone)]
struct TermEventProxy {
    queue: Arc<Mutex<Vec<TermSideEffect>>>,
}

impl EventListener for TermEventProxy {
    fn send_event(&self, event: Event) {
        let effect = match event {
            Event::Title(title) => TermSideEffect::Title(title),
            Event::ResetTitle => TermSideEffect::ResetTitle,
            Event::PtyWrite(text) => TermSideEffect::PtyWrite(text),
            Event::ClipboardStore(ClipboardType::Clipboard | ClipboardType::Selection, text) => {
                TermSideEffect::ClipboardStore(text)
            }
            _ => return,
        };
        lock_unpoison(&self.queue).push(effect);
    }
}

struct ReaderContext {
    tab_id: TabId,
    reader: Box<dyn Read + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    handle: Arc<SessionHandle>,
    event_queue: Arc<Mutex<Vec<TermSideEffect>>>,
    bus: Arc<dyn ChangeBus>,
    clipboard: Option<Arc<dyn ClipboardLifecycle>>,
    exit_hook: Arc<dyn TabExitHook>,
    tabs: Arc<Mutex<RuntimeTabs>>,
    host_memory: Arc<Mutex<HostMemoryMonitor>>,
}

fn refresh_vm_boot_state(
    guard: &mut SessionInner,
    tab_id: &TabId,
    clipboard: Option<&dyn ClipboardLifecycle>,
) -> bool {
    let mut changed = false;
    if guard.meta.vm_id.is_none()
        && let Some(workdir) = guard.watch_workdir.as_deref()
        && let Some(new_vm_id) = registry::live_vm_ids_for_project(workdir)
            .into_iter()
            .find(|candidate| !guard.prior_vm_ids.contains(candidate))
    {
        if let Some(cb) = clipboard {
            cb.bind_vm(tab_id, &new_vm_id);
        }
        guard.meta.vm_id = Some(new_vm_id);
        changed = true;
    }

    if matches!(
        guard.boot_phase,
        BootPhase::Booting | BootPhase::DetachedWhileBooting
    ) && let Some(vm_id) = guard.meta.vm_id.as_deref()
        && registry::is_vm_handed_off(vm_id)
    {
        guard.boot_phase = match guard.boot_phase {
            BootPhase::DetachedWhileBooting => BootPhase::DetachedHandedOff,
            BootPhase::Booting | BootPhase::DetachedHandedOff | BootPhase::Attached => {
                BootPhase::Attached
            }
        };
        if guard.meta.state == TabState::Booting {
            guard.meta.state = TabState::Running;
        }
        changed = true;
    }
    changed
}

fn spawn_boot_handoff_watcher(
    tab_id: TabId,
    session: Arc<SessionHandle>,
    clipboard: Option<Arc<dyn ClipboardLifecycle>>,
) {
    let _task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(BOOT_HANDOFF_POLL_INTERVAL).await;
            let (is_closed, handed_off) = {
                let mut guard = lock_unpoison(&session.inner);
                if guard.closed {
                    (true, false)
                } else {
                    let _changed = refresh_vm_boot_state(&mut guard, &tab_id, clipboard.as_deref());
                    (false, guard.boot_phase == BootPhase::DetachedHandedOff)
                }
            };
            if is_closed {
                break;
            }
            if handed_off {
                tokio::time::sleep(BOOT_HANDOFF_DETACH_GRACE).await;
                session.terminate_child();
                break;
            }
        }
    });
}

fn spawn_frame_broadcaster(handle: Arc<SessionHandle>, notify: Arc<Notify>) {
    let _task = tokio::spawn(async move {
        loop {
            notify.notified().await;
            tokio::time::sleep(FRAME_INTERVAL).await;

            let (message, should_stop) = {
                let mut guard = lock_unpoison(&handle.inner);
                let stop = guard.closed || guard.boot_phase.is_detached();
                let frame = capture_frame(&guard.term);
                let update = frame.diff_update(&guard.last_rows, guard.meta.title.clone());
                guard.last_rows = frame.lines;
                (update, stop)
            };

            let _sent = handle.tx.send(message);
            if should_stop {
                break;
            }
        }
    });
}

fn tab_thread_name(role: &str, tab_id: &TabId) -> String {
    format!("pty-{role}-{}", &tab_id.as_str()[..8])
}

type PtyStreams = (Box<dyn Read + Send>, Arc<Mutex<Option<Sender<Vec<u8>>>>>);

fn open_pty_streams(tab_id: &TabId, master: &dyn MasterPty) -> Result<PtyStreams, PtyError> {
    let reader = master
        .try_clone_reader()
        .map_err(|err| PtyError::CloneReader {
            detail: err.to_string(),
        })?;
    let writer = master.take_writer().map_err(|err| PtyError::TakeWriter {
        detail: err.to_string(),
    })?;
    let (writer_tx, writer_rx) = mpsc::channel::<Vec<u8>>();
    let writer_slot = Arc::new(Mutex::new(Some(writer_tx)));
    spawn_writer_thread(tab_id, writer, writer_rx, Arc::downgrade(&writer_slot))
        .map_err(|source| PtyError::SpawnWriter { source })?;
    Ok((reader, writer_slot))
}

fn spawn_writer_thread(
    tab_id: &TabId,
    mut writer: Box<dyn Write + Send>,
    chunks: Receiver<Vec<u8>>,
    writer_slot: Weak<Mutex<Option<Sender<Vec<u8>>>>>,
) -> io::Result<()> {
    let tab_id = tab_id.clone();
    thread::Builder::new()
        .name(tab_thread_name("write", &tab_id))
        .spawn(move || {
            while let Ok(chunk) = chunks.recv() {
                if let Err(err) = write_queued_chunks(&mut *writer, &chunk, &chunks) {
                    debug!(tab = %tab_id, %err, "PTY writer ended");
                    break;
                }
            }
            if let Some(slot) = writer_slot.upgrade() {
                *lock_unpoison(&slot) = None;
            }
        })
        .map(drop)
}

fn write_queued_chunks(
    writer: &mut dyn Write,
    first: &[u8],
    chunks: &Receiver<Vec<u8>>,
) -> io::Result<()> {
    writer.write_all(first)?;
    while let Ok(chunk) = chunks.try_recv() {
        writer.write_all(&chunk)?;
    }
    writer.flush()
}

#[derive(Default)]
struct AppliedSideEffects {
    title_changed: bool,
    replies: Vec<Vec<u8>>,
}

fn apply_term_side_effects(
    guard: &mut SessionInner,
    ctx: &ReaderContext,
    effects: Vec<TermSideEffect>,
) -> AppliedSideEffects {
    let mut applied = AppliedSideEffects::default();
    for effect in effects {
        match effect {
            TermSideEffect::Title(title) => {
                if guard.meta.title.as_deref() != Some(title.as_str()) {
                    guard.meta.title = Some(title);
                    applied.title_changed = true;
                }
            }
            TermSideEffect::ResetTitle => {
                if guard.meta.title.take().is_some() {
                    applied.title_changed = true;
                }
            }
            TermSideEffect::PtyWrite(reply) => applied.replies.push(reply.into_bytes()),
            TermSideEffect::ClipboardStore(text) => {
                osc52::publish_clipboard_store(&ctx.tab_id, &ctx.handle.clipboard_stores, text);
            }
        }
    }
    applied
}

fn enqueue_terminal_replies(ctx: &ReaderContext, replies: Vec<Vec<u8>>) {
    for reply in replies {
        if let Err(err) = ctx.handle.enqueue_write(reply) {
            debug!(tab = %ctx.tab_id, %err, "terminal reply not sent, PTY writer closed");
        }
    }
}

fn spawn_reader_thread(mut ctx: ReaderContext) {
    let thread_name = tab_thread_name("read", &ctx.tab_id);
    let spawn_result = thread::Builder::new().name(thread_name).spawn(move || {
        let mut processor: Processor<StdSyncHandler> = Processor::new();
        let mut buf = [0_u8; 8192];

        loop {
            match ctx.reader.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => {
                    let (meta_changed, detached, replies, scrollback_growth) = {
                        let mut guard = lock_unpoison(&ctx.handle.inner);
                        let is_detached = guard.boot_phase.is_detached();
                        let (applied, scrollback_growth) = if is_detached {
                            (AppliedSideEffects::default(), None)
                        } else {
                            processor.advance(&mut guard.term, &buf[..count]);
                            let session = &mut *guard;
                            let growth = session.scrollback.record_growth(&session.term);
                            let effects: Vec<TermSideEffect> =
                                lock_unpoison(&ctx.event_queue).drain(..).collect();
                            (apply_term_side_effects(&mut guard, &ctx, effects), growth)
                        };
                        let boot_changed = refresh_vm_boot_state(
                            &mut guard,
                            &ctx.tab_id,
                            ctx.clipboard.as_deref(),
                        );
                        (
                            applied.title_changed || boot_changed,
                            is_detached,
                            applied.replies,
                            scrollback_growth,
                        )
                    };

                    enqueue_terminal_replies(&ctx, replies);
                    if let Some(growth) = scrollback_growth {
                        reclaim_scrollback_under_pressure(&ctx.host_memory, &ctx.tabs, &growth);
                    }

                    if !detached {
                        ctx.handle.notify.notify_one();
                        if meta_changed {
                            ctx.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
                        }
                    }
                }
                Err(err) => {
                    debug!(tab = %ctx.tab_id, %err, "PTY reader ended");
                    break;
                }
            }
        }

        let exit_code = match ctx.child.wait() {
            Ok(status) => i32::try_from(status.exit_code()).unwrap_or(1),
            Err(err) => {
                warn!(tab = %ctx.tab_id, %err, "failed to wait on PTY child");
                1
            }
        };
        ctx.handle.close_writer();

        let was_background =
            lock_unpoison(&ctx.tabs).remove_background_boot(&ctx.tab_id, &ctx.handle);
        let exited_meta = {
            let mut guard = lock_unpoison(&ctx.handle.inner);
            guard.meta.state = TabState::Exited { code: exit_code };
            guard.closed = true;
            guard.meta.clone()
        };
        if was_background {
            if let Some(cb) = ctx.clipboard.as_ref() {
                cb.release_tab(&ctx.tab_id);
            }
        } else {
            ctx.handle.notify.notify_one();
            if let Err(err) = ctx
                .handle
                .tx
                .send(TermServerMessage::Exited { code: exit_code })
            {
                debug!(tab = %ctx.tab_id, %err, "no terminal subscriber received the exit");
            }
            ctx.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
        }
        ctx.exit_hook.tab_exited(&exited_meta);
    });

    if let Err(err) = spawn_result {
        warn!(%err, "failed to spawn PTY reader thread");
    }
}

/// Returns the display name of the local host shell used for regular terminal tabs.
#[must_use]
pub fn host_shell_name() -> String {
    resolve_host_shell().1
}

fn resolve_host_shell() -> (PathBuf, String) {
    let env_shell = env::var_os("SHELL")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file());

    let shell_path = env_shell.unwrap_or_else(|| {
        [
            "/run/current-system/sw/bin/bash",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/sh",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("sh"))
    });

    let shell_name = Path::new(&shell_path).file_name().map_or_else(
        || String::from("sh"),
        |name| name.to_string_lossy().into_owned(),
    );

    (shell_path, shell_name)
}

fn supports_login_flag(shell_name: &str) -> bool {
    matches!(
        shell_name,
        "sh" | "bash" | "zsh" | "fish" | "ksh" | "mksh" | "ash" | "dash" | "nu"
    )
}

fn build_initial_meta(spec: LaunchSpec, id: TabId, created_at: i64) -> (TabMeta, Option<String>) {
    match spec {
        LaunchSpec::LaunchVm {
            owner,
            workdir,
            entrypoint,
            label,
            ..
        } => (
            TabMeta {
                id,
                owner,
                kind: TabKind::Vm,
                label,
                entrypoint,
                vm_id: None,
                workdir: Some(workdir.clone()),
                title: None,
                state: TabState::Booting,
                created_at,
            },
            Some(workdir),
        ),
        LaunchSpec::AttachVm {
            owner,
            vm_id,
            label,
        } => (
            TabMeta {
                id,
                owner,
                kind: TabKind::Vm,
                label,
                entrypoint: None,
                vm_id: Some(vm_id),
                workdir: None,
                title: None,
                state: TabState::Running,
                created_at,
            },
            None,
        ),
        LaunchSpec::LocalShell {
            project_id,
            project_path,
            label,
        } => (
            TabMeta {
                id,
                owner: TabOwner::Project(project_id),
                kind: TabKind::Local,
                label,
                entrypoint: None,
                vm_id: None,
                workdir: Some(project_path),
                title: None,
                state: TabState::Running,
                created_at,
            },
            None,
        ),
    }
}

fn sorted_tab_metas(handles: &[Arc<SessionHandle>]) -> Vec<TabMeta> {
    let mut metas: Vec<TabMeta> = handles
        .iter()
        .map(|handle| lock_unpoison(&handle.inner).meta.clone())
        .collect();
    metas.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    metas
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unix_millis_now() -> Result<i64, PtyError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| PtyError::Clock { source })?
        .as_millis();
    i64::try_from(millis).map_err(|_| PtyError::InvalidTimestamp { raw: millis })
}
