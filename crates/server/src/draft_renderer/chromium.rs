// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use super::cdp::CdpClient;
use super::types::{DraftRenderError, encode_hex};

const LAUNCH_STDERR_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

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
    nix::unistd::geteuid().is_root()
        || Path::new("/run/agentic-vm-prompt.md").exists()
        || env::var_os("BEAMSHIFT_CHROMIUM_NO_SANDBOX").as_deref() == Some(OsStr::new("1"))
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
            DraftRenderError::ProfileDir(std::io::Error::other(format!(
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
            && err.kind() != std::io::ErrorKind::NotFound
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
    child: Child,
    client: Arc<CdpClient>,
    stderr_task: JoinHandle<()>,
    _profile: TempProfileGuard,
}

impl ChromiumInstance {
    pub async fn launch(chromium_bin: &Path) -> Result<Self, DraftRenderError> {
        let profile = TempProfileGuard::create()?;
        let mut child = spawn_chromium_child(chromium_bin, &profile)?;
        let Some(stderr) = child.stderr.take() else {
            kill_and_reap(&mut child).await;
            return Err(DraftRenderError::Protocol {
                method: String::from("launch"),
                detail: String::from("missing Chromium stderr pipe"),
            });
        };

        let mut lines = BufReader::new(stderr).lines();
        let ws_url_res = tokio::time::timeout(LAUNCH_STDERR_TIMEOUT, async {
            let mut captured = Vec::new();
            while let Some(line) = lines
                .next_line()
                .await
                .map_err(DraftRenderError::ChromiumSpawn)?
            {
                if let Some(pos) = line.find("DevTools listening on ") {
                    let url = line[pos + "DevTools listening on ".len()..].trim();
                    return Ok(url.to_owned());
                }
                if captured.len() < 20 {
                    captured.push(line);
                }
            }
            Err(DraftRenderError::ChromiumExited {
                detail: captured.join(" | "),
            })
        })
        .await;

        let ws_url = match ws_url_res {
            Ok(Ok(url)) => url,
            Ok(Err(err)) => {
                kill_and_reap(&mut child).await;
                return Err(err);
            }
            Err(_) => {
                kill_and_reap(&mut child).await;
                return Err(DraftRenderError::ChromiumExited {
                    detail: String::from("timed out waiting for DevTools WebSocket URL"),
                });
            }
        };

        let stderr_task =
            tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let client = match CdpClient::connect(&ws_url).await {
            Ok(client) => client,
            Err(err) => {
                stderr_task.abort();
                kill_and_reap(&mut child).await;
                return Err(err);
            }
        };

        Ok(Self {
            child,
            client,
            stderr_task,
            _profile: profile,
        })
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
        match tokio::time::timeout(SHUTDOWN_WAIT_TIMEOUT, self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => kill_and_reap(&mut self.child).await,
        }
        self.stderr_task.abort();
        self.client.abort_io();
    }
}

impl Drop for ChromiumInstance {
    fn drop(&mut self) {
        self.stderr_task.abort();
        self.client.abort_io();
    }
}

async fn kill_and_reap(child: &mut Child) {
    drop(child.kill().await);
    drop(child.wait().await);
}

fn spawn_chromium_child(
    chromium_bin: &Path,
    profile: &TempProfileGuard,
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
        .arg("--proxy-server=http://127.0.0.1:1")
        .arg("--proxy-bypass-list=127.0.0.1")
        .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
        .arg("--remote-debugging-port=0")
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
    final_cmd.spawn().map_err(DraftRenderError::ChromiumSpawn)
}
