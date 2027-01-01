// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::pipe::{PipeFlags, pipe_with};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::unix::pipe::{Receiver as PipeReceiver, Sender as PipeSender};
use tokio::process::{Child, Command};

use super::cdp::CdpClient;
use super::types::{AbortOnDrop, DraftRenderError, encode_hex};

const LAUNCH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const MIN_CHILD_CDP_FD: RawFd = 5;

#[must_use]
pub fn resolve_chromium_binary(override_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = override_bin {
        return Some(path.to_path_buf());
    }
    for env_key in ["BEAMSHIFT_CHROMIUM_BIN", "BEAMSHIFT_VH_CHROMIUM"] {
        if let Some(value) = env::var_os(env_key)
            && !value.is_empty()
        {
            return Some(PathBuf::from(value));
        }
    }
    if let Some(baked) = beamshift_server::baked_paths::baked_chromium_bin() {
        return Some(baked.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for name in ["chromium", "chromium-browser", "google-chrome"] {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111) != 0
}

fn should_use_no_sandbox() -> bool {
    env::var_os("BEAMSHIFT_CHROMIUM_NO_SANDBOX").as_deref() == Some(OsStr::new("1"))
}

struct TempProfileGuard {
    root: PathBuf,
    home: PathBuf,
    xdg_cache: PathBuf,
    xdg_config: PathBuf,
    xdg_data: PathBuf,
}

impl TempProfileGuard {
    fn create() -> Result<Self, DraftRenderError> {
        let mut suffix_bytes = [0_u8; 6];
        getrandom::fill(&mut suffix_bytes).map_err(|err| {
            DraftRenderError::ProfileDir(io::Error::other(format!(
                "random profile suffix failed: {err}"
            )))
        })?;
        let root = env::temp_dir().join(format!("bdr-{}", encode_hex(&suffix_bytes)));
        create_private_dir(&root)?;
        let home = root.join("h");
        let xdg_cache = root.join("xc");
        let xdg_config = root.join("xg");
        let xdg_data = root.join("xd");
        let guard = Self {
            root,
            home,
            xdg_cache,
            xdg_config,
            xdg_data,
        };
        create_private_dir(&guard.home)?;
        create_private_dir(&guard.xdg_cache)?;
        create_private_dir(&guard.xdg_config)?;
        create_private_dir(&guard.xdg_data)?;
        Ok(guard)
    }
}

impl Drop for TempProfileGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.root)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.root.display(),
                %err,
                "failed to remove temporary Chromium draft renderer profile"
            );
        }
    }
}

fn create_private_dir(path: &Path) -> Result<(), DraftRenderError> {
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(DraftRenderError::ProfileDir)
}

pub struct ChromiumInstance {
    child: Option<Child>,
    client: Arc<CdpClient>,
    stderr_task: AbortOnDrop,
    profile: Option<TempProfileGuard>,
}

impl ChromiumInstance {
    pub async fn launch(chromium_bin: &Path) -> Result<Self, DraftRenderError> {
        let profile = TempProfileGuard::create()?;
        let (cmd_read, cmd_write) = create_cloexec_pipe()?;
        let (resp_read, resp_write) = create_cloexec_pipe()?;
        let cmd_read = ensure_min_fd(cmd_read, MIN_CHILD_CDP_FD)?;
        let resp_write = ensure_min_fd(resp_write, MIN_CHILD_CDP_FD)?;

        let mut child = spawn_chromium_child(
            chromium_bin,
            &profile,
            cmd_read.as_raw_fd(),
            resp_write.as_raw_fd(),
        )?;
        drop(cmd_read);
        drop(resp_write);

        let pipe_tx = match PipeSender::from_owned_fd(cmd_write) {
            Ok(tx) => tx,
            Err(err) => {
                kill_and_reap(&mut child).await;
                return Err(DraftRenderError::Pipe(err));
            }
        };
        let pipe_rx = match PipeReceiver::from_owned_fd(resp_read) {
            Ok(rx) => rx,
            Err(err) => {
                kill_and_reap(&mut child).await;
                return Err(DraftRenderError::Pipe(err));
            }
        };

        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_task = if let Some(stderr) = child.stderr.take() {
            let captured = Arc::clone(&stderr_lines);
            AbortOnDrop::new(tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut buf) = captured.lock()
                        && buf.len() < 20
                    {
                        buf.push(line);
                    }
                }
            }))
        } else {
            AbortOnDrop::new(tokio::spawn(async {}))
        };

        let client = CdpClient::from_transport(pipe_tx, pipe_rx);
        let instance = Self {
            child: Some(child),
            client,
            stderr_task,
            profile: Some(profile),
        };

        let handshake = tokio::time::timeout(
            LAUNCH_HANDSHAKE_TIMEOUT,
            instance.client.call(None, "Browser.getVersion", json!({})),
        )
        .await;
        match handshake {
            Ok(Ok(_)) => Ok(instance),
            Ok(Err(err)) => {
                instance.shutdown().await;
                let detail = format_stderr_or_fallback(&stderr_lines, &err.to_string());
                Err(DraftRenderError::ChromiumExited { detail })
            }
            Err(_) => {
                instance.shutdown().await;
                let detail = format_stderr_or_fallback(
                    &stderr_lines,
                    "timed out waiting for DevTools pipe handshake",
                );
                Err(DraftRenderError::ChromiumExited { detail })
            }
        }
    }

    #[must_use]
    pub fn client(&self) -> &Arc<CdpClient> {
        &self.client
    }

    pub async fn shutdown(mut self) {
        drop(
            tokio::time::timeout(
                SHUTDOWN_WAIT_TIMEOUT,
                self.client.call_unit(None, "Browser.close", json!({})),
            )
            .await,
        );
        self.client.abort_io();
        if let Some(mut child) = self.child.take() {
            match tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, child.wait()).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => kill_and_reap(&mut child).await,
            }
        }
        self.stderr_task.abort();
        drop(self.profile.take());
    }
}

