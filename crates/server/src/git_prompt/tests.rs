// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread;
use std::time::Duration;

use beamshift_contracts::{GitPromptKind, GitPromptRespondActionWire, GitPromptRespondRequest};
use beamshift_core::access::{
    AccessLinkId, AuthSessionId, LedgerEventType, Permission, PermissionLedgerEvent,
    PermissionRegistry, PermissionScope, ResolvedAuthSession, RoleId, fold_role_permissions,
};
use beamshift_core::change::{ChangeBus, ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::askpass_cli::{ENV_SOCKET_PATH, ENV_TOKEN_FILE, run_askpass_client};
use super::unit_tests::GITHUB_ED25519_PROMPT;
use super::{
    GitPromptBroker, GitPromptExecContext, GitPromptOperation, GitPromptOwner,
    GitPromptRespondError,
};
use crate::auth::AuthenticatedSession;

const CHILD_MARKER_ENV: &str = "BEAMSHIFT_TEST_ASKPASS_CHILD";
const CHILD_PROMPT_ENV: &str = "BEAMSHIFT_TEST_ASKPASS_PROMPT";
const CHILD_OUT_ENV: &str = "BEAMSHIFT_TEST_ASKPASS_OUT";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

#[derive(Default)]
struct RecordingBus {
    signals: StdMutex<Vec<ChangeSignal>>,
}

impl RecordingBus {
    fn snapshot(&self) -> Vec<ChangeSignal> {
        self.signals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ChangeBus for RecordingBus {
    fn publish(&self, signal: ChangeSignal) {
        self.signals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(signal);
    }
}

fn make_session(
    session_id: i64,
    role_id: i64,
    grants: Vec<(Permission, PermissionScope)>,
) -> Result<AuthenticatedSession, Box<dyn Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let events = grants
        .into_iter()
        .map(|(permission, scope)| PermissionLedgerEvent {
            permission,
            scope,
            event_type: LedgerEventType::Granted,
        });
    let permissions = Arc::new(fold_role_permissions(&registry, events)?);
    Ok(AuthenticatedSession {
        session: ResolvedAuthSession {
            session_id: AuthSessionId::new(session_id)?,
            link_id: AccessLinkId::new(1)?,
            link_label: None,
            role_id: RoleId::new(role_id)?,
            role_name: String::from("tester"),
            expires_at: i64::MAX,
            link_expires_at: None,
        },
        permissions,
    })
}

async fn wait_for_prompt_id(
    broker: &GitPromptBroker,
    session: &AuthenticatedSession,
) -> Result<String, Box<dyn Error>> {
    for _ in 0..200 {
        let prompts = broker.list_prompts(session);
        if let Some(first) = prompts.first() {
            return Ok(first.id.clone());
        }
        sleep(Duration::from_millis(10)).await;
    }
    Err(String::from("timed out waiting for pending git prompt").into())
}

fn spawn_askpass_child(
    exec_ctx: &GitPromptExecContext,
    prompt: &str,
    ssh_mode: Option<&str>,
    out_file: &Path,
) -> Result<Child, Box<dyn Error>> {
    let mut cmd = Command::new(env::current_exe()?);
    let builder = cmd
        .args([
            "--exact",
            "git_prompt::tests::askpass_child_process_helper",
            "--nocapture",
        ])
        .env(CHILD_MARKER_ENV, "1")
        .env(CHILD_PROMPT_ENV, prompt)
        .env(CHILD_OUT_ENV, out_file)
        .env(ENV_SOCKET_PATH, &exec_ctx.socket_path)
        .env(ENV_TOKEN_FILE, &exec_ctx.token_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let builder = match ssh_mode {
        Some(mode) => builder.env("SSH_ASKPASS_PROMPT", mode),
        None => builder,
    };
    Ok(builder.spawn()?)
}

fn assert_unauthorized_cannot_access(
    broker: &GitPromptBroker,
    session: &AuthenticatedSession,
    prompt_id: &str,
) {
    assert!(broker.list_prompts(session).is_empty());
    assert_eq!(
        broker.respond(
            session,
            prompt_id,
            GitPromptRespondRequest {
                action: GitPromptRespondActionWire::Submit,
                value: None,
            },
        ),
        Err(GitPromptRespondError::NotFound)
    );
}

#[test]
fn askpass_child_process_helper() -> Result<(), Box<dyn Error>> {
    if env::var_os(CHILD_MARKER_ENV).is_none() {
        return Ok(());
    }
    let socket_path = PathBuf::from(
        env::var_os(ENV_SOCKET_PATH).ok_or("missing socket path env for child test")?,
    );
    let token_file =
        PathBuf::from(env::var_os(ENV_TOKEN_FILE).ok_or("missing token file env for child test")?);
    let prompt = env::var(CHILD_PROMPT_ENV).unwrap_or_default();
    let ssh_mode = env::var("SSH_ASKPASS_PROMPT").ok();
    let out_file = PathBuf::from(env::var_os(CHILD_OUT_ENV).ok_or("missing out file env")?);

    let mut buf = Vec::new();
    match run_askpass_client(
        &socket_path,
        &token_file,
        &prompt,
        ssh_mode.as_deref(),
        &mut buf,
    ) {
        Ok(true) => {
            fs::write(&out_file, &buf)?;
            std::process::exit(0);
        }
        Ok(false) | Err(_) => {
            std::process::exit(1);
        }
    }
}

#[tokio::test]
async fn end_to_end_child_process_approve_and_auth_isolation() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("git-prompt-e2e-approve")?;
    let bus = Arc::new(RecordingBus::default());
    let broker = Arc::new(GitPromptBroker::new(
        dir.path.clone(),
        Arc::clone(&bus) as Arc<dyn ChangeBus>,
    ));
    let owner_session = make_session(
        10,
        1,
        vec![(Permission::ProjectsCreate, PermissionScope::Global)],
    )?;
    let other_admin_session = make_session(
        20,
        2,
        vec![(Permission::ProjectsCreate, PermissionScope::Global)],
    )?;
    let revoked_owner_session = make_session(10, 1, vec![])?;

    let owner = GitPromptOwner {
        session_id: owner_session.session.session_id,
        role_id: owner_session.session.role_id,
        operation: GitPromptOperation::Clone,
        project_id: None,
        target: Some(String::from("git@github.com:org/repo.git")),
    };
    let cancel = CancellationToken::new();
    let guard = broker.begin_operation(owner, &cancel)?;
    let exec_ctx = guard.exec_context();

    assert_eq!(
        fs::metadata(&exec_ctx.socket_path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&exec_ctx.token_file)?.permissions().mode() & 0o777,
        0o600
    );

    let approve_out = dir.path.join("approve.out");
    let mut approve_child = spawn_askpass_child(
        &exec_ctx,
        GITHUB_ED25519_PROMPT,
        Some("confirm"),
        &approve_out,
    )?;
    let prompt_id = wait_for_prompt_id(&broker, &owner_session).await?;
    assert_unauthorized_cannot_access(&broker, &other_admin_session, &prompt_id);
    assert_unauthorized_cannot_access(&broker, &revoked_owner_session, &prompt_id);

    let prompts = broker.list_prompts(&owner_session);
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0].kind,
        GitPromptKind::HostKeyConfirm {
            host: Some(String::from("github.com (74.161.57.176)")),
            key_type: Some(String::from("ED25519")),
            fingerprint: Some(String::from(
                "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s"
            )),
        }
    );
    let response = broker.respond(
        &owner_session,
        &prompt_id,
        GitPromptRespondRequest {
            action: GitPromptRespondActionWire::Submit,
            value: None,
        },
    )?;
    assert_eq!(response.action, GitPromptRespondActionWire::Submit);
    assert!(
        tokio::task::spawn_blocking(move || approve_child.wait())
            .await??
            .success()
    );
    assert_eq!(fs::read_to_string(&approve_out)?, "yes\n");
    assert!(!guard.was_cancelled_by_user());
    assert!(bus.snapshot().contains(&ChangeSignal::scoped(
        ChangeTopic::GitPrompts,
        ChangeScope::AuthSession(owner_session.session.session_id),
    )));
    drop(guard);
    Ok(())
}

