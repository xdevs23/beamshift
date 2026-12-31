// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use beamshift_contracts::GitPromptRecord;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::clock;

use super::askpass_cli::ASKPASS_BIN_NAME;
use super::classify::{classify_prompt, sanitize_prompt_text};
use super::protocol::{
    AskpassSocketRequest, AskpassSocketResponse, MAX_SOCKET_LINE_BYTES, SecretValue,
    constant_time_eq, read_bounded_line_async,
};
use super::{GitPromptBroker, GitPromptOwner, PendingPrompt, PromptDecision};

const OWNER_ONLY_SOCKET_MODE: u32 = 0o600;

#[derive(Debug)]
pub(crate) enum GitPromptStartError {
    PrepareRunDir { path: PathBuf, source: io::Error },
    LocateCurrentExe(io::Error),
    PrepareAskpassSymlink { path: PathBuf, source: io::Error },
    GenerateRandom(getrandom::Error),
    WriteTokenFile { path: PathBuf, source: io::Error },
    BindSocket { path: PathBuf, source: io::Error },
    RestrictSocket { path: PathBuf, source: io::Error },
}

impl fmt::Display for GitPromptStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrepareRunDir { path, .. } => {
                write!(
                    formatter,
                    "failed to prepare runtime directory {}",
                    path.display()
                )
            }
            Self::LocateCurrentExe(_) => {
                formatter.write_str("failed to locate current beamshift-server executable")
            }
            Self::PrepareAskpassSymlink { path, .. } => {
                write!(
                    formatter,
                    "failed to prepare askpass symlink {}",
                    path.display()
                )
            }
            Self::GenerateRandom(_) => formatter.write_str("failed to generate askpass token"),
            Self::WriteTokenFile { path, .. } => {
                write!(
                    formatter,
                    "failed to write askpass token file {}",
                    path.display()
                )
            }
            Self::BindSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to bind askpass socket {}",
                    path.display()
                )
            }
            Self::RestrictSocket { path, .. } => write!(
                formatter,
                "failed to restrict askpass socket {}",
                path.display()
            ),
        }
    }
}

impl Error for GitPromptStartError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareRunDir { source, .. }
            | Self::LocateCurrentExe(source)
            | Self::PrepareAskpassSymlink { source, .. }
            | Self::WriteTokenFile { source, .. }
            | Self::BindSocket { source, .. }
            | Self::RestrictSocket { source, .. } => Some(source),
            Self::GenerateRandom(source) => Some(source),
        }
    }
}

pub(super) struct AcceptPromptsConfig {
    pub(super) broker: Arc<GitPromptBroker>,
    pub(super) listener: UnixListener,
    pub(super) expected_uid: u32,
    pub(super) expected_token: SecretValue,
    pub(super) operation_id: String,
    pub(super) owner: GitPromptOwner,
    pub(super) operation_cancelled: Arc<AtomicBool>,
    pub(super) op_cancel: CancellationToken,
}

pub(super) async fn accept_operation_prompts(config: AcceptPromptsConfig) {
    loop {
        let stream = tokio::select! {
            biased;
            () = config.op_cancel.cancelled() => break,
            accepted = config.listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    warn!(%err, "git askpass socket accept failed");
                    break;
                }
            },
        };
        handle_askpass_connection(&config, stream, config.expected_token.as_bytes()).await;
    }
}

