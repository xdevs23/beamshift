// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use beamshift_contracts::{AgentSessionStatusWire, HarnessId, HeadlessSessionSummary};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{
    Conversation, ConversationId, ConversationKind, ConversationSummary, LedgerStore,
};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeStore;
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::error;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::manager_records::stored_config_to_conversation_config;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagedVmSnapshot;
use crate::routes::ServerContext;
use crate::scratch;
use crate::scratch_cleanup::load_project_roots;
use crate::task_sessions::resolve_project_conversation_task_links;
use crate::vms;

pub async fn list_headless_sessions(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<Vec<HeadlessSessionSummary>>, ApiError> {
    let vm_snapshots = context.manager_vms.live_vm_snapshots().await;
    let store = Arc::clone(&context.store);
    let manager_runner = Arc::clone(&context.manager_runner);
    let permissions = Arc::clone(&session.permissions);

    let result = task::spawn_blocking(move || {
        let sessions = collect_headless_sessions(&store, &manager_runner, &vm_snapshots)?;
        Ok::<_, ApiError>(
            sessions
                .into_iter()
                .filter(|item| match item.project_id.as_ref() {
                    Some(project_id) => permissions
                        .allows_project(Permission::ProjectVmRead, &ProjectId::new(project_id)),
                    None => permissions.allows_untargeted(Permission::HostScratchUse),
                })
                .collect(),
        )
    })
    .await;
    let sessions = match result {
        Ok(sessions) => sessions?,
        Err(err) => {
            error!(error = %err, "headless session listing task failed");
            return Err(ApiError::internal("headless session listing task failed"));
        }
    };

    Ok(Json(sessions))
}

pub(crate) struct ConversationRuntimeMetadata {
    pub title: Option<String>,
    pub harness: Option<HarnessId>,
    pub model: Option<String>,
    pub worktree_branch: Option<String>,
    pub status: AgentSessionStatusWire,
    pub updated_at: i64,
}

pub(crate) struct ConversationMetadataLoader<'a> {
    store: &'a SqliteStore,
    manager_runner: &'a ManagerRunner,
    summaries: HashMap<(ProjectId, ConversationKind), HashMap<ConversationId, ConversationSummary>>,
    scratch_summaries: Option<HashMap<ConversationId, ConversationSummary>>,
}

impl<'a> ConversationMetadataLoader<'a> {
    pub(crate) fn new(store: &'a SqliteStore, manager_runner: &'a ManagerRunner) -> Self {
        Self {
            store,
            manager_runner,
            summaries: HashMap::new(),
            scratch_summaries: None,
        }
    }

    fn summary_for(
        &mut self,
        project_id: Option<&ProjectId>,
        kind: ConversationKind,
        conv_id: ConversationId,
    ) -> Result<Option<ConversationSummary>, ApiError> {
        let Some(project_id) = project_id else {
            if kind != ConversationKind::Scratch {
                return Ok(None);
            }
            let summaries = match &mut self.scratch_summaries {
                Some(loaded) => loaded,
                slot @ None => {
                    let loaded: HashMap<ConversationId, ConversationSummary> = self
                        .store
                        .list_scratch_conversation_summaries()
                        .map_err(ApiError::from_store)?
                        .into_iter()
                        .map(|(summary, _)| (summary.conversation_id, summary))
                        .collect();
                    slot.insert(loaded)
                }
            };
            return Ok(summaries.get(&conv_id).cloned());
        };
        let project_summaries = match self.summaries.entry((project_id.clone(), kind)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(slot) => {
                let loaded: HashMap<ConversationId, ConversationSummary> = self
                    .store
                    .list_conversation_summaries_by_kind(project_id, kind)
                    .map_err(ApiError::from_store)?
                    .into_iter()
                    .map(|summary| (summary.conversation_id, summary))
                    .collect();
                slot.insert(loaded)
            }
        };
        Ok(project_summaries.get(&conv_id).cloned())
    }