#[tokio::test]
async fn end_to_end_child_process_cancel_and_cleanup() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("git-prompt-e2e-cancel")?;
    let bus = Arc::new(RecordingBus::default());
    let broker = Arc::new(GitPromptBroker::new(
        dir.path.clone(),
        Arc::clone(&bus) as Arc<dyn ChangeBus>,
    ));
    let owner_session = make_session(
        12,
        1,
        vec![(Permission::ProjectsCreate, PermissionScope::Global)],
    )?;
    let owner = GitPromptOwner {
        session_id: owner_session.session.session_id,
        role_id: owner_session.session.role_id,
        operation: GitPromptOperation::Clone,
        project_id: None,
        target: None,
    };
    let cancel = CancellationToken::new();
    let guard = broker.begin_operation(owner, &cancel)?;
    let exec_ctx = guard.exec_context();

    let cancel_out = dir.path.join("cancel.out");
    let mut cancel_child = spawn_askpass_child(
        &exec_ctx,
        "Enter passphrase for key '/root/.ssh/id_ed25519':",
        None,
        &cancel_out,
    )?;
    let prompt_id = wait_for_prompt_id(&broker, &owner_session).await?;
    let cancel_resp = broker.respond(
        &owner_session,
        &prompt_id,
        GitPromptRespondRequest {
            action: GitPromptRespondActionWire::Cancel,
            value: None,
        },
    )?;
    assert_eq!(cancel_resp.action, GitPromptRespondActionWire::Cancel);
    assert!(
        !tokio::task::spawn_blocking(move || cancel_child.wait())
            .await??
            .success()
    );
    assert!(!cancel_out.exists());
    assert!(guard.was_cancelled_by_user());

    let (socket_path, token_file) = (exec_ctx.socket_path, exec_ctx.token_file);
    drop(guard);
    assert!(!socket_path.exists());
    assert!(!token_file.exists());
    Ok(())
}

