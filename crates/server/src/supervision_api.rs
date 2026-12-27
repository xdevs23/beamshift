// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::header::{CACHE_CONTROL, HeaderName};
use beamshift_contracts::{
    SupervisionAgentDto, SupervisionAgentKindWire, SupervisionResponse, SupervisionSubagentDto,
};
use beamshift_core::access::{EffectiveRolePermissions, Permission};
use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStore};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::error;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::headless_sessions_api::ConversationMetadataLoader;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagedVmSnapshot;
use crate::routes::ServerContext;
use crate::scratch;
use crate::subagent_api::derive_running_subagent_activity;

type SupervisionHttpResponse = ([(HeaderName, HeaderValue); 1], Json<SupervisionResponse>);

pub async fn get_supervision(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<SupervisionHttpResponse, ApiError> {
    let vm_snapshots = context.manager_vms.live_vm_snapshots().await;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let manager_runner = Arc::clone(&context.manager_runner);
    let permissions = Arc::clone(&session.permissions);

    let result = task::spawn_blocking(move || {
        collect_supervision(
            &store,
            &harnesses,
            &manager_runner,
            &vm_snapshots,
            &permissions,
        )
    })
    .await;

    let response = match result {
        Ok(outcome) => outcome?,
        Err(err) => {
            error!(error = %err, "supervision snapshot task failed");
            return Err(ApiError::internal("supervision snapshot task failed"));
        }
    };

    Ok((
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(response),
    ))
}

fn collect_supervision(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    manager_runner: &ManagerRunner,
    vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
    permissions: &EffectiveRolePermissions,
) -> Result<SupervisionResponse, ApiError> {
    let mut running_by_parent: HashMap<ConversationId, Vec<SubagentRun>> = HashMap::new();
    for run in store
        .list_running_subagents()
        .map_err(ApiError::from_store)?
    {
        running_by_parent
            .entry(run.parent_conversation_id)
            .or_default()
            .push(run);
    }

    let eligible = select_eligible_conversations(
        store,
        manager_runner,
        vm_snapshots,
        permissions,
        running_by_parent,
    )?;

    let agents = if eligible.is_empty() {
        Vec::new()
    } else {
        build_agent_dtos(store, harnesses, manager_runner, vm_snapshots, eligible)?
    };

    Ok(SupervisionResponse { agents })
}

fn select_eligible_conversations(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
    permissions: &EffectiveRolePermissions,
    mut running_by_parent: HashMap<ConversationId, Vec<SubagentRun>>,
) -> Result<Vec<(Conversation, Vec<SubagentRun>)>, ApiError> {
    let mut candidate_ids: HashSet<ConversationId> = vm_snapshots.keys().copied().collect();
    candidate_ids.extend(manager_runner.busy_conversation_ids());
    candidate_ids.extend(running_by_parent.keys().copied());

    let mut eligible = Vec::new();
    for conv_id in candidate_ids {
        let Some(conv) = store
            .get_conversation(conv_id)
            .map_err(ApiError::from_store)?
        else {
            continue;
        };
        if !conversation_permitted(&conv, permissions) {
            continue;
        }
        let mut subagents = running_by_parent.remove(&conv.id).unwrap_or_default();
        subagents.retain(|run| conv.project_id.as_ref() == Some(&run.project_id));
        let is_eligible = vm_snapshots.contains_key(&conv.id)
            || manager_runner.is_busy(conv.id)
            || !subagents.is_empty();
        if is_eligible {
            eligible.push((conv, subagents));
        }
    }

    Ok(eligible)
}

fn build_agent_dtos(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    manager_runner: &ManagerRunner,
    vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
    conversations: Vec<(Conversation, Vec<SubagentRun>)>,
) -> Result<Vec<SupervisionAgentDto>, ApiError> {
    let project_names: HashMap<ProjectId, String> = store
        .list_projects()
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(|project| (project.id, project.name))
        .collect();
    let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
    let mut metadata_loader = ConversationMetadataLoader::new(store, manager_runner);
    let mut agents = Vec::with_capacity(conversations.len());

    for (conv, raw_subagents) in conversations {
        let Some(kind) = kind_to_wire(conv.kind) else {
            continue;
        };
        let meta = metadata_loader.load(&conv, vm_snapshots.get(&conv.id))?;
        let scratch_summary = if conv.kind == ConversationKind::Scratch {
            store
                .get_scratch_session(conv.id)
                .map_err(ApiError::from_store)?
                .as_ref()
                .and_then(scratch::summarize_scratch_session)
        } else {
            None
        };
        let project_name = match conv.project_id.as_ref() {
            Some(project_id) => project_names
                .get(project_id)
                .cloned()
                .unwrap_or_else(|| project_id.as_str().to_owned()),
            None => scratch_summary
                .as_ref()
                .map_or_else(|| String::from("Scratch"), |item| item.name.clone()),
        };

        let ordered_subagents = order_running_subagents(raw_subagents);
        let mut running_subagents = Vec::with_capacity(ordered_subagents.len());
        for (run, depth) in ordered_subagents {
            let latest_activity = derive_running_subagent_activity(
                store,
                run.ledger_conversation_id,
                &mcp_schema_prefixes,
            )
            .map_err(ApiError::from_store)?;
            running_subagents.push(SupervisionSubagentDto {
                id: run.id.as_i64(),
                parent_subagent_id: run.parent_subagent_id.map(SubagentId::as_i64),
                depth,
                role: run.role,
                harness: run.harness,
                model: run.model,
                started_at: run.created_at,
                latest_activity,
            });
        }

        agents.push(SupervisionAgentDto {
            conversation_id: conv.id.as_i64(),
            project_id: conv.project_id.map(ProjectId::into_inner),
            project_name,
            scratch: scratch_summary,
            kind,
            title: meta.title,
            harness: meta.harness,
            model: meta.model,
            worktree_branch: meta.worktree_branch,
            status: meta.status,
            updated_at: meta.updated_at,
            running_subagents,
        });
    }

    agents.sort_by(|left, right| {
        right
            .is_active()
            .cmp(&left.is_active())
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| right.conversation_id.cmp(&left.conversation_id))
    });

    Ok(agents)
}