    pub(crate) fn load(
        &mut self,
        conv: &Conversation,
        vm_snapshot: Option<&ManagedVmSnapshot>,
    ) -> Result<ConversationRuntimeMetadata, ApiError> {
        let summary = self.summary_for(conv.project_id.as_ref(), conv.kind, conv.id)?;
        let latest_config = self
            .store
            .latest_conversation_config(conv.id)
            .map_err(ApiError::from_store)?
            .and_then(stored_config_to_conversation_config);
        let session_record = self
            .store
            .get_manager_session(conv.id)
            .map_err(ApiError::from_store)?;

        let (config_harness, model) = match latest_config {
            Some(cfg) => {
                let trimmed = cfg.model.trim();
                let model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                (Some(cfg.harness), model)
            }
            None => (None, None),
        };
        let harness =
            config_harness.or_else(|| session_record.as_ref().map(|record| record.harness.clone()));

        let worktree_branch = match conv.worktree_id.as_ref() {
            Some(worktree_id) => self
                .store
                .get_worktree(worktree_id)
                .map_err(ApiError::from_store)?
                .and_then(|worktree| worktree.branch),
            None => None,
        };

        let status = if vm_snapshot.is_some_and(|vm| vm.booting) {
            AgentSessionStatusWire::Booting
        } else if self.manager_runner.is_busy(conv.id) {
            AgentSessionStatusWire::Running
        } else {
            AgentSessionStatusWire::Idle
        };

        let mut updated_at = summary
            .as_ref()
            .map_or(conv.created_at, |item| item.last_activity_at);
        if let Some(record) = session_record.as_ref() {
            updated_at = updated_at.max(record.updated_at);
        }

        Ok(ConversationRuntimeMetadata {
            title: summary.and_then(|item| item.title),
            harness,
            model,
            worktree_branch,
            status,
            updated_at,
        })
    }
}

struct HeadlessSessionCollector<'a> {
    metadata: ConversationMetadataLoader<'a>,
    vm_uptimes: HashMap<String, u64>,
    task_links: HashMap<ProjectId, HashMap<ConversationId, (i64, String)>>,
}

impl<'a> HeadlessSessionCollector<'a> {
    fn new(
        store: &'a SqliteStore,
        manager_runner: &'a ManagerRunner,
        vm_uptimes: HashMap<String, u64>,
    ) -> Self {
        Self {
            metadata: ConversationMetadataLoader::new(store, manager_runner),
            vm_uptimes,
            task_links: HashMap::new(),
        }
    }

    fn task_link_for(
        &mut self,
        project_id: Option<&ProjectId>,
        conv_id: ConversationId,
    ) -> Result<Option<(i64, String)>, ApiError> {
        let Some(pid) = project_id else {
            return Ok(None);
        };
        let project_links = match self.task_links.entry(pid.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(slot) => {
                let loaded = resolve_project_conversation_task_links(self.metadata.store, pid)?;
                slot.insert(loaded)
            }
        };
        Ok(project_links.get(&conv_id).cloned())
    }

    fn build_summary(
        &mut self,
        conv: Conversation,
        vm_snapshot: Option<&ManagedVmSnapshot>,
    ) -> Result<HeadlessSessionSummary, ApiError> {
        let meta = self.metadata.load(&conv, vm_snapshot)?;
        let uptime_secs = vm_snapshot
            .and_then(|vm| vm.vm_id.as_ref())
            .and_then(|vm_id| self.vm_uptimes.get(vm_id.as_str()).copied())
            .or_else(|| vm_snapshot.map(|vm| vm.started_at.elapsed().as_secs()));

        let scratch_summary = if conv.kind == ConversationKind::Scratch {
            self.metadata
                .store
                .get_scratch_session(conv.id)
                .map_err(ApiError::from_store)?
                .as_ref()
                .and_then(scratch::summarize_scratch_session)
        } else {
            None
        };
        let (task_id, task_key) = if conv.kind == ConversationKind::Coding {
            match self.task_link_for(conv.project_id.as_ref(), conv.id)? {
                Some((id, key)) => (Some(id), Some(key)),
                None => (None, None),
            }
        } else {
            (None, None)
        };

        Ok(HeadlessSessionSummary {
            conversation_id: conv.id.as_i64(),
            project_id: conv.project_id.map(ProjectId::into_inner),
            scratch: scratch_summary,
            title: meta.title,
            harness: meta.harness,
            worktree_branch: meta.worktree_branch,
            task_id,
            task_key,
            status: meta.status,
            uptime_secs,
            updated_at: meta.updated_at,
        })
    }
}

