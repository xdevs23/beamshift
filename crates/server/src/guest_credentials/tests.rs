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
    CredentialOwner, GuestCredentialsError, GuestCredentialsHandle, GuestService, SweepScope,
    tokens_equal,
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

    let clip_provisioned = handle
        .provision_host_file(
            GuestService::Clipboard,
            CredentialOwner::Tab(tab_id.clone()),
            b"{\"token\":\"clip\"}".to_vec(),
        )
        .await?;
    let mcp_provisioned = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(conv_id),
            b"{\"token\":\"mcp\"}".to_vec(),
        )
        .await?;
    let disc_provisioned = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Discovery(discovery_id),
            b"{\"token\":\"agentd\"}".to_vec(),
        )
        .await?;
    assert!(clip_provisioned.write_seq < mcp_provisioned.write_seq);
    assert!(mcp_provisioned.write_seq < disc_provisioned.write_seq);

    let clip_path = clip_provisioned.path;
    let mcp_path = mcp_provisioned.path;
    let disc_path = disc_provisioned.path;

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
        )
        .await;
    assert!(matches!(
        strict,
        Err(GuestCredentialsError::VmRuntimeDirMissing { .. })
    ));

    let fallback = handle
        .provision_vm_file(
            GuestService::Agentd,
            missing_vm.clone(),
            b"{\"token\":\"agentd\"}".to_vec(),
        )
        .await?;
    assert!(fallback.path.exists());

    handle
        .revoke_owner(GuestService::Agentd, CredentialOwner::Vm(missing_vm))
        .await;
    assert!(!fallback.path.exists());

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
        .await?
        .path;
    let stale_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::Tab(stale_tab),
            b"stale".to_vec(),
        )
        .await?
        .path;
    let conv_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(active_conv),
            b"conv".to_vec(),
        )
        .await?
        .path;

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
        )
        .await;

    assert!(keep_path.exists());
    assert!(conv_path.exists());
    assert!(unrelated.exists());
    assert!(!stale_path.exists());
    assert!(orphan_conv.exists());

    runner.stop().await?;

    let (restarted, restarted_runner) = GuestCredentialsHandle::spawn(root).await?;
    let adopted = restarted
        .read_host_file(GuestService::Mcp, CredentialOwner::Tab(active_tab))
        .await?;
    assert_eq!(adopted.map(|loaded| loaded.bytes), Some(b"keep".to_vec()));

    restarted
        .sweep_stale(GuestService::Mcp, SweepScope::ManagerOnly)
        .await;
    assert!(keep_path.exists());
    assert!(!conv_path.exists());
    assert!(!orphan_conv.exists());
    assert!(unrelated.exists());

    restarted_runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn legacy_adoption_and_cleanup_preserves_surviving_tabs_and_removes_empty_dirs()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-guest-creds-legacy")?;
    let legacy_clip_dir = temp.path.join(GuestService::Clipboard.legacy_dir_name());
    let legacy_mcp_dir = temp.path.join(GuestService::Mcp.legacy_dir_name());
    let legacy_agentd_dir = temp.path.join(GuestService::Agentd.legacy_dir_name());
    fs::create_dir_all(&legacy_clip_dir)?;
    fs::create_dir_all(&legacy_mcp_dir)?;
    fs::create_dir_all(&legacy_agentd_dir)?;

    let keep_tab = TabId::new("tab-surviving");
    let legacy_keep_clip = legacy_clip_dir.join("tab-tab-surviving.json");
    let legacy_stale_clip = legacy_clip_dir.join("tab-tab-abandoned.json");
    let legacy_stale_mcp_mgr = legacy_mcp_dir.join("manager-14.json");
    let legacy_stale_mcp_tab = legacy_mcp_dir.join("tab-old.json");
    let legacy_stale_agentd = legacy_agentd_dir.join("conv-99.json");
    fs::write(&legacy_keep_clip, b"{\"token\":\"legacy-clip\"}")?;
    fs::write(&legacy_stale_clip, b"{\"token\":\"stale-clip\"}")?;
    fs::write(&legacy_stale_mcp_mgr, b"{\"token\":\"stale-mgr\"}")?;
    fs::write(&legacy_stale_mcp_tab, b"{\"token\":\"stale-tab\"}")?;
    fs::write(&legacy_stale_agentd, b"{\"token\":\"stale-agentd\"}")?;

    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root).await?;

    let adopted = handle
        .read_host_file(
            GuestService::Clipboard,
            CredentialOwner::Tab(keep_tab.clone()),
        )
        .await?;
    assert_eq!(
        adopted.map(|loaded| loaded.bytes),
        Some(b"{\"token\":\"legacy-clip\"}".to_vec())
    );

    let kept_clone = keep_tab.clone();
    handle
        .reconcile_tabs(
            GuestService::Clipboard,
            move || HashSet::from([kept_clone]),
            HashSet::new(),
        )
        .await;
    assert!(legacy_keep_clip.exists());
    assert!(!legacy_stale_clip.exists());
    assert!(legacy_clip_dir.exists());

    handle
        .release_tab_host_file(GuestService::Clipboard, keep_tab)
        .await;
    assert!(!legacy_keep_clip.exists());
    assert!(!legacy_clip_dir.exists());

    handle
        .reconcile_tabs(GuestService::Mcp, HashSet::new, HashSet::new())
        .await;
    assert!(legacy_stale_mcp_mgr.exists());
    assert!(!legacy_stale_mcp_tab.exists());
    assert!(legacy_mcp_dir.exists());

    handle
        .sweep_stale(GuestService::Mcp, SweepScope::ManagerOnly)
        .await;
    assert!(!legacy_stale_mcp_mgr.exists());
    assert!(!legacy_mcp_dir.exists());

    handle
        .sweep_stale(GuestService::Agentd, SweepScope::ManagerOnly)
        .await;
    assert!(!legacy_stale_agentd.exists());
    assert!(!legacy_agentd_dir.exists());

    runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn reconcile_tabs_then_manager_sweep_preserves_kept_tab_files() -> Result<(), Box<dyn Error>>
{
    let temp = TempDirGuard::new("beamshift-guest-creds-mgr-sweep")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root.clone()).await?;

    let keep_tab = TabId::new("tab-keep-after-restart");
    let tab_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::Tab(keep_tab.clone()),
            b"keep-tab".to_vec(),
        )
        .await?
        .path;
    let stale_conv_path = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(ConversationId::new(12)),
            b"stale-conv".to_vec(),
        )
        .await?
        .path;
    runner.stop().await?;

    let legacy_mcp_dir = temp.path.join(GuestService::Mcp.legacy_dir_name());
    fs::create_dir_all(&legacy_mcp_dir)?;
    let stale_legacy_manager = legacy_mcp_dir.join("manager-42.json");
    let stale_new_manager = root.join("mcp").join("manager-99.json");
    fs::write(&stale_legacy_manager, b"legacy-manager")?;
    fs::write(&stale_new_manager, b"new-manager")?;

    let (restarted, restarted_runner) = GuestCredentialsHandle::spawn(root).await?;
    let kept_clone = keep_tab.clone();
    restarted
        .reconcile_tabs(
            GuestService::Mcp,
            move || HashSet::from([kept_clone]),
            HashSet::new(),
        )
        .await;
    assert!(tab_path.exists());
    assert!(stale_conv_path.exists());
    assert!(stale_new_manager.exists());
    assert!(stale_legacy_manager.exists());

    restarted
        .sweep_stale(GuestService::Mcp, SweepScope::ManagerOnly)
        .await;
    assert!(tab_path.exists());
    assert!(!stale_conv_path.exists());
    assert!(!stale_new_manager.exists());
    assert!(!stale_legacy_manager.exists());
    assert!(!legacy_mcp_dir.exists());

    restarted
        .sweep_stale(GuestService::Mcp, SweepScope::TabsAndVms)
        .await;
    assert!(tab_path.exists());

    restarted_runner.stop().await?;
    Ok(())
}

