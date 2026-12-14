// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use beamshift_core::ledger::ConversationId;
use beamshift_core::terminal::TabId;
use uuid::Uuid;

use super::{
    CredentialOwner, GuestCredentialsError, GuestCredentialsHandle, GuestService, tokens_equal,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up guest credentials test temp dir"
            );
        }
    }
}

#[tokio::test]
async fn provision_creates_private_dirs_and_files_and_revokes_cleanly() -> Result<(), Box<dyn Error>>
{
    let temp = TempDirGuard::new("beamshift-guest-creds-provision")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root.clone()).await?;

    let root_mode = fs::metadata(&root)?.permissions().mode() & 0o777;
    assert_eq!(root_mode, 0o700);
    for service in GuestService::ALL {
        let service_mode = fs::metadata(root.join(service.dir_name()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(service_mode, 0o700);
    }

    let tab_id = TabId::new("tab-alpha");
    let conv_id = ConversationId::new(42);
    let discovery_id = Uuid::new_v4();

    let clip_path = handle
        .provision_host_file(
            GuestService::Clipboard,
            CredentialOwner::Tab(tab_id.clone()),
            b"{\"token\":\"clip\"}".to_vec(),
        )
        .await?;
    let mcp_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(conv_id),
            b"{\"token\":\"mcp\"}".to_vec(),
        )
        .await?;
    let disc_path = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Discovery(discovery_id),
            b"{\"token\":\"agentd\"}".to_vec(),
        )
        .await?;

    for path in [&clip_path, &mcp_path, &disc_path] {
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    handle
        .release_tab_host_file(GuestService::Clipboard, tab_id)
        .await;
    assert!(!clip_path.exists());
    assert!(mcp_path.exists());
    assert!(disc_path.exists());

    handle
        .revoke_owner(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(conv_id),
        )
        .await;
    assert!(!mcp_path.exists());

    handle
        .revoke_owner(
            GuestService::Agentd,
            CredentialOwner::Discovery(discovery_id),
        )
        .await;
    assert!(!disc_path.exists());

    runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn provision_vm_file_respects_fallback_flag() -> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-guest-creds-vm")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root).await?;

    let missing_vm = format!("nonexistent-vm-{}", Uuid::new_v4());
    let strict = handle
        .provision_vm_file(
            GuestService::Mcp,
            missing_vm.clone(),
            b"{\"token\":\"mcp\"}".to_vec(),
            false,
        )
        .await;
    assert!(matches!(
        strict,
        Err(GuestCredentialsError::VmRuntimeDirMissing { .. })
    ));

    let fallback_path = handle
        .provision_vm_file(
            GuestService::Agentd,
            missing_vm.clone(),
            b"{\"token\":\"agentd\"}".to_vec(),
            true,
        )
        .await?;
    assert!(fallback_path.exists());

    handle
        .revoke_owner(GuestService::Agentd, CredentialOwner::Vm(missing_vm))
        .await;
    assert!(!fallback_path.exists());

    runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn reconcile_and_sweep_remove_stale_files_and_preserve_active_and_adopted()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-guest-creds-sweep")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root.clone()).await?;

    let active_tab = TabId::new("tab-keep");
    let stale_tab = TabId::new("tab-stale");
    let active_conv = ConversationId::new(7);

    let keep_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::Tab(active_tab.clone()),
            b"keep".to_vec(),
        )
        .await?;
    let stale_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::Tab(stale_tab),
            b"stale".to_vec(),
        )
        .await?;
    let conv_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(active_conv),
            b"conv".to_vec(),
        )
        .await?;

    let orphan_conv = root.join("mcp").join("conv-999.json");
    let unrelated = root.join("mcp").join("README.txt");
    fs::write(&orphan_conv, b"orphan")?;
    fs::write(&unrelated, b"keep-me")?;

    let kept_tab_clone = active_tab.clone();
    handle
        .reconcile_tabs(
            GuestService::Mcp,
            move || HashSet::from([kept_tab_clone]),
            HashSet::new(),
            false,
        )
        .await;

    assert!(keep_path.exists());
    assert!(conv_path.exists());
    assert!(unrelated.exists());
    assert!(!stale_path.exists());
    assert!(!orphan_conv.exists());

    runner.stop().await?;

    let (restarted, restarted_runner) = GuestCredentialsHandle::spawn(root).await?;
    let adopted = restarted
        .read_host_file(GuestService::Mcp, CredentialOwner::Tab(active_tab), true)
        .await?;
    assert_eq!(adopted, Some(b"keep".to_vec()));

    restarted.sweep_stale(GuestService::Mcp).await;
    assert!(keep_path.exists());
    assert!(!conv_path.exists());
    assert!(unrelated.exists());

    restarted_runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn bind_vm_tracks_launch_file_across_release_and_vm_revocation() -> Result<(), Box<dyn Error>>
{
    let temp = TempDirGuard::new("beamshift-guest-creds-bind")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root).await?;

    let tab_a = TabId::new("tab-a");
    let tab_b = TabId::new("tab-b");
    let vm_id = format!("vm-missing-{}", Uuid::new_v4());

    let launch_a = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Tab(tab_a.clone()),
            b"launch-a".to_vec(),
        )
        .await?;
    handle
        .bind_vm(GuestService::Agentd, tab_a.clone(), vm_id.clone())
        .await;
    assert!(launch_a.exists());

    handle
        .release_tab_host_file(GuestService::Agentd, tab_a)
        .await;
    assert!(!launch_a.exists());

    let launch_b = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Tab(tab_b.clone()),
            b"launch-b".to_vec(),
        )
        .await?;
    handle
        .bind_vm(GuestService::Agentd, tab_b, vm_id.clone())
        .await;
    handle
        .revoke_owner(GuestService::Agentd, CredentialOwner::Vm(vm_id))
        .await;
    assert!(!launch_b.exists());

    runner.stop().await?;
    Ok(())
}

#[test]
fn tokens_equal_compares_exact_matches() {
    assert!(tokens_equal("abc123", "abc123"));
    assert!(!tokens_equal("abc123", "abc124"));
    assert!(!tokens_equal("abc123", "abc12"));
}