fn order_running_subagents(runs: Vec<SubagentRun>) -> Vec<(SubagentRun, u32)> {
    if runs.is_empty() {
        return Vec::new();
    }

    let running_ids: HashSet<SubagentId> = runs.iter().map(|run| run.id).collect();
    let mut by_id: HashMap<SubagentId, SubagentRun> = HashMap::with_capacity(runs.len());
    let mut roots: Vec<(i64, SubagentId)> = Vec::new();
    let mut children: HashMap<SubagentId, Vec<(i64, SubagentId)>> = HashMap::new();

    for run in runs {
        let key = (run.created_at, run.id);
        match run.parent_subagent_id {
            Some(parent_id) if running_ids.contains(&parent_id) => {
                children.entry(parent_id).or_default().push(key);
            }
            _ => roots.push(key),
        }
        let previous = by_id.insert(run.id, run);
        debug_assert!(previous.is_none());
    }

    roots.sort_by_key(|(created_at, id)| (*created_at, id.as_i64()));
    for siblings in children.values_mut() {
        siblings.sort_by_key(|(created_at, id)| (*created_at, id.as_i64()));
    }

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut visited = HashSet::with_capacity(by_id.len());
    let mut stack: Vec<(SubagentId, u32)> = Vec::new();

    for &(_, root_id) in roots.iter().rev() {
        stack.push((root_id, 0));
    }
    while let Some((id, depth)) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(run) = by_id.remove(&id) {
            ordered.push((run, depth));
            if let Some(kids) = children.get(&id) {
                let next_depth = depth.saturating_add(1);
                for &(_, child_id) in kids.iter().rev() {
                    stack.push((child_id, next_depth));
                }
            }
        }
    }

    if !by_id.is_empty() {
        let mut remaining: Vec<SubagentRun> = by_id.into_values().collect();
        remaining.sort_by_key(|run| (run.created_at, run.id.as_i64()));
        for run in remaining {
            ordered.push((run, 0));
        }
    }

    ordered
}