#[tokio::test]
async fn reconcile_tabs_before_adopt_preserves_surviving_conversation_credentials()
-> Result<(), Box<dyn Error>> {
    let temp = TempDirGuard::new("beamshift-guest-creds-restart-adopt")?;
    let root = temp.path.join("guest-credentials");
    let (handle, runner) = GuestCredentialsHandle::spawn(root.clone()).await?;

    let surviving_conv = ConversationId::new(40);
    let dead_conv = ConversationId::new(99);
    let discovery_id = Uuid::new_v4();
    let keep_tab = TabId::new("tab-surviving");

    let agentd_surviving = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::ManagerConversation(surviving_conv),
            b"{\"token\":\"surviving-agentd\"}".to_vec(),
        )
        .await?
        .path;
    let mcp_surviving = handle
        .provision_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(surviving_conv),
            b"{\"token\":\"surviving-mcp\"}".to_vec(),
        )
        .await?
        .path;
    let agentd_dead = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::ManagerConversation(dead_conv),
            b"{\"token\":\"dead-agentd\"}".to_vec(),
        )
        .await?
        .path;
    let agentd_discovery = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Discovery(discovery_id),
            b"{\"token\":\"stale-discovery\"}".to_vec(),
        )
        .await?
        .path;
    let agentd_tab = handle
        .provision_host_file(
            GuestService::Agentd,
            CredentialOwner::Tab(keep_tab.clone()),
            b"{\"token\":\"surviving-tab\"}".to_vec(),
        )
        .await?
        .path;
    runner.stop().await?;

    let (restarted, restarted_runner) = GuestCredentialsHandle::spawn(root).await?;
    let tab_for_reconcile = keep_tab.clone();
    restarted
        .reconcile_tabs(
            GuestService::Agentd,
            move || HashSet::from([tab_for_reconcile]),
            HashSet::new(),
        )
        .await;
    restarted
        .reconcile_tabs(GuestService::Mcp, HashSet::new, HashSet::new())
        .await;

    assert!(agentd_surviving.exists());
    assert!(mcp_surviving.exists());
    assert!(agentd_tab.exists());

    let loaded_agentd = restarted
        .read_host_file(
            GuestService::Agentd,
            CredentialOwner::ManagerConversation(surviving_conv),
        )
        .await?;
    let loaded_mcp = restarted
        .read_host_file(
            GuestService::Mcp,
            CredentialOwner::ManagerConversation(surviving_conv),
        )
        .await?;
    assert_eq!(
        loaded_agentd.map(|loaded| loaded.bytes),
        Some(b"{\"token\":\"surviving-agentd\"}".to_vec())
    );
    assert_eq!(
        loaded_mcp.map(|loaded| loaded.bytes),
        Some(b"{\"token\":\"surviving-mcp\"}".to_vec())
    );

    restarted
        .sweep_stale(GuestService::Agentd, SweepScope::ManagerOnly)
        .await;
    restarted
        .sweep_stale(GuestService::Mcp, SweepScope::ManagerOnly)
        .await;

    assert!(agentd_surviving.exists());
    assert!(mcp_surviving.exists());
    assert!(agentd_tab.exists());
    assert!(!agentd_dead.exists());
    assert!(!agentd_discovery.exists());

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
        .await?
        .path;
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
        .await?
        .path;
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
