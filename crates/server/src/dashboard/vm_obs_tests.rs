// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use beamshift_contracts::{ConversationKindWire, HarnessId};
use beamshift_core::ledger::{ConversationKind, LedgerStore, ReasoningEffort};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use super::{
    RawHostProc, RawVmHostData, SerialDiagnostics, VmAssembleInputs, VmCpuTracker,
    assemble_vm_records, collect_vm_conversation_ids,
};
use crate::guest_credentials::GuestCredentials;
use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};
use crate::vm_files::TelemetryProbeOutcome;
use crate::vms::RunningVmRecord;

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
        drop(fs::remove_dir_all(&self.path));
    }
}

fn empty_raw_host(canonical_project_path: Option<PathBuf>) -> RawVmHostData {
    RawVmHostData {
        sampled_at: Instant::now(),
        proc_info: RawHostProc::empty(),
        serial: SerialDiagnostics::empty(),
        handed_off: true,
        voidport_alive: true,
        canonical_project_path,
    }
}

fn sample_running_vm(id: &str, project_path: Option<PathBuf>) -> RunningVmRecord {
    RunningVmRecord {
        id: id.to_owned(),
        pid: Some(1234),
        launcher: None,
        entrypoint: Some(String::from("claude")),
        project_path: project_path.map(|path| path.to_string_lossy().into_owned()),
        vm_dir: None,
        file_server: None,
        voidport_namespace: None,
        voidport_control: None,
        uptime_secs: Some(60),
        scratch: None,
    }
}

async fn create_test_mcp_broker(
    dir: &TempDirGuard,
    store: &Arc<SqliteStore>,
) -> Result<(Arc<GuestCredentials>, McpTokenBroker), Box<dyn std::error::Error>> {
    let guest_credentials =
        Arc::new(GuestCredentials::start(dir.path.join("guest-credentials")).await?);
    let signing_key = load_or_create_signing_key(&dir.path)?;
    let broker = McpTokenBroker::new(
        String::from("http://127.0.0.1:0/mcp"),
        signing_key,
        guest_credentials.handle(),
    )
    .with_store(Arc::clone(store));
    Ok((guest_credentials, broker))
}

#[tokio::test]
async fn pm_vm_in_manager_workspaces_resolves_project_and_manager_role()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-vm-obs-pm")?;
    let store = Arc::new(SqliteStore::open(&dir.path.join("data"))?);
    let project_root = dir.path.join("repo-alpha");
    fs::create_dir_all(&project_root)?;
    let project_id = ProjectId::new("proj-alpha");
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Alpha App"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let pm_conv = store.create_conversation(&project_id)?;

    let workspaces_root = dir.path.join("manager-workspaces");
    let pm_workspace = workspaces_root.join(format!("conv-{}", pm_conv.id.as_i64()));
    fs::create_dir_all(&pm_workspace)?;

    let (creds, mcp_auth) = create_test_mcp_broker(&dir, &store).await?;

    let tracked_record = sample_running_vm("vm-pm-tracked", Some(pm_workspace.clone()));
    let path_only_record = sample_running_vm("vm-pm-path-only", Some(pm_workspace.clone()));
    let orphan_workspace = workspaces_root.join("conv-999999");
    fs::create_dir_all(&orphan_workspace)?;
    let orphan_record = sample_running_vm("vm-pm-orphan", Some(orphan_workspace.clone()));

    let records = vec![tracked_record, path_only_record, orphan_record];
    let vm_conversations = HashMap::from([(String::from("vm-pm-tracked"), pm_conv.id.as_i64())]);
    let conv_ids = collect_vm_conversation_ids(&records, &vm_conversations, &workspaces_root);
    let conversation_metadata = store.load_vm_conversation_metadata(&conv_ids)?;

    let owned_vm_ids = HashSet::new();
    let mut cpu_tracker = VmCpuTracker::default();
    let assembled = assemble_vm_records(
        VmAssembleInputs {
            records,
            host_data: vec![
                empty_raw_host(Some(pm_workspace.clone())),
                empty_raw_host(Some(pm_workspace)),
                empty_raw_host(Some(orphan_workspace)),
            ],
            probes: vec![
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
            ],
            projects: &[project],
            worktrees: &[],
            tabs: &[],
            owned_vm_ids: &owned_vm_ids,
            vm_conversations: &vm_conversations,
            conversation_metadata: &conversation_metadata,
            workspaces_root: &workspaces_root,
            mcp_auth: &mcp_auth,
        },
        &mut cpu_tracker,
    );

    assert_eq!(assembled.len(), 3);

    for record in &assembled[..2] {
        assert_eq!(record.project_id.as_deref(), Some("proj-alpha"));
        assert_eq!(record.project_name.as_deref(), Some("Alpha App"));
        assert_eq!(record.branch, None);
        assert_eq!(record.scratch_name, None);
        assert_eq!(record.conversation_id, Some(pm_conv.id.as_i64()));
        assert_eq!(
            record.conversation_kind,
            Some(ConversationKindWire::Manager)
        );
        assert_eq!(record.parent_conversation_id, None);
        assert_eq!(record.parent_conversation_kind, None);
        assert_eq!(record.subagent_id, None);
        assert!(record.is_headless);
    }

    let orphan = &assembled[2];
    assert_eq!(orphan.project_id, None);
    assert_eq!(orphan.project_name, None);
    assert_eq!(orphan.conversation_id, None);
    assert_eq!(orphan.conversation_kind, None);
    assert!(orphan.is_headless);

    drop(creds);
    Ok(())
}