fn conversation_permitted(conv: &Conversation, permissions: &EffectiveRolePermissions) -> bool {
    match (conv.kind, conv.project_id.as_ref()) {
        (ConversationKind::Manager, Some(project_id)) => {
            permissions.allows_project(Permission::ProjectManagerRead, project_id)
        }
        (ConversationKind::Coding, Some(project_id)) => {
            permissions.allows_project(Permission::ProjectVmRead, project_id)
        }
        (ConversationKind::Scratch, None) => {
            permissions.allows_untargeted(Permission::HostScratchUse)
        }
        _ => false,
    }
}

const fn kind_to_wire(kind: ConversationKind) -> Option<SupervisionAgentKindWire> {
    match kind {
        ConversationKind::Manager => Some(SupervisionAgentKindWire::Manager),
        ConversationKind::Coding => Some(SupervisionAgentKindWire::Coding),
        ConversationKind::Scratch => Some(SupervisionAgentKindWire::Scratch),
        ConversationKind::Subagent => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::Arc;

    use axum::extract::State;
    use axum::http::HeaderValue;
    use axum::http::header::CACHE_CONTROL;
    use axum::response::IntoResponse;
    use beamshift_contracts::{
        AgentSessionStatusWire, HarnessId, SupervisionAgentKindWire, SupervisionResponse,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
        RoleId,
    };
    use beamshift_core::ledger::{
        BlockPayload, Conversation, ConversationId, ConversationKind, LedgerStore, NewBlock,
        ReasoningEffort, Role, StreamId, StreamingDelta, StreamingKind, TitleSource,
        TitleWriteGuard, TitleWriteOutcome,
    };
    use beamshift_core::manager_session::VmId;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::subagent::{
        NewSubagentRun, ParentNotification, SubagentId, SubagentRun, SubagentStatus, SubagentStore,
    };
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    use super::{get_supervision, order_running_subagents, select_eligible_conversations};
    use crate::api::tests::{ApiTestError, StopVmRouteFixture};
    use crate::auth::AuthenticatedSession;
    use crate::auth_test_support::{owner_session, session_for_role};
    use crate::manager_vm::test_support::{insert_booting_vm, insert_tracked_vm_with_id};

    async fn call_supervision(
        session: AuthenticatedSession,
        fixture: &StopVmRouteFixture,
    ) -> Result<SupervisionResponse, ApiTestError> {
        let (headers, body) = get_supervision(session, State(Arc::clone(&fixture.context))).await?;
        let http_response = (headers, body.clone()).into_response();
        assert_eq!(
            http_response.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        Ok(body.0)
    }

    fn create_project(
        fixture: &StopVmRouteFixture,
        id: &str,
        name: &str,
    ) -> Result<ProjectId, ApiTestError> {
        let project_id = ProjectId::new(id);
        let root = fixture.dir.path.join(id);
        fs::create_dir_all(&root)?;
        let project = fixture.context.store.create_project(&NewProject {
            id: project_id.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        Ok(project_id)
    }

    fn create_worktree(
        fixture: &StopVmRouteFixture,
        project_id: &ProjectId,
        id: &str,
        branch: &str,
    ) -> Result<WorktreeId, ApiTestError> {
        let path = fixture.dir.path.join(id);
        fs::create_dir_all(&path)?;
        let worktree = fixture.context.store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new(id),
            project_id: project_id.clone(),
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            path: path.to_string_lossy().into_owned(),
            is_primary: false,
        })?;
        Ok(worktree.id)
    }

    fn create_configured_conversation(
        fixture: &StopVmRouteFixture,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        harness: &str,
        model: &str,
        title: Option<&str>,
    ) -> Result<Conversation, ApiTestError> {
        let (conv, _) = fixture
            .context
            .store
            .create_conversation_with_blocks_for_kind(
                project_id,
                kind,
                worktree_id,
                &[NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: harness.to_owned(),
                    model: model.to_owned(),
                    reasoning_effort: ReasoningEffort::Medium,
                })],
            )?;
        if let Some(title) = title {
            let outcome = fixture.context.store.append_title_block(
                conv.id,
                Some(project_id),
                title,
                TitleSource::Manual,
                None,
                TitleWriteGuard::Unconditional,
            )?;
            assert!(matches!(outcome, TitleWriteOutcome::Written(_)));
        }
        Ok(conv)
    }

    fn grant_permission(
        fixture: &StopVmRouteFixture,
        role_id: RoleId,
        permission: Permission,
        scope: PermissionScope,
    ) -> Result<(), ApiTestError> {
        let entry = fixture
            .context
            .store
            .append_permission_event(&AppendPermissionEventSpec {
                role_id,
                scope,
                permission,
                event_type: LedgerEventType::Granted,
                actor_link_id: None,
            })?;
        assert_eq!(entry.role_id, role_id);
        Ok(())
    }

    fn session_with_grants(
        fixture: &StopVmRouteFixture,
        role_name: &str,
        grants: &[(Permission, PermissionScope)],
    ) -> Result<AuthenticatedSession, ApiTestError> {
        let role = fixture.context.store.create_role(role_name)?;
        for (permission, scope) in grants {
            grant_permission(fixture, role.id, *permission, scope.clone())?;
        }
        Ok(session_for_role(&fixture.context.store, role.id)?)
    }

    fn spawn_subagent(
        fixture: &StopVmRouteFixture,
        parent_conversation_id: ConversationId,
        parent_subagent_id: Option<SubagentId>,
        project_id: &ProjectId,
        role: &str,
        depth: u32,
    ) -> Result<SubagentRun, ApiTestError> {
        let run = fixture.context.store.create_subagent(&NewSubagentRun {
            parent_conversation_id,
            parent_subagent_id,
            project_id: project_id.clone(),
            role: role.to_owned(),
            task_prompt: String::from("Inspect changes"),
            workspace_subdir: String::new(),
            harness: "claude".parse::<HarnessId>()?,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffort::High,
            depth,
        })?;
        Ok(run)
    }

    fn synthetic_run(
        id: i64,
        parent_subagent_id: Option<i64>,
        created_at: i64,
        role: &str,
    ) -> Result<SubagentRun, beamshift_contracts::InvalidHarnessId> {
        Ok(SubagentRun {
            id: SubagentId::new(id),
            parent_conversation_id: ConversationId::new(1),
            parent_subagent_id: parent_subagent_id.map(SubagentId::new),
            project_id: ProjectId::new("proj-tree"),
            ledger_conversation_id: ConversationId::new(100 + id),
            role: role.to_owned(),
            task_prompt: String::from("Work"),
            workspace_subdir: String::new(),
            harness: "claude".parse::<HarnessId>()?,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
            nudge_count: 0,
            status: SubagentStatus::Running,
            created_at,
            updated_at: created_at,
            finished_at: None,
            result: None,
            error_message: None,
            parent_notification_pending: false,
        })
    }

    #[tokio::test]
    async fn get_supervision_returns_empty_state_with_no_store_header() -> Result<(), ApiTestError>
    {
        let (fixture, defer_signal) =
            StopVmRouteFixture::new("beamshift-supervision-empty").await?;
        drop(defer_signal);
        let project_id = create_project(&fixture, "proj-empty", "Empty Project")?;
        let inactive = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
            "gpt-5",
            Some("Inactive session"),
        )?;
        assert_eq!(inactive.kind, ConversationKind::Coding);

        let owner = owner_session(&fixture.context.store)?;
        let response = call_supervision(owner, &fixture).await?;
        assert_eq!(
            response.agents,
            [] as [beamshift_contracts::SupervisionAgentDto; 0]
        );

        fixture.shutdown_context().await;
        Ok(())
    }

    struct RbacWorld {
        proj_a: ProjectId,
        manager_a_id: i64,
        coding_a_id: i64,
        sub_a_id: i64,
    }

    async fn seed_rbac_world(fixture: &StopVmRouteFixture) -> Result<RbacWorld, ApiTestError> {
        let proj_a = create_project(fixture, "proj-a", "Alpha")?;
        let proj_b = create_project(fixture, "proj-b", "Beta")?;
        let wt_a = create_worktree(fixture, &proj_a, "wt-a", "feat/alpha")?;

        let manager_a = create_configured_conversation(
            fixture,
            &proj_a,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Alpha Manager"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            manager_a.id,
            VmId::parse("vm-mgr-a")?,
            false,
        )
        .await;
        let sub_a = spawn_subagent(fixture, manager_a.id, None, &proj_a, "auditor", 1)?;

        let coding_a = create_configured_conversation(
            fixture,
            &proj_a,
            ConversationKind::Coding,
            Some(&wt_a),
            "codex",
            "gpt-5",
            Some("Alpha Coding"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            coding_a.id,
            VmId::parse("vm-cod-a")?,
            false,
        )
        .await;

        let manager_b = create_configured_conversation(
            fixture,
            &proj_b,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-sonnet-4-6",
            Some("Beta Manager"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            manager_b.id,
            VmId::parse("vm-mgr-b")?,
            false,
        )
        .await;

        let coding_b = create_configured_conversation(
            fixture,
            &proj_b,
            ConversationKind::Coding,
            None,
            "codex",
            "gpt-5",
            Some("Beta Coding"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            coding_b.id,
            VmId::parse("vm-cod-b")?,
            false,
        )
        .await;

        Ok(RbacWorld {
            proj_a,
            manager_a_id: manager_a.id.as_i64(),
            coding_a_id: coding_a.id.as_i64(),
            sub_a_id: sub_a.id.as_i64(),
        })
    }

    #[tokio::test]
    async fn get_supervision_enforces_rbac_for_manager_and_coding() -> Result<(), ApiTestError> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-supervision-rbac").await?;
        drop(defer_signal);
        let world = seed_rbac_world(&fixture).await?;

        let empty_session = session_with_grants(&fixture, "no-perms", &[])?;
        let empty_resp = call_supervision(empty_session, &fixture).await?;
        assert_eq!(
            empty_resp.agents,
            [] as [beamshift_contracts::SupervisionAgentDto; 0]
        );

        let mgr_a_session = session_with_grants(
            &fixture,
            "alpha-manager-only",
            &[(
                Permission::ProjectManagerRead,
                PermissionScope::Project(world.proj_a.clone()),
            )],
        )?;
        let mgr_a_resp = call_supervision(mgr_a_session, &fixture).await?;
        assert_eq!(mgr_a_resp.agents.len(), 1);
        assert_eq!(mgr_a_resp.agents[0].conversation_id, world.manager_a_id);
        assert_eq!(mgr_a_resp.agents[0].kind, SupervisionAgentKindWire::Manager);
        assert_eq!(mgr_a_resp.agents[0].project_name, "Alpha");
        assert_eq!(mgr_a_resp.agents[0].running_subagents.len(), 1);
        assert_eq!(mgr_a_resp.agents[0].running_subagents[0].id, world.sub_a_id);
        assert_eq!(mgr_a_resp.agents[0].running_subagents[0].depth, 0);

        let vm_a_session = session_with_grants(
            &fixture,
            "alpha-vm-only",
            &[(
                Permission::ProjectVmRead,
                PermissionScope::Project(world.proj_a),
            )],
        )?;
        let vm_a_resp = call_supervision(vm_a_session, &fixture).await?;
        assert_eq!(vm_a_resp.agents.len(), 1);
        assert_eq!(vm_a_resp.agents[0].conversation_id, world.coding_a_id);
        assert_eq!(vm_a_resp.agents[0].kind, SupervisionAgentKindWire::Coding);
        assert_eq!(
            vm_a_resp.agents[0].worktree_branch.as_deref(),
            Some("feat/alpha")
        );
        assert_eq!(vm_a_resp.agents[0].model.as_deref(), Some("gpt-5"));

        let approvals_session = session_with_grants(
            &fixture,
            "approvals-only",
            &[(Permission::HostCommandsRead, PermissionScope::Global)],
        )?;
        let approvals_resp = call_supervision(approvals_session, &fixture).await?;
        assert_eq!(
            approvals_resp.agents,
            [] as [beamshift_contracts::SupervisionAgentDto; 0]
        );

        let owner = owner_session(&fixture.context.store)?;
        let owner_resp = call_supervision(owner, &fixture).await?;
        assert_eq!(owner_resp.agents.len(), 4);

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn get_supervision_filters_cross_project_subagents_before_eligibility()
    -> Result<(), ApiTestError> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-sup-xproj").await?;
        drop(defer_signal);
        let proj_a = create_project(&fixture, "proj-x-a", "Alpha")?;
        let proj_b = create_project(&fixture, "proj-x-b", "Beta")?;

        let inactive_a = create_configured_conversation(
            &fixture,
            &proj_a,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Inactive Alpha"),
        )?;
        let live_a = create_configured_conversation(
            &fixture,
            &proj_a,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Live Alpha"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            live_a.id,
            VmId::parse("vm-live-a")?,
            false,
        )
        .await;

        let mut foreign_on_inactive = synthetic_run(10, None, 100, "foreign-inactive")?;
        foreign_on_inactive.parent_conversation_id = inactive_a.id;
        foreign_on_inactive.project_id = proj_b.clone();

        let mut own_on_live = synthetic_run(11, None, 110, "own-worker")?;
        own_on_live.parent_conversation_id = live_a.id;
        own_on_live.project_id = proj_a;

        let mut foreign_on_live = synthetic_run(12, None, 120, "foreign-live")?;
        foreign_on_live.parent_conversation_id = live_a.id;
        foreign_on_live.project_id = proj_b;

        let running_by_parent = HashMap::from([
            (inactive_a.id, vec![foreign_on_inactive]),
            (live_a.id, vec![own_on_live.clone(), foreign_on_live]),
        ]);

        let owner = owner_session(&fixture.context.store)?;
        let vm_snapshots = fixture.context.manager_vms.live_vm_snapshots().await;
        let eligible = select_eligible_conversations(
            &fixture.context.store,
            &fixture.context.manager_runner,
            &vm_snapshots,
            &owner.permissions,
            running_by_parent,
        )?;
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].0.id, live_a.id);
        assert_eq!(eligible[0].1.len(), 1);
        assert_eq!(eligible[0].1[0].id, own_on_live.id);

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn get_supervision_orders_subagent_tree_in_dfs_with_orphans_and_activity()
    -> Result<(), ApiTestError> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-supervision-subs").await?;
        drop(defer_signal);
        let project_id = create_project(&fixture, "proj-sub", "Subagent Lab")?;

        let parent = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Orchestrator"),
        )?;

        let branch_a = spawn_subagent(&fixture, parent.id, None, &project_id, "branch-a", 1)?;
        let branch_b = spawn_subagent(&fixture, parent.id, None, &project_id, "branch-b", 1)?;
        let child_a1 = spawn_subagent(
            &fixture,
            parent.id,
            Some(branch_a.id),
            &project_id,
            "child-a1",
            2,
        )?;
        let finished_parent =
            spawn_subagent(&fixture, parent.id, None, &project_id, "finished-parent", 1)?;
        let orphaned_child = spawn_subagent(
            &fixture,
            parent.id,
            Some(finished_parent.id),
            &project_id,
            "orphaned-child",
            2,
        )?;
        let completed = fixture.context.store.complete_subagent(
            finished_parent.id,
            "Finished",
            "Detailed findings",
        )?;
        assert_eq!(completed.id, finished_parent.id);

        let stopped_sub = spawn_subagent(&fixture, parent.id, None, &project_id, "stopped-one", 1)?;
        let stopped = fixture
            .context
            .store
            .stop_subagent(stopped_sub.id, ParentNotification::Silent)?;
        assert_eq!(stopped.id, stopped_sub.id);

        let tail = fixture.context.store.upsert_streaming_tail(
            branch_a.ledger_conversation_id,
            &StreamingDelta {
                stream_id: StreamId::new("stream-1"),
                kind: StreamingKind::Text,
                delta: String::from("Scanning API routes\nsecond line"),
            },
        )?;
        assert_eq!(tail.stream_id.as_str(), "stream-1");
        let block_ids = fixture.context.store.append_blocks(
            child_a1.ledger_conversation_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Checking test coverage"),
                queued_from: None,
            })],
        )?;
        assert_eq!(block_ids.len(), 1);

        let owner = owner_session(&fixture.context.store)?;
        let response = call_supervision(owner, &fixture).await?;

        assert_eq!(response.agents.len(), 1);
        let agent = &response.agents[0];
        assert_eq!(agent.conversation_id, parent.id.as_i64());
        assert_eq!(agent.status, AgentSessionStatusWire::Idle);
        assert!(agent.is_active());

        let ordered_tree: Vec<(i64, u32, &str)> = agent
            .running_subagents
            .iter()
            .map(|sub| (sub.id, sub.depth, sub.role.as_str()))
            .collect();
        assert_eq!(
            ordered_tree,
            vec![
                (branch_a.id.as_i64(), 0, "branch-a"),
                (child_a1.id.as_i64(), 1, "child-a1"),
                (branch_b.id.as_i64(), 0, "branch-b"),
                (orphaned_child.id.as_i64(), 0, "orphaned-child"),
            ]
        );
        assert_eq!(
            agent.running_subagents[0].latest_activity.as_deref(),
            Some("Scanning API routes")
        );
        assert_eq!(
            agent.running_subagents[1].latest_activity.as_deref(),
            Some("Checking test coverage")
        );
        assert_eq!(
            agent.running_subagents[1].parent_subagent_id,
            Some(branch_a.id.as_i64())
        );

        fixture.shutdown_context().await;
        Ok(())
    }

    #[test]
    fn order_running_subagents_handles_multi_branch_deep_nesting_and_orphans()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let runs = vec![
            synthetic_run(4, Some(3), 400, "a-1-1")?,
            synthetic_run(2, None, 200, "b")?,
            synthetic_run(5, Some(99), 250, "orphan")?,
            synthetic_run(3, Some(1), 300, "a-1")?,
            synthetic_run(6, Some(5), 350, "orphan-child")?,
            synthetic_run(1, None, 100, "a")?,
            synthetic_run(7, Some(4), 500, "a-1-1-1")?,
        ];

        let ordered: Vec<(i64, u32, String)> = order_running_subagents(runs)
            .into_iter()
            .map(|(run, depth)| (run.id.as_i64(), depth, run.role))
            .collect();

        assert_eq!(
            ordered,
            vec![
                (1, 0, String::from("a")),
                (3, 1, String::from("a-1")),
                (4, 2, String::from("a-1-1")),
                (7, 3, String::from("a-1-1-1")),
                (2, 0, String::from("b")),
                (5, 0, String::from("orphan")),
                (6, 1, String::from("orphan-child")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn get_supervision_orders_active_agents_first_then_updated_at_and_id()
    -> Result<(), ApiTestError> {
        let (fixture, defer_signal) =
            StopVmRouteFixture::new("beamshift-supervision-order").await?;
        drop(defer_signal);
        let project_id = create_project(&fixture, "proj-order", "Order Project")?;

        let idle_older = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
            "gpt-5",
            Some("Idle older"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            idle_older.id,
            VmId::parse("vm-idle-1")?,
            false,
        )
        .await;

        let booting_agent = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "claude",
            "claude-sonnet-4-6",
            Some("Booting agent"),
        )?;
        insert_booting_vm(&fixture.context.manager_vms, booting_agent.id).await;

        let running_agent = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Running agent"),
        )?;
        fixture.context.manager_runner.wake(running_agent.id);

        let idle_newer = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Coding,
            None,
            "codex",
            "gpt-5",
            Some("Idle newer"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            idle_newer.id,
            VmId::parse("vm-idle-2")?,
            false,
        )
        .await;
        let msg_block_ids = fixture.context.store.append_blocks(
            idle_newer.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("latest idle message"),
                queued_from: None,
            })],
        )?;
        assert_eq!(msg_block_ids.len(), 1);

        let owner = owner_session(&fixture.context.store)?;
        let response = call_supervision(owner, &fixture).await?;

        assert_eq!(response.agents.len(), 4);
        assert!(response.agents[0].is_active());
        assert!(response.agents[1].is_active());
        assert!(!response.agents[2].is_active());
        assert!(!response.agents[3].is_active());

        let active_ids: Vec<i64> = response.agents[..2]
            .iter()
            .map(|agent| agent.conversation_id)
            .collect();
        assert!(active_ids.contains(&booting_agent.id.as_i64()));
        assert!(active_ids.contains(&running_agent.id.as_i64()));

        assert_eq!(response.agents[2].conversation_id, idle_newer.id.as_i64());
        assert_eq!(response.agents[3].conversation_id, idle_older.id.as_i64());

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn get_supervision_gates_scratch_agents_on_host_scratch_use() -> Result<(), ApiTestError>
    {
        let (fixture, defer_signal) = StopVmRouteFixture::new("bs-sup-scratch").await?;
        drop(defer_signal);
        let project_id = create_project(&fixture, "proj-sup", "Supervision App")?;
        let manager_conv = create_configured_conversation(
            &fixture,
            &project_id,
            ConversationKind::Manager,
            None,
            "claude",
            "claude-opus-4-6",
            Some("Project PM"),
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            manager_conv.id,
            VmId::parse("vm-sup-pm")?,
            false,
        )
        .await;

        let scratch_dir = fixture.dir.path.join("scratch-sup");
        fs::create_dir_all(&scratch_dir)?;
        let (scratch_conv, _) = fixture.context.store.create_scratch_conversation(
            "scratch-sup-1",
            &scratch_dir.to_string_lossy(),
            &[NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("pi"),
                model: String::from("pi-fast"),
                reasoning_effort: ReasoningEffort::Medium,
            })],
        )?;
        insert_tracked_vm_with_id(
            &fixture.context.manager_vms,
            scratch_conv.id,
            VmId::parse("vm-sup-scratch")?,
            false,
        )
        .await;

        let project_only = session_with_grants(
            &fixture,
            "sup-manager-only",
            &[(
                Permission::ProjectManagerRead,
                PermissionScope::Project(project_id.clone()),
            )],
        )?;
        let project_only_resp = call_supervision(project_only, &fixture).await?;
        assert_eq!(project_only_resp.agents.len(), 1);
        assert_eq!(
            project_only_resp.agents[0].conversation_id,
            manager_conv.id.as_i64()
        );
        assert_eq!(
            project_only_resp.agents[0].kind,
            SupervisionAgentKindWire::Manager
        );

        let scratch_only = session_with_grants(
            &fixture,
            "sup-scratch-only",
            &[(Permission::HostScratchUse, PermissionScope::Global)],
        )?;
        let scratch_only_resp = call_supervision(scratch_only, &fixture).await?;
        assert_eq!(scratch_only_resp.agents.len(), 1);
        let scratch_agent = &scratch_only_resp.agents[0];
        assert_eq!(scratch_agent.conversation_id, scratch_conv.id.as_i64());
        assert_eq!(scratch_agent.kind, SupervisionAgentKindWire::Scratch);
        assert_eq!(scratch_agent.project_id, None);
        assert_eq!(scratch_agent.project_name, "scratch-sup-1");
        assert_eq!(
            scratch_agent
                .scratch
                .as_ref()
                .map(|summary| summary.name.as_str()),
            Some("scratch-sup-1")
        );

        let owner = owner_session(&fixture.context.store)?;
        let owner_resp = call_supervision(owner, &fixture).await?;
        assert_eq!(owner_resp.agents.len(), 2);

        fixture.shutdown_context().await;
        Ok(())
    }
}
