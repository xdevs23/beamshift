// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use beamshift_contracts::GitPromptKind;
use beamshift_core::access::{
    AccessLinkId, AuthSessionId, PermissionRegistry, RoleId, fold_role_permissions,
};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::askpass_cli::{ASKPASS_BIN_NAME, is_askpass_arg0};
use super::classify::{classify_prompt, sanitize_prompt_text};
use super::protocol::{AskpassSocketRequest, AskpassSocketResponse, SecretValue};
use super::server::ensure_askpass_symlink;
use super::ssh_cmd::build_interactive_ssh_command;
use crate::git_hardening::{
    ConfigInspectTarget, GitExecWait, GitOutputBounds, HardenedGitExecError, HardeningProfile,
    run_hardened_git_command_cancellable,
};
use crate::ws::{SocketSubject, signal_allowed_for_permissions};

pub(super) const GITHUB_ED25519_PROMPT: &str = "\
The authenticity of host 'github.com (74.161.57.176)' can't be established.\n\
ED25519 key fingerprint is: SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s.\n\
This key is not known by any other names.\n\
Are you sure you want to continue connecting (yes/no/[fingerprint])? ";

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

#[test]
fn classify_github_ed25519_and_other_host_key_variants() {
    assert_eq!(
        classify_prompt(GITHUB_ED25519_PROMPT, Some("confirm")),
        GitPromptKind::HostKeyConfirm {
            host: Some(String::from("github.com (74.161.57.176)")),
            key_type: Some(String::from("ED25519")),
            fingerprint: Some(String::from(
                "SHA256:uNiVztksCsDhcc0u9e8BujQXVUpKZIDTMczCvj3tD2s"
            )),
        }
    );

    let rsa_prompt = "\
The authenticity of host 'git.example.com (198.51.100.4)' can't be established.\n\
RSA key fingerprint is SHA256:AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/abcde.\n\
Are you sure you want to continue connecting (yes/no/[fingerprint])?";
    assert_eq!(
        classify_prompt(rsa_prompt, None),
        GitPromptKind::HostKeyConfirm {
            host: Some(String::from("git.example.com (198.51.100.4)")),
            key_type: Some(String::from("RSA")),
            fingerprint: Some(String::from(
                "SHA256:AbCdEfGhIjKlMnOpQrStUvWxYz0123456789+/abcde"
            )),
        }
    );

    let ecdsa_prompt = "\
The authenticity of host '[git.internal]:2222 (10.0.0.5)' can't be established.\n\
ECDSA key fingerprint is MD5:12:34:56:78:9a:bc:de:f0:12:34:56:78:9a:bc:de:f0.\n\
Are you sure you want to continue connecting (yes/no)?";
    assert_eq!(
        classify_prompt(ecdsa_prompt, Some("confirm")),
        GitPromptKind::HostKeyConfirm {
            host: Some(String::from("[git.internal]:2222 (10.0.0.5)")),
            key_type: Some(String::from("ECDSA")),
            fingerprint: Some(String::from(
                "MD5:12:34:56:78:9a:bc:de:f0:12:34:56:78:9a:bc:de:f0"
            )),
        }
    );
}

#[test]
fn classify_secret_text_confirm_and_redact_credentials() {
    assert_eq!(
        classify_prompt(
            "Enter passphrase for key '/home/user/.ssh/id_ed25519': ",
            None
        ),
        GitPromptKind::Secret
    );
    assert_eq!(
        classify_prompt("Password for 'https://alice@github.com': ", None),
        GitPromptKind::Secret
    );
    assert_eq!(
        classify_prompt("Username for 'https://github.com': ", None),
        GitPromptKind::Text
    );
    assert_eq!(
        classify_prompt("Username for 'https://git.shopping.example': ", None),
        GitPromptKind::Text
    );
    assert_eq!(
        classify_prompt(
            "Confirm user presence for key ED25519-SK SHA256:abc",
            Some("none")
        ),
        GitPromptKind::Notice
    );
    assert_eq!(
        classify_prompt("Proceed with connection?", Some("confirm")),
        GitPromptKind::Confirm
    );
    assert_eq!(
        classify_prompt("Unrecognized prompt:", None),
        GitPromptKind::Secret
    );

    let sanitized = sanitize_prompt_text("Password for 'https://alice:hunter2@github.com': ");
    assert!(!sanitized.contains("hunter2"));
    assert!(sanitized.contains("https://***@github.com"));
}