#[tokio::test]
async fn project_scoped_sync_prompt_validates_permission_and_values() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("git-prompt-project-scope")?;
    let bus = Arc::new(RecordingBus::default());
    let broker = Arc::new(GitPromptBroker::new(
        dir.path.clone(),
        Arc::clone(&bus) as Arc<dyn ChangeBus>,
    ));
    let project_one = ProjectId::new("proj-1");
    let project_two = ProjectId::new("proj-2");

    let session_p1 = make_session(
        101,
        5,
        vec![(
            Permission::ProjectWorktreesWrite,
            PermissionScope::Project(project_one.clone()),
        )],
    )?;
    let session_p2_same_id = make_session(
        101,
        5,
        vec![(
            Permission::ProjectWorktreesWrite,
            PermissionScope::Project(project_two),
        )],
    )?;

    let owner = GitPromptOwner {
        session_id: session_p1.session.session_id,
        role_id: session_p1.session.role_id,
        operation: GitPromptOperation::Fetch,
        project_id: Some(project_one),
        target: None,
    };
    let cancel = CancellationToken::new();
    let guard = broker.begin_operation(owner, &cancel)?;
    let exec_ctx = guard.exec_context();

    let (socket_path, token_file) = (exec_ctx.socket_path.clone(), exec_ctx.token_file.clone());
    let client_handle = thread::spawn(move || {
        let mut out = Vec::new();
        let res = run_askpass_client(
            &socket_path,
            &token_file,
            "Enter passphrase for key '/root/.ssh/id_ed25519':",
            None,
            &mut out,
        );
        (res, out)
    });

    let prompt_id = wait_for_prompt_id(&broker, &session_p1).await?;
    assert_unauthorized_cannot_access(&broker, &session_p2_same_id, &prompt_id);
    assert_eq!(
        broker.respond(
            &session_p1,
            &prompt_id,
            GitPromptRespondRequest {
                action: GitPromptRespondActionWire::Submit,
                value: Some(String::new()),
            },
        ),
        Err(GitPromptRespondError::EmptyValue)
    );
    assert_eq!(
        broker.respond(
            &session_p1,
            &prompt_id,
            GitPromptRespondRequest {
                action: GitPromptRespondActionWire::Submit,
                value: Some(String::from("line1\nline2")),
            },
        ),
        Err(GitPromptRespondError::InvalidControlChar)
    );

    let ok = broker.respond(
        &session_p1,
        &prompt_id,
        GitPromptRespondRequest {
            action: GitPromptRespondActionWire::Submit,
            value: Some(String::from("my-passphrase")),
        },
    )?;
    assert_eq!(ok.action, GitPromptRespondActionWire::Submit);

    let (client_result, output_bytes) = tokio::task::spawn_blocking(move || client_handle.join())
        .await?
        .map_err(|_| std::io::Error::other("askpass client thread panicked"))?;
    assert!(client_result?);
    assert_eq!(output_bytes, b"my-passphrase\n");
    drop(guard);
    Ok(())
}

#[tokio::test]
async fn wrong_token_is_rejected_without_creating_prompt() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("git-prompt-bad-token")?;
    let bus = Arc::new(RecordingBus::default());
    let broker = Arc::new(GitPromptBroker::new(
        dir.path.clone(),
        Arc::clone(&bus) as Arc<dyn ChangeBus>,
    ));
    let session = make_session(
        11,
        1,
        vec![(Permission::ProjectsCreate, PermissionScope::Global)],
    )?;
    let owner = GitPromptOwner {
        session_id: session.session.session_id,
        role_id: session.session.role_id,
        operation: GitPromptOperation::Clone,
        project_id: None,
        target: None,
    };
    let cancel = CancellationToken::new();
    let guard = broker.begin_operation(owner, &cancel)?;
    let bad_token_file = dir.path.join("wrong.tok");
    fs::write(&bad_token_file, "00000000000000000000000000000000")?;

    let socket_path = guard.exec_context().socket_path.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        run_askpass_client(&socket_path, &bad_token_file, "Password:", None, &mut out)
    })
    .await?;
    assert!(result.is_err());
    assert!(broker.list_prompts(&session).is_empty());
    drop(guard);
    Ok(())
}