async fn handle_askpass_connection(
    config: &AcceptPromptsConfig,
    stream: UnixStream,
    expected_token: &[u8],
) {
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == config.expected_uid => {}
        Ok(cred) => {
            warn!(
                peer_uid = cred.uid(),
                expected_uid = config.expected_uid,
                "rejected unauthorized peer on git askpass socket"
            );
            return;
        }
        Err(err) => {
            warn!(%err, "failed to read peer credentials on git askpass socket");
            return;
        }
    }

    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let line = tokio::select! {
        biased;
        () = config.op_cancel.cancelled() => return,
        read = read_bounded_line_async(&mut reader, MAX_SOCKET_LINE_BYTES) => match read {
            Ok(Some(line)) => line,
            Ok(None) => return,
            Err(err) => {
                debug!(%err, "invalid git askpass request frame");
                return;
            }
        },
    };
    let request: AskpassSocketRequest = match serde_json::from_str(&line) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(%err, "failed to decode git askpass request");
            return;
        }
    };
    if !constant_time_eq(request.token.as_bytes(), expected_token) {
        warn!("rejected git askpass request with invalid token");
        return;
    }

    let prompt_text = sanitize_prompt_text(&request.prompt);
    let kind = classify_prompt(&prompt_text, request.ssh_askpass_prompt.as_deref());
    let prompt_id = Uuid::new_v4().to_string();
    let record = GitPromptRecord {
        id: prompt_id.clone(),
        operation: config.owner.operation.as_wire(),
        project_id: config
            .owner
            .project_id
            .as_ref()
            .map(|pid| pid.as_str().to_owned()),
        target: config.owner.target.clone(),
        kind,
        prompt: prompt_text,
        created_at: clock::current_unix_millis(),
    };

    let (tx, rx) = oneshot::channel::<PromptDecision>();
    config.broker.insert_prompt(PendingPrompt {
        operation_id: config.operation_id.clone(),
        owner: config.owner.clone(),
        record,
        operation_cancelled: Arc::clone(&config.operation_cancelled),
        op_cancel: config.op_cancel.clone(),
        responder: tx,
    });

    let mut eof_buf = [0_u8; 1];
    let response = tokio::select! {
        biased;
        () = config.op_cancel.cancelled() => {
            config.broker.remove_prompt(&prompt_id);
            AskpassSocketResponse::Cancel
        }
        decision = rx => match decision {
            Ok(PromptDecision::Submit(secret)) => AskpassSocketResponse::Submit {
                value: secret.into_string(),
            },
            Ok(PromptDecision::Cancel) | Err(_) => AskpassSocketResponse::Cancel,
        },
        read_res = reader.read(&mut eof_buf) => {
            debug!(?read_res, "git askpass peer closed before prompt response");
            config.broker.remove_prompt(&prompt_id);
            return;
        }
    };

    if let Ok(mut encoded) = serde_json::to_vec(&response) {
        encoded.push(b'\n');
        if let Err(err) = write_half.write_all(&encoded).await {
            debug!(%err, "failed to write git askpass socket response");
        } else if let Err(err) = write_half.flush().await {
            debug!(%err, "failed to flush git askpass socket response");
        }
        encoded.fill(0);
    }
}

pub(crate) fn ensure_askpass_symlink(run_dir: &Path) -> Result<PathBuf, GitPromptStartError> {
    let exe = env::current_exe().map_err(GitPromptStartError::LocateCurrentExe)?;
    let link_path = run_dir.join(ASKPASS_BIN_NAME);
    if !exe.exists() && link_path.exists() {
        return Ok(link_path);
    }
    if fs::read_link(&link_path).ok().as_deref() == Some(exe.as_path()) {
        return Ok(link_path);
    }
    let temp_link = run_dir.join(format!(".{ASKPASS_BIN_NAME}.{}.tmp", Uuid::new_v4()));
    unix_fs::symlink(&exe, &temp_link).map_err(|source| {
        GitPromptStartError::PrepareAskpassSymlink {
            path: link_path.clone(),
            source,
        }
    })?;
    if let Err(source) = fs::rename(&temp_link, &link_path) {
        remove_file_best_effort(&temp_link, "temporary askpass symlink");
        return Err(GitPromptStartError::PrepareAskpassSymlink {
            path: link_path,
            source,
        });
    }
    Ok(link_path)
}

pub(super) fn bind_owner_only_socket(path: &Path) -> Result<UnixListener, GitPromptStartError> {
    let listener = UnixListener::bind(path).map_err(|source| GitPromptStartError::BindSocket {
        path: path.to_path_buf(),
        source,
    })?;
    if let Err(source) = fs::set_permissions(path, Permissions::from_mode(OWNER_ONLY_SOCKET_MODE)) {
        drop(listener);
        remove_file_best_effort(path, "git askpass socket");
        return Err(GitPromptStartError::RestrictSocket {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(listener)
}

pub(super) fn random_hex(num_bytes: usize) -> Result<String, GitPromptStartError> {
    let mut bytes = vec![0_u8; num_bytes];
    getrandom::fill(&mut bytes).map_err(GitPromptStartError::GenerateRandom)?;
    let mut hex = String::with_capacity(num_bytes * 2);
    for byte in &bytes {
        hex.push(hex_nibble(byte >> 4));
        hex.push(hex_nibble(byte & 0x0f));
    }
    bytes.fill(0);
    Ok(hex)
}

const fn hex_nibble(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'a' + (nibble - 10)) as char,
        _ => '0',
    }
}

pub(super) fn remove_file_best_effort(path: &Path, label: &str) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove {label}");
    }
}