fn spawn_test_subagent(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_conversation_id: beamshift_core::ledger::ConversationId,
    role: &str,
) -> Result<beamshift_core::subagent::SubagentRun, Box<dyn std::error::Error>> {
    let harness: HarnessId = "claude".parse()?;
    Ok(store.create_subagent(&NewSubagentRun {
        parent_conversation_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: role.to_owned(),
        task_prompt: format!("Run {role}"),
        workspace_subdir: String::new(),
        harness,
        model: String::from("claude-sonnet-4-6"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?)
}

fn assert_subagent_record(
    record: &beamshift_contracts::VmObservabilityRecord,
    expected_branch: Option<&str>,
    expected_conv_id: i64,
    expected_parent_id: i64,
    expected_parent_kind: ConversationKindWire,
    expected_subagent_id: i64,
) {
    assert_eq!(record.project_id.as_deref(), Some("proj-beta"));
    assert_eq!(record.project_name.as_deref(), Some("Beta Service"));
    assert_eq!(record.branch.as_deref(), expected_branch);
    assert_eq!(record.conversation_id, Some(expected_conv_id));
    assert_eq!(
        record.conversation_kind,
        Some(ConversationKindWire::Subagent)
    );
    assert_eq!(record.parent_conversation_id, Some(expected_parent_id));
    assert_eq!(record.parent_conversation_kind, Some(expected_parent_kind));
    assert_eq!(record.subagent_id, Some(expected_subagent_id));
}

fn assert_coding_record(
    record: &beamshift_contracts::VmObservabilityRecord,
    expected_branch: Option<&str>,
    expected_conv_id: i64,
) {
    assert_eq!(record.project_id.as_deref(), Some("proj-beta"));
    assert_eq!(record.project_name.as_deref(), Some("Beta Service"));
    assert_eq!(record.branch.as_deref(), expected_branch);
    assert_eq!(record.conversation_id, Some(expected_conv_id));
    assert_eq!(record.conversation_kind, Some(ConversationKindWire::Coding));
    assert_eq!(record.parent_conversation_id, None);
    assert_eq!(record.parent_conversation_kind, None);
    assert_eq!(record.subagent_id, None);
}

#[tokio::test]
async fn subagent_vms_resolve_project_branch_and_parent_conversation()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-vm-obs-subagent")?;
    let store = Arc::new(SqliteStore::open(&dir.path.join("data"))?);
    let project_root = dir.path.join("repo-beta");
    let worktree_root = dir.path.join("repo-beta-wt");
    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&worktree_root)?;

    let project_id = ProjectId::new("proj-beta");
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Beta Service"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let worktree = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-feature"),
        project_id: project_id.clone(),
        name: String::from("feature"),
        branch: Some(String::from("feat/vm-identity")),
        path: worktree_root.to_string_lossy().into_owned(),
        is_primary: false,
    })?;

    let pm_conv = store.create_conversation(&project_id)?;
    let coding_conv = store.create_conversation_for_kind(
        &project_id,
        ConversationKind::Coding,
        Some(&worktree.id),
    )?;
    let pm_subagent = spawn_test_subagent(&store, &project_id, pm_conv.id, "researcher")?;
    let coding_subagent = spawn_test_subagent(&store, &project_id, coding_conv.id, "implementer")?;

    let workspaces_root = dir.path.join("manager-workspaces");
    fs::create_dir_all(&workspaces_root)?;
    let (creds, mcp_auth) = create_test_mcp_broker(&dir, &store).await?;

    let records = vec![
        sample_running_vm("vm-sub-pm", None),
        sample_running_vm("vm-sub-coding", None),
        sample_running_vm("vm-coding", None),
    ];
    let vm_conversations = HashMap::from([
        (
            String::from("vm-sub-pm"),
            pm_subagent.ledger_conversation_id.as_i64(),
        ),
        (
            String::from("vm-sub-coding"),
            coding_subagent.ledger_conversation_id.as_i64(),
        ),
        (String::from("vm-coding"), coding_conv.id.as_i64()),
    ]);
    let conv_ids = collect_vm_conversation_ids(&records, &vm_conversations, &workspaces_root);
    let conversation_metadata = store.load_vm_conversation_metadata(&conv_ids)?;

    let mut cpu_tracker = VmCpuTracker::default();
    let assembled = assemble_vm_records(
        VmAssembleInputs {
            records,
            host_data: vec![
                empty_raw_host(None),
                empty_raw_host(None),
                empty_raw_host(None),
            ],
            probes: vec![
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
            ],
            projects: &[project],
            worktrees: &[worktree],
            tabs: &[],
            owned_vm_ids: &HashSet::new(),
            vm_conversations: &vm_conversations,
            conversation_metadata: &conversation_metadata,
            workspaces_root: &workspaces_root,
            mcp_auth: &mcp_auth,
        },
        &mut cpu_tracker,
    );

    assert_eq!(assembled.len(), 3);
    assert_subagent_record(
        &assembled[0],
        None,
        pm_subagent.ledger_conversation_id.as_i64(),
        pm_conv.id.as_i64(),
        ConversationKindWire::Manager,
        pm_subagent.id.as_i64(),
    );
    assert_subagent_record(
        &assembled[1],
        Some("feat/vm-identity"),
        coding_subagent.ledger_conversation_id.as_i64(),
        coding_conv.id.as_i64(),
        ConversationKindWire::Coding,
        coding_subagent.id.as_i64(),
    );
    assert_coding_record(
        &assembled[2],
        Some("feat/vm-identity"),
        coding_conv.id.as_i64(),
    );

    drop(creds);
    Ok(())
}

