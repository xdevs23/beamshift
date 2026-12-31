// SPDX-License-Identifier: AGPL-3.0-only

mod askpass_cli;
mod classify;
mod protocol;
mod server;
mod ssh_cmd;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unit_tests;

use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    GitPromptKind, GitPromptOperationWire, GitPromptRecord, GitPromptRespondActionWire,
    GitPromptRespondRequest, GitPromptRespondResponse, GitSyncAction,
};
use beamshift_core::access::{AuthSessionId, Permission, RoleId};
use beamshift_core::change::{ChangeBus, ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use beamshift_server::control::ServerRunDirectory;
use beamshift_server::private_files;
use nix::unistd::geteuid;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::auth::AuthenticatedSession;

pub(crate) use askpass_cli::{is_askpass_invocation, run_askpass_cli};
pub(crate) use ssh_cmd::build_interactive_ssh_command;

use askpass_cli::{ENV_SOCKET_PATH, ENV_TOKEN_FILE};
use protocol::SecretValue;
pub(crate) use server::GitPromptStartError;
use server::{
    AcceptPromptsConfig, accept_operation_prompts, bind_owner_only_socket, ensure_askpass_symlink,
    random_hex, remove_file_best_effort,
};

const OPERATION_TOKEN_BYTES: usize = 32;
const OPERATION_ID_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitPromptOperation {
    Clone,
    Fetch,
    Pull,
    Push,
}

impl GitPromptOperation {
    #[must_use]
    pub(crate) const fn from_sync_action(action: GitSyncAction) -> Self {
        match action {
            GitSyncAction::Fetch => Self::Fetch,
            GitSyncAction::Pull => Self::Pull,
            GitSyncAction::Push => Self::Push,
        }
    }

    #[must_use]
    pub(crate) const fn as_wire(self) -> GitPromptOperationWire {
        match self {
            Self::Clone => GitPromptOperationWire::Clone,
            Self::Fetch => GitPromptOperationWire::Fetch,
            Self::Pull => GitPromptOperationWire::Pull,
            Self::Push => GitPromptOperationWire::Push,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitPromptOwner {
    pub(crate) session_id: AuthSessionId,
    pub(crate) role_id: RoleId,
    pub(crate) operation: GitPromptOperation,
    pub(crate) project_id: Option<ProjectId>,
    pub(crate) target: Option<String>,
}

impl GitPromptOwner {
    #[must_use]
    pub(crate) fn matches_and_authorized(&self, session: &AuthenticatedSession) -> bool {
        if self.session_id != session.session.session_id || self.role_id != session.session.role_id
        {
            return false;
        }
        match self.operation {
            GitPromptOperation::Clone => session.allows_untargeted(Permission::ProjectsCreate),
            GitPromptOperation::Fetch | GitPromptOperation::Pull | GitPromptOperation::Push => self
                .project_id
                .as_ref()
                .is_some_and(|pid| session.allows_project(Permission::ProjectWorktreesWrite, pid)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GitPromptRespondError {
    NotFound,
    EmptyValue,
    InvalidControlChar,
    AlreadyResolved,
}

impl fmt::Display for GitPromptRespondError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("Git prompt not found."),
            Self::EmptyValue => formatter.write_str("Response value cannot be empty."),
            Self::InvalidControlChar => formatter
                .write_str("Response value cannot contain line breaks or control characters."),
            Self::AlreadyResolved => {
                formatter.write_str("This Git prompt has already been resolved or cancelled.")
            }
        }
    }
}

impl Error for GitPromptRespondError {}

pub(super) enum PromptDecision {
    Submit(SecretValue),
    Cancel,
}

pub(super) struct PendingPrompt {
    pub(super) operation_id: String,
    pub(super) owner: GitPromptOwner,
    pub(super) record: GitPromptRecord,
    pub(super) operation_cancelled: Arc<AtomicBool>,
    pub(super) op_cancel: CancellationToken,
    pub(super) responder: oneshot::Sender<PromptDecision>,
}

#[derive(Default)]
struct BrokerState {
    prompts: HashMap<String, PendingPrompt>,
}

#[derive(Clone)]
pub(crate) struct GitPromptExecContext {
    askpass_path: PathBuf,
    socket_path: PathBuf,
    token_file: PathBuf,
    inherit_ssh_command: bool,
    cancel: CancellationToken,
}

impl GitPromptExecContext {
    #[must_use]
    pub(crate) fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub(crate) fn apply_to_command<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        let inherited_ssh = self
            .inherit_ssh_command
            .then(|| env::var("GIT_SSH_COMMAND").ok())
            .flatten();
        let ssh_command = build_interactive_ssh_command(inherited_ssh.as_deref());
        cmd.env("GIT_SSH_COMMAND", ssh_command)
            .env("SSH_ASKPASS", &self.askpass_path)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", "beamshift")
            .env("GIT_ASKPASS", &self.askpass_path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(ENV_SOCKET_PATH, &self.socket_path)
            .env(ENV_TOKEN_FILE, &self.token_file)
    }
}

pub(crate) struct GitPromptOperationGuard {
    broker: Arc<GitPromptBroker>,
    operation_id: String,
    session_id: AuthSessionId,
    op_cancel: CancellationToken,
    cancelled_by_user: Arc<AtomicBool>,
    exec_context: GitPromptExecContext,
}

impl GitPromptOperationGuard {
    #[must_use]
    pub(crate) fn exec_context(&self) -> GitPromptExecContext {
        self.exec_context.clone()
    }

    #[must_use]
    pub(crate) fn was_cancelled_by_user(&self) -> bool {
        self.cancelled_by_user.load(Ordering::SeqCst)
    }
}

impl Drop for GitPromptOperationGuard {
    fn drop(&mut self) {
        self.op_cancel.cancel();
        let removed_any = self.broker.remove_operation_prompts(&self.operation_id);
        if removed_any {
            self.broker.notify_session(self.session_id);
        }
        remove_file_best_effort(&self.exec_context.socket_path, "git askpass socket");
        remove_file_best_effort(&self.exec_context.token_file, "git askpass token file");
    }
}

pub struct GitPromptBroker {
    data_dir: PathBuf,
    bus: Arc<dyn ChangeBus>,
    state: StdMutex<BrokerState>,
}

impl GitPromptBroker {
    #[must_use]
    pub fn new(data_dir: PathBuf, bus: Arc<dyn ChangeBus>) -> Self {
        Self {
            data_dir,
            bus,
            state: StdMutex::new(BrokerState::default()),
        }
    }

    pub(crate) fn begin_operation(
        self: &Arc<Self>,
        owner: GitPromptOwner,
        request_cancel: &CancellationToken,
    ) -> Result<GitPromptOperationGuard, GitPromptStartError> {
        let run_dir = ServerRunDirectory::new(&self.data_dir);
        run_dir
            .create()
            .map_err(|source| GitPromptStartError::PrepareRunDir {
                path: run_dir.path().to_path_buf(),
                source,
            })?;

        let askpass_path = ensure_askpass_symlink(run_dir.path())?;
        let operation_id = random_hex(OPERATION_ID_BYTES)?;
        let token_hex = random_hex(OPERATION_TOKEN_BYTES)?;
        let token_file = run_dir.path().join(format!("gp-{operation_id}.tok"));
        let socket_path = run_dir.path().join(format!("gp-{operation_id}.sock"));

        private_files::write_private_file_atomic(&token_file, token_hex.as_bytes()).map_err(
            |source| GitPromptStartError::WriteTokenFile {
                path: token_file.clone(),
                source,
            },
        )?;

        let listener = match bind_owner_only_socket(&socket_path) {
            Ok(listener) => listener,
            Err(err) => {
                remove_file_best_effort(&token_file, "git askpass token file");
                return Err(err);
            }
        };

        let op_cancel = request_cancel.child_token();
        let cancelled_by_user = Arc::new(AtomicBool::new(false));
        let expected_uid = geteuid().as_raw();
        let session_id = owner.session_id;
        let inherit_ssh_command = !matches!(owner.operation, GitPromptOperation::Clone);
        let accept_config = AcceptPromptsConfig {
            broker: Arc::clone(self),
            listener,
            expected_uid,
            expected_token: SecretValue::from_string(token_hex),
            operation_id: operation_id.clone(),
            owner,
            operation_cancelled: Arc::clone(&cancelled_by_user),
            op_cancel: op_cancel.clone(),
        };

        drop(tokio::spawn(async move {
            accept_operation_prompts(accept_config).await;
        }));

        Ok(GitPromptOperationGuard {
            broker: Arc::clone(self),
            operation_id,
            session_id,
            op_cancel: op_cancel.clone(),
            cancelled_by_user,
            exec_context: GitPromptExecContext {
                askpass_path,
                socket_path,
                token_file,
                inherit_ssh_command,
                cancel: op_cancel,
            },
        })
    }

    #[must_use]
    pub(crate) fn list_prompts(&self, session: &AuthenticatedSession) -> Vec<GitPromptRecord> {
        let mut records: Vec<GitPromptRecord> = {
            let guard = lock_unpoison(&self.state);
            guard
                .prompts
                .values()
                .filter(|entry| entry.owner.matches_and_authorized(session))
                .map(|entry| entry.record.clone())
                .collect()
        };
        records.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        records
    }

    pub(crate) fn respond(
        &self,
        session: &AuthenticatedSession,
        prompt_id: &str,
        request: GitPromptRespondRequest,
    ) -> Result<GitPromptRespondResponse, GitPromptRespondError> {
        let (decision, responder, operation_cancelled, op_cancel, session_id) = {
            let mut guard = lock_unpoison(&self.state);
            let Some(existing) = guard.prompts.get(prompt_id) else {
                return Err(GitPromptRespondError::NotFound);
            };
            if !existing.owner.matches_and_authorized(session) {
                return Err(GitPromptRespondError::NotFound);
            }
            let decision =
                build_prompt_decision(&existing.record.kind, request.action, request.value)?;
            let Some(removed) = guard.prompts.remove(prompt_id) else {
                return Err(GitPromptRespondError::NotFound);
            };
            (
                decision,
                removed.responder,
                removed.operation_cancelled,
                removed.op_cancel,
                removed.owner.session_id,
            )
        };

        let is_cancel = matches!(decision, PromptDecision::Cancel);
        if is_cancel {
            operation_cancelled.store(true, Ordering::SeqCst);
        }
        let delivered = responder.send(decision).is_ok();
        if is_cancel {
            op_cancel.cancel();
        }
        self.notify_session(session_id);
        if !delivered {
            return Err(GitPromptRespondError::AlreadyResolved);
        }
        Ok(GitPromptRespondResponse {
            id: prompt_id.to_owned(),
            action: request.action,
        })
    }

    pub(super) fn insert_prompt(&self, prompt: PendingPrompt) {
        let session_id = prompt.owner.session_id;
        let prompt_id = prompt.record.id.clone();
        {
            let mut guard = lock_unpoison(&self.state);
            drop(guard.prompts.insert(prompt_id, prompt));
        }
        self.notify_session(session_id);
    }

    pub(super) fn remove_prompt(&self, prompt_id: &str) {
        let session_id = {
            let mut guard = lock_unpoison(&self.state);
            guard
                .prompts
                .remove(prompt_id)
                .map(|removed| removed.owner.session_id)
        };
        if let Some(session_id) = session_id {
            self.notify_session(session_id);
        }
    }

    fn remove_operation_prompts(&self, operation_id: &str) -> bool {
        let mut guard = lock_unpoison(&self.state);
        let before = guard.prompts.len();
        guard
            .prompts
            .retain(|_, entry| entry.operation_id != operation_id);
        guard.prompts.len() != before
    }

    fn notify_session(&self, session_id: AuthSessionId) {
        self.bus.publish(ChangeSignal::scoped(
            ChangeTopic::GitPrompts,
            ChangeScope::AuthSession(session_id),
        ));
    }
}

fn build_prompt_decision(
    kind: &GitPromptKind,
    action: GitPromptRespondActionWire,
    raw_value: Option<String>,
) -> Result<PromptDecision, GitPromptRespondError> {
    match action {
        GitPromptRespondActionWire::Cancel => Ok(PromptDecision::Cancel),
        GitPromptRespondActionWire::Submit => match kind {
            GitPromptKind::HostKeyConfirm { .. } => Ok(PromptDecision::Submit(
                SecretValue::from_string(String::from("yes")),
            )),
            GitPromptKind::Confirm => {
                let value = match raw_value {
                    Some(v) if !v.trim().is_empty() => {
                        validate_single_line(&v)?;
                        v
                    }
                    _ => String::from("yes"),
                };
                Ok(PromptDecision::Submit(SecretValue::from_string(value)))
            }
            GitPromptKind::Notice => Err(GitPromptRespondError::EmptyValue),
            GitPromptKind::Secret | GitPromptKind::Text | GitPromptKind::Unknown => {
                let Some(value) = raw_value else {
                    return Err(GitPromptRespondError::EmptyValue);
                };
                if value.is_empty() {
                    return Err(GitPromptRespondError::EmptyValue);
                }
                validate_single_line(&value)?;
                Ok(PromptDecision::Submit(SecretValue::from_string(value)))
            }
        },
    }
}

fn validate_single_line(value: &str) -> Result<(), GitPromptRespondError> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(GitPromptRespondError::InvalidControlChar);
    }
    Ok(())
}