impl Drop for ChromiumInstance {
    fn drop(&mut self) {
        self.stderr_task.abort();
        self.client.abort_io();
        let profile = self.profile.take();
        if let Some(mut child) = self.child.take() {
            if let Err(err) = child.start_kill()
                && err.kind() != io::ErrorKind::InvalidInput
            {
                tracing::debug!(%err, "failed to signal Chromium child during drop");
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn(async move {
                    kill_and_reap(&mut child).await;
                    drop(profile);
                }));
            } else {
                reap_child_blocking(&mut child);
                drop(profile);
            }
        } else {
            drop(profile);
        }
    }
}

fn format_stderr_or_fallback(stderr_lines: &Mutex<Vec<String>>, fallback: &str) -> String {
    if let Ok(lines) = stderr_lines.lock()
        && !lines.is_empty()
    {
        return lines.join(" | ");
    }
    fallback.to_owned()
}

fn create_cloexec_pipe() -> Result<(OwnedFd, OwnedFd), DraftRenderError> {
    pipe_with(PipeFlags::CLOEXEC).map_err(|err| DraftRenderError::Pipe(io::Error::from(err)))
}

fn ensure_min_fd(fd: OwnedFd, min_fd: RawFd) -> Result<OwnedFd, DraftRenderError> {
    if fd.as_raw_fd() >= min_fd {
        return Ok(fd);
    }
    rustix::io::fcntl_dupfd_cloexec(&fd, min_fd)
        .map_err(|err| DraftRenderError::Pipe(io::Error::from(err)))
}

async fn kill_and_reap(child: &mut Child) {
    drop(child.kill().await);
    drop(child.wait().await);
}

fn reap_child_blocking(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Some(raw_pid) = child.id()
        && let Ok(pid_i32) = i32::try_from(raw_pid)
        && let Some(pid) = rustix::process::Pid::from_raw(pid_i32)
    {
        while let Err(rustix::io::Errno::INTR) =
            rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())
        {}
    }
}

fn spawn_chromium_child(
    chromium_bin: &Path,
    profile: &TempProfileGuard,
    cmd_read_raw: RawFd,
    resp_write_raw: RawFd,
) -> Result<Child, DraftRenderError> {
    let mut cmd = Command::new(chromium_bin);
    let configured = cmd
        .arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--disable-gpu-compositing")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--disable-default-apps")
        .arg("--disable-translate")
        .arg("--metrics-recording-only")
        .arg("--no-first-run")
        .arg("--mute-audio")
        .arg("--lang=en-US")
        .arg("--force-device-scale-factor=1")
        .arg("--font-render-hinting=none")
        .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
        .arg("--enforce-webrtc-ip-permission-check")
        .arg("--proxy-server=http://127.0.0.1:1")
        .arg("--proxy-bypass-list=127.0.0.1")
        .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
        .arg("--remote-debugging-pipe")
        .arg(format!("--user-data-dir={}", profile.root.display()))
        .env("HOME", &profile.home)
        .env("XDG_CACHE_HOME", &profile.xdg_cache)
        .env("XDG_CONFIG_HOME", &profile.xdg_config)
        .env("XDG_DATA_HOME", &profile.xdg_data)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let final_cmd = if should_use_no_sandbox() {
        configured.arg("--no-sandbox")
    } else {
        configured
    };
    // SAFETY: Runs in the forked child immediately before exec. Both descriptors are valid open
    // pipe ends kept alive in the parent across spawn() with fd >= 5 so neither collides with
    // FD 3 or FD 4. `dup2` is async-signal-safe, atomically duplicates them onto FD 3 and FD 4,
    // and clears FD_CLOEXEC on the target descriptors because oldfd != newfd; the original
    // descriptors >= 5 retain FD_CLOEXEC and close automatically on exec.
    let prepared = unsafe {
        final_cmd.pre_exec(move || {
            let fd3 = nix::unistd::dup2(cmd_read_raw, 3).map_err(io::Error::from)?;
            let fd4 = nix::unistd::dup2(resp_write_raw, 4).map_err(io::Error::from)?;
            if fd3 != 3 || fd4 != 4 {
                return Err(io::Error::from(nix::errno::Errno::EBADF));
            }
            Ok(())
        })
    };
    prepared.spawn().map_err(DraftRenderError::ChromiumSpawn)
}