#[tokio::test]
async fn structural_headless_classification_marks_isolation_artifacts_and_owned_vms_without_entrypoint()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-vm-obs-headless")?;
    let store = Arc::new(SqliteStore::open(&dir.path.join("data"))?);
    let project_root = dir.path.join("repo-gamma");
    fs::create_dir_all(&project_root)?;
    let project_id = ProjectId::new("proj-gamma");
    let project = store.create_project(&NewProject {
        id: project_id,
        name: String::from("Gamma Repo"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;

    let workspaces_root = dir.path.join("manager-workspaces");
    fs::create_dir_all(&workspaces_root)?;
    let isolated_vm_dir = dir.path.join("vm-isolated-dir");
    let terminal_vm_dir = dir.path.join("vm-terminal-dir");
    fs::create_dir_all(isolated_vm_dir.join("data"))?;
    fs::create_dir_all(terminal_vm_dir.join("data"))?;
    fs::write(isolated_vm_dir.join("data").join("codex-config.toml"), "")?;

    let (creds, mcp_auth) = create_test_mcp_broker(&dir, &store).await?;

    let mut isolated_headless = sample_running_vm("vm-isolated-race", Some(project_root.clone()));
    isolated_headless.entrypoint = None;
    isolated_headless.vm_dir = Some(isolated_vm_dir);

    let mut owned_headless = sample_running_vm("vm-owned-race", Some(project_root.clone()));
    owned_headless.entrypoint = None;

    let mut terminal_shell = sample_running_vm("vm-terminal-shell", Some(project_root.clone()));
    terminal_shell.entrypoint = None;
    terminal_shell.vm_dir = Some(terminal_vm_dir);

    let owned_vm_ids = HashSet::from([String::from("vm-owned-race")]);
    let vm_conversations = HashMap::new();
    let conversation_metadata = HashMap::new();
    let mut cpu_tracker = VmCpuTracker::default();
    let assembled = assemble_vm_records(
        VmAssembleInputs {
            records: vec![isolated_headless, owned_headless, terminal_shell],
            host_data: vec![
                empty_raw_host(Some(project_root.clone())),
                empty_raw_host(Some(project_root.clone())),
                empty_raw_host(Some(project_root)),
            ],
            probes: vec![
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
                TelemetryProbeOutcome::NotConnected,
            ],
            projects: &[project],
            worktrees: &[],
            tabs: &[],
            owned_vm_ids: &owned_vm_ids,
            vm_conversations: &vm_conversations,
            conversation_metadata: &conversation_metadata,
            workspaces_root: &workspaces_root,
            mcp_auth: &mcp_auth,
        },
        &mut cpu_tracker,
    );

    assert_eq!(assembled.len(), 3);
    assert!(assembled[0].is_headless);
    assert!(assembled[1].is_headless);
    assert!(!assembled[2].is_headless);

    drop(creds);
    Ok(())
}