#[test]
fn debug_formatting_redacts_secrets_and_tokens() {
    let secret = SecretValue::from_string(String::from("very-secret-key"));
    assert!(!format!("{secret:?}").contains("very-secret-key"));
    assert!(!format!("{secret}").contains("very-secret-key"));

    let req = AskpassSocketRequest {
        token: String::from("tok-secret-123"),
        prompt: String::from("Password:"),
        ssh_askpass_prompt: None,
    };
    assert!(!format!("{req:?}").contains("tok-secret-123"));

    let resp = AskpassSocketResponse::Submit {
        value: String::from("pass-secret-456"),
    };
    assert!(!format!("{resp:?}").contains("pass-secret-456"));
}

#[test]
fn interactive_ssh_command_strips_batch_mode_and_preserves_host_policy() {
    let default_cmd = build_interactive_ssh_command(None);
    assert_eq!(default_cmd, "ssh -o BatchMode=no");
    assert!(
        !default_cmd
            .to_ascii_lowercase()
            .contains("stricthostkeychecking")
    );
    assert!(!default_cmd.to_ascii_lowercase().contains("accept-new"));

    let stripped = build_interactive_ssh_command(Some(
        "ssh -i '/tmp/my keys/id_ed25519' -o BatchMode=yes -oBatchMode=yes -p 2222",
    ));
    assert!(stripped.starts_with("ssh -o BatchMode=no "));
    assert!(stripped.contains("'/tmp/my keys/id_ed25519'"));
    assert!(stripped.contains("-p 2222"));
    assert!(
        !stripped
            .to_ascii_lowercase()
            .contains("stricthostkeychecking")
    );
    assert!(!stripped.to_ascii_lowercase().contains("batchmode=yes"));

    let custom_strict = build_interactive_ssh_command(Some("ssh -o StrictHostKeyChecking=yes"));
    assert!(custom_strict.contains("StrictHostKeyChecking=yes"));
    assert!(!custom_strict.contains("StrictHostKeyChecking=ask"));
}

#[test]
fn askpass_arg0_detection_and_symlink_creation() -> Result<(), Box<dyn Error>> {
    assert!(is_askpass_arg0(OsStr::new(ASKPASS_BIN_NAME)));
    assert!(is_askpass_arg0(OsStr::new(
        "/run/beamshift/beamshift-git-askpass"
    )));
    assert!(!is_askpass_arg0(OsStr::new("/usr/bin/beamshift-server")));

    let dir = TempDir::new("git-prompt-symlink")?;
    let link_path = ensure_askpass_symlink(&dir.path)?;
    assert_eq!(link_path.file_name(), Some(OsStr::new(ASKPASS_BIN_NAME)));
    assert_eq!(fs::read_link(&link_path)?, env::current_exe()?);
    Ok(())
}

#[test]
fn ws_git_prompts_signal_is_isolated_to_owning_auth_session() -> Result<(), Box<dyn Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let permissions = fold_role_permissions(&registry, [])?;
    let owner_id = AuthSessionId::new(101)?;
    let role_id = RoleId::new(5)?;
    let link_id = AccessLinkId::new(1)?;
    let signal = ChangeSignal::scoped(ChangeTopic::GitPrompts, ChangeScope::AuthSession(owner_id));
    let subject_owner = SocketSubject {
        auth_session: owner_id,
        role_id,
        link_id,
    };
    let subject_other = SocketSubject {
        auth_session: AuthSessionId::new(999)?,
        role_id,
        link_id,
    };
    assert!(signal_allowed_for_permissions(
        &signal,
        &permissions,
        subject_owner
    ));
    assert!(!signal_allowed_for_permissions(
        &signal,
        &permissions,
        subject_other
    ));
    Ok(())
}

#[tokio::test]
async fn cancellable_git_command_terminates_when_token_cancelled() -> Result<(), Box<dyn Error>> {
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        run_hardened_git_command_cancellable(
            ConfigInspectTarget::None,
            HardeningProfile::Offline,
            &[],
            GitOutputBounds {
                max_stdout_bytes: 1024,
                max_stderr_bytes: 1024,
                allow_stdout_truncation: false,
            },
            GitExecWait::Cancellable(cancel),
            |cmd| cmd.args(["hash-object", "--stdin"]).stdin(Stdio::piped()),
        )
    });
    sleep(Duration::from_millis(30)).await;
    trigger.cancel();
    let outcome = handle.await?;
    assert!(matches!(outcome, Err(HardenedGitExecError::Cancelled)));
    Ok(())
}