fn collect_headless_sessions(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
) -> Result<Vec<HeadlessSessionSummary>, ApiError> {
    let active_conversations: Vec<Conversation> = store
        .list_all_conversations()
        .map_err(ApiError::from_store)?
        .into_iter()
        .filter(|conv| {
            matches!(
                conv.kind,
                ConversationKind::Coding | ConversationKind::Scratch
            ) && (vm_snapshots.contains_key(&conv.id) || manager_runner.is_busy(conv.id))
        })
        .collect();

    if active_conversations.is_empty() {
        return Ok(Vec::new());
    }

    let vm_uptimes = load_vm_uptimes_if_needed(store, &active_conversations, vm_snapshots)?;
    let mut collector = HeadlessSessionCollector::new(store, manager_runner, vm_uptimes);
    let mut sessions = Vec::with_capacity(active_conversations.len());

    for conv in active_conversations {
        let vm_snapshot = vm_snapshots.get(&conv.id);
        sessions.push(collector.build_summary(conv, vm_snapshot)?);
    }

    sessions.sort_by_key(|session| session.conversation_id);
    Ok(sessions)
}

fn load_vm_uptimes_if_needed(
    store: &SqliteStore,
    conversations: &[Conversation],
    vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
) -> Result<HashMap<String, u64>, ApiError> {
    let needs_registry = conversations.iter().any(|conv| {
        vm_snapshots
            .get(&conv.id)
            .and_then(|vm| vm.vm_id.as_ref())
            .is_some()
    });
    if !needs_registry {
        return Ok(HashMap::new());
    }
    let project_roots = load_project_roots(store).map_err(ApiError::from_store)?;
    Ok(vms::discover_running_vm_records(&project_roots)
        .into_iter()
        .filter_map(|record| record.uptime_secs.map(|secs| (record.id, secs)))
        .collect())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use axum::extract::State;
    use beamshift_contracts::{AgentSessionStatusWire, HarnessId};
    use beamshift_core::ledger::{
        BlockPayload, Conversation, ConversationKind, LedgerStore, NewBlock, ReasoningEffort,
        TitleSource, TitleWriteGuard, TitleWriteOutcome,
    };
    use beamshift_core::manager_session::VmId;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    use super::list_headless_sessions;
    use crate::api::tests::{ApiTestError, StopVmRouteFixture};
    use crate::manager_vm::test_support::{
        insert_booting_vm, insert_evicting_vm, insert_tracked_vm_with_id,
    };

    fn config_block(harness: &str) -> NewBlock {
        NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: harness.to_owned(),
            model: String::from("test-model"),
            reasoning_effort: ReasoningEffort::Medium,
        })
    }

    fn create_test_project(
        fixture: &StopVmRouteFixture,
        id: &str,
        name: &str,
        dir_name: &str,
        source_kind: ProjectSourceKind,
    ) -> Result<ProjectId, ApiTestError> {
        let project_id = ProjectId::new(id);
        let root = fixture.dir.path.join(dir_name);
        fs::create_dir_all(&root)?;
        let project = fixture.context.store.create_project(&NewProject {
            id: project_id.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        Ok(project_id)
    }

    fn create_conversation_with_harness(
        fixture: &StopVmRouteFixture,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        harness: &str,
    ) -> Result<Conversation, ApiTestError> {
        let (conv, _) = fixture
            .context
            .store
            .create_conversation_with_blocks_for_kind(
                project_id,
                kind,
                worktree_id,
                &[config_block(harness)],
            )?;
        Ok(conv)
    }

    fn create_test_worktree(
        fixture: &StopVmRouteFixture,
        project_id: &ProjectId,
        id: &str,
        branch: &str,
    ) -> Result<WorktreeId, ApiTestError> {
        let wt_path = fixture.dir.path.join(id);
        fs::create_dir_all(&wt_path)?;
        let worktree = fixture.context.store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new(id),
            project_id: project_id.clone(),
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            path: wt_path.to_string_lossy().into_owned(),
            is_primary: false,
        })?;
        Ok(worktree.id)
    }

    #[tokio::test]
    async fn list_headless_sessions_returns_active_coding_sessions_across_states()
    -> Result<(), ApiTestError> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-headless-active").await?;
        drop(defer_signal);
        let git_project_id = create_test_project(
            &fixture,
            "proj-git",
            "Managed Repo",
            "bare.git",
            ProjectSourceKind::ManagedGit,
        )?;
        let worktree_id = create_test_worktree(&fixture, &git_project_id, "wt-1", "feat/parser")?;
        let local_project_id = create_test_project(
            &fixture,
            "proj-local",
            "Local App",
            "local-app",
            ProjectSourceKind::Local,
        )?;

        let idle_conv = create_conversation_with_harness(
            &fixture,
            &git_project_id,
            ConversationKind::Coding,
            Some(&worktree_id),
            "codex",
        )?;
        let title_outcome = fixture.context.store.append_title_block(
            idle_conv.id,
            Some(&git_project_id),
            "Refactor parser",
            TitleSource::Manual,
            None,
            TitleWriteGuard::Unconditional,
        )?;
        assert!(matches!(title_outcome, TitleWriteOutcome::Written(_)));
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            idle_conv.id,
            VmId::parse("vm-headless-idle")?,
            false,
        )
        .await;

        let booting_conv = create_conversation_with_harness(
            &fixture,
            &local_project_id,
            ConversationKind::Coding,
            None,
            "claude",
        )?;
        insert_booting_vm(&fixture.context.manager_vms, booting_conv.id).await;
        fixture.context.manager_runner.wake(booting_conv.id);

        let running_no_vm_no_harness = fixture.context.store.create_conversation_for_kind(
            &local_project_id,
            ConversationKind::Coding,
            None,
        )?;
        fixture
            .context
            .manager_runner
            .wake(running_no_vm_no_harness.id);

        let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
        let response = list_headless_sessions(owner, State(Arc::clone(&fixture.context)))
            .await?
            .0;
        assert_eq!(response.len(), 3);
        let find = |conv_id: beamshift_core::ledger::ConversationId| {
            response
                .iter()
                .find(|item| item.conversation_id == conv_id.as_i64())
        };
        assert!(find(idle_conv.id).is_some_and(|item| {
            item.project_id.as_deref() == Some("proj-git")
                && item.title.as_deref() == Some("Refactor parser")
                && item.harness.as_ref().map(HarnessId::as_str) == Some("codex")
                && item.worktree_branch.as_deref() == Some("feat/parser")
                && item.status == AgentSessionStatusWire::Idle
                && item.uptime_secs.is_some()
        }));
        assert!(find(booting_conv.id).is_some_and(|item| {
            item.project_id.as_deref() == Some("proj-local")
                && item.title.is_none()
                && item.harness.as_ref().map(HarnessId::as_str) == Some("claude")
                && item.worktree_branch.is_none()
                && item.status == AgentSessionStatusWire::Booting
                && item.uptime_secs.is_some()
        }));
        assert!(find(running_no_vm_no_harness.id).is_some_and(|item| {
            item.project_id.as_deref() == Some("proj-local")
                && item.harness.is_none()
                && item.status == AgentSessionStatusWire::Running
                && item.uptime_secs.is_none()
        }));

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn list_headless_sessions_excludes_manager_inactive_and_evicting_conversations()
    -> Result<(), ApiTestError> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-headless-filter").await?;
        drop(defer_signal);
        let project_id = create_test_project(
            &fixture,
            "proj-filter",
            "Filter Project",
            "project-root",
            ProjectSourceKind::Local,
        )?;

        let manager_running = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Manager,
            None,
            "claude",
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            manager_running.id,
            VmId::parse("vm-pm-running")?,
            true,
        )
        .await;
        fixture.context.manager_runner.wake(manager_running.id);

        let manager_idle = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Manager,
            None,
            "codex",
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            manager_idle.id,
            VmId::parse("vm-pm-idle")?,
            false,
        )
        .await;

        let inactive_coding = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
        )?;
        assert_eq!(inactive_coding.kind, ConversationKind::Coding);

        let evicting_coding = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
        )?;
        insert_evicting_vm(
            &fixture.context.manager_vms,
            evicting_coding.id,
            VmId::parse("vm-coding-evicting")?,
        )
        .await;
        assert!(
            !fixture
                .context
                .manager_vms
                .live_vm_snapshots()
                .await
                .contains_key(&evicting_coding.id)
        );

        let active_coding = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            active_coding.id,
            VmId::parse("vm-coding-active")?,
            false,
        )
        .await;

        let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
        let response = list_headless_sessions(owner, State(Arc::clone(&fixture.context)))
            .await?
            .0;
        assert_eq!(response.len(), 1);
        assert_eq!(response[0].conversation_id, active_coding.id.as_i64());
        assert_eq!(response[0].status, AgentSessionStatusWire::Idle);

        fixture.shutdown_context().await;
        Ok(())
    }

    fn session_with_single_permission(
        store: &beamshift_store::SqliteStore,
        role_name: &str,
        scope: beamshift_core::access::PermissionScope,
        permission: beamshift_core::access::Permission,
    ) -> Result<super::AuthenticatedSession, ApiTestError> {
        use beamshift_core::access::{AccessStore, AppendPermissionEventSpec, LedgerEventType};

        let role = store.create_role(role_name)?;
        let granted = store.append_permission_event(&AppendPermissionEventSpec {
            role_id: role.id,
            scope,
            permission,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        })?;
        assert_eq!(granted.role_id, role.id);
        Ok(crate::auth_test_support::session_for_role(store, role.id)?)
    }

    #[tokio::test]
    async fn list_headless_sessions_gates_scratch_sessions_on_host_scratch_use()
    -> Result<(), ApiTestError> {
        use beamshift_core::access::{Permission, PermissionScope};

        let (fixture, defer_signal) =
            StopVmRouteFixture::new("beamshift-headless-scratch-rbac").await?;
        drop(defer_signal);
        let project_id = create_test_project(
            &fixture,
            "proj-coding",
            "Coding App",
            "coding-app",
            ProjectSourceKind::Local,
        )?;
        let coding_conv = create_conversation_with_harness(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            coding_conv.id,
            VmId::parse("vm-coding-only")?,
            false,
        )
        .await;

        let scratch_dir = fixture.dir.path.join("scratch-1");
        fs::create_dir_all(&scratch_dir)?;
        let (scratch_conv, _) = fixture.context.store.create_scratch_conversation(
            "scratch-ephemeral-1",
            &scratch_dir.to_string_lossy(),
            &[config_block("pi")],
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            scratch_conv.id,
            VmId::parse("vm-scratch-headless")?,
            false,
        )
        .await;

        let project_only_session = session_with_single_permission(
            &fixture.context.store,
            "project-vm-only",
            PermissionScope::Project(project_id.clone()),
            Permission::ProjectVmRead,
        )?;
        let project_only_list =
            list_headless_sessions(project_only_session, State(Arc::clone(&fixture.context)))
                .await?
                .0;
        assert_eq!(project_only_list.len(), 1);
        assert_eq!(
            project_only_list[0].conversation_id,
            coding_conv.id.as_i64()
        );
        assert_eq!(
            project_only_list[0].project_id.as_deref(),
            Some(project_id.as_str())
        );
        assert!(project_only_list[0].scratch.is_none());

        let scratch_only_session = session_with_single_permission(
            &fixture.context.store,
            "scratch-only",
            PermissionScope::Global,
            Permission::HostScratchUse,
        )?;
        let scratch_only_list =
            list_headless_sessions(scratch_only_session, State(Arc::clone(&fixture.context)))
                .await?
                .0;
        assert_eq!(scratch_only_list.len(), 1);
        assert_eq!(
            scratch_only_list[0].conversation_id,
            scratch_conv.id.as_i64()
        );
        assert_eq!(scratch_only_list[0].project_id, None);
        assert_eq!(
            scratch_only_list[0]
                .scratch
                .as_ref()
                .map(|summary| summary.name.as_str()),
            Some("scratch-ephemeral-1")
        );

        let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
        let owner_list = list_headless_sessions(owner, State(Arc::clone(&fixture.context)))
            .await?
            .0;
        assert_eq!(owner_list.len(), 2);

        fixture.shutdown_context().await;
        Ok(())
    }
}
