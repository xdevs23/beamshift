// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind, WireFormat};
use beamshift_core::access::{
    AccessLinkId, AccessLinkRecord, AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec,
    LedgerEventType, Permission, PermissionScope, RoleRecord,
};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, Role,
};
use beamshift_core::llm::SecretString;
use beamshift_core::mcp_auth::McpPermission;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::guest_credentials::GuestCredentials;
use crate::mcp_auth::{McpAccessPolicy, McpTokenBroker, load_or_create_signing_key};
use crate::mcp_tools::{test_claim_runtime, test_draft_renderer};
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::tools::{
    BeamshiftMcpToolExecutor, BeamshiftMcpToolHost, NativeToolScope,
};
use crate::subagent_manager::test_support::TestSubagentRuntime;

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::TempDir;

fn seed_role_and_link(
    store: &SqliteStore,
    project_id: &ProjectId,
    perms: &[Permission],
) -> Result<(RoleRecord, AccessLinkRecord), Box<dyn Error>> {
    let role = store.create_role(&format!("role-{}", uuid::Uuid::new_v4().simple()))?;
    for &permission in perms {
        let _entry = store.append_permission_event(&AppendPermissionEventSpec {
            role_id: role.id,
            scope: PermissionScope::Project(project_id.clone()),
            permission,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        })?;
    }
    let (link, _secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some(String::from("native-link")),
        single_use: false,
        ttl_secs: None,
        created_by_link_id: None,
    })?;
    Ok((role, link))
}

async fn verify_policy_reprovisioning(
    mcp_auth: &Arc<McpTokenBroker>,
    conv_id: ConversationId,
    project_id: &ProjectId,
    policy: &McpAccessPolicy,
) -> Result<SecretString, Box<dyn Error>> {
    let cred = mcp_auth
        .ensure_conversation_principal(conv_id, ConversationKind::Manager, project_id, Some(policy))
        .await?
        .ok_or("expected credential")?;
    assert!(
        cred.principal
            .permissions
            .contains(&McpPermission::BoardTasksRead)
    );

    let fail_closed = McpAccessPolicy::fail_closed();
    let closed_cred = mcp_auth
        .ensure_conversation_principal(
            conv_id,
            ConversationKind::Manager,
            project_id,
            Some(&fail_closed),
        )
        .await?
        .ok_or("expected fail-closed credential")?;
    assert!(
        !closed_cred
            .principal
            .permissions
            .contains(&McpPermission::BoardTasksRead)
    );

    let upgraded_cred = mcp_auth
        .ensure_conversation_principal(conv_id, ConversationKind::Manager, project_id, Some(policy))
        .await?
        .ok_or("expected re-provisioned credential")?;
    assert!(
        upgraded_cred
            .principal
            .permissions
            .contains(&McpPermission::BoardTasksRead)
    );
    Ok(upgraded_cred.bearer_token)
}

fn install_revoking_board_handler(
    server: &LoopbackMockServer,
    store: Arc<SqliteStore>,
    link_id: AccessLinkId,
) {
    let round = Arc::new(AtomicUsize::new(0));
    server.set_dynamic_handler(Arc::new(move |_| {
        let step = round.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            MockHttpReply::StreamEvents(vec![
                MockWireEvent::ResponseStarted {
                    response_id: Some(String::from("r1")),
                },
                MockWireEvent::ToolCall {
                    stream_id: String::from("tc1"),
                    call_id: String::from("c1"),
                    name: String::from("board_get_overview"),
                    input: String::from("{}"),
                    output_position: Some(0),
                },
                MockWireEvent::Finish {
                    response_id: Some(String::from("r1")),
                },
            ])
        } else if step == 1 {
            assert!(store.revoke_access_link(link_id).is_ok());
            MockHttpReply::StreamEvents(vec![
                MockWireEvent::ResponseStarted {
                    response_id: Some(String::from("r2")),
                },
                MockWireEvent::ToolCall {
                    stream_id: String::from("tc2"),
                    call_id: String::from("c2"),
                    name: String::from("board_get_overview"),
                    input: String::from("{}"),
                    output_position: Some(0),
                },
                MockWireEvent::Finish {
                    response_id: Some(String::from("r2")),
                },
            ])
        } else {
            MockHttpReply::StreamEvents(vec![
                MockWireEvent::ResponseStarted {
                    response_id: Some(String::from("r3")),
                },
                MockWireEvent::Text {
                    stream_id: String::from("tx3"),
                    content: String::from("Done"),
                    output_position: Some(0),
                },
                MockWireEvent::Finish {
                    response_id: Some(String::from("r3")),
                },
            ])
        }
    }));
}

#[tokio::test]
async fn live_mcp_rbac_revocation_mid_turn_denies_round_two_and_policy_reprovisions()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-live-rbac")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let runtime =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::clone(&bus))
            .await?;

    let project_id = ProjectId::new("proj-rbac");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("RBAC"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let conv = store.create_conversation(&project_id)?;
    let (role, link) = seed_role_and_link(&store, &project_id, &[Permission::ProjectBoardRead])?;
    let effective = store
        .effective_role_permissions(role.id)?
        .ok_or("missing role permissions")?;
    let policy = McpAccessPolicy::bound(role.id, Some(link.id), effective);

    let credentials = GuestCredentials::start(dir.path.join("rbac-creds")).await?;
    let signing_key = load_or_create_signing_key(&dir.path)?;
    let mcp_auth = Arc::new(
        McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            credentials.handle(),
        )
        .with_store(Arc::clone(&store)),
    );
    let bearer_token =
        verify_policy_reprovisioning(&mcp_auth, conv.id, &project_id, &policy).await?;

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-rbac")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    assert_eq!(
        store
            .append_blocks(
                conv.id,
                &[NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Read board twice"),
                    queued_from: None,
                })],
            )?
            .len(),
        1
    );
    install_revoking_board_handler(&server, Arc::clone(&store), link.id);

    let tool_executor = Arc::new(BeamshiftMcpToolExecutor::new(BeamshiftMcpToolHost {
        store: Arc::clone(&store),
        data_dir: dir.path.clone(),
        bus: Arc::clone(&bus),
        schedule_notify: Arc::new(Notify::new()),
        subagents: Arc::clone(&runtime.subagents),
        claim_runtime: test_claim_runtime(&store),
        draft_renderer: test_draft_renderer(&dir.path),
        mcp_auth: Arc::clone(&mcp_auth),
    }));
    let ctx = NativeTurnContext {
        conversation_id: conv.id,
        provider_instance_id: provider_id,
        model_id: String::from("m1"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::live(bearer_token, Arc::clone(&mcp_auth)),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(None)),
        media_cache: Arc::new(MediaFallbackCache::default()),
        tool_executor,
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(&store),
        bus: Arc::clone(&bus),
        providers,
    };

    let outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(outcome.completed);
    let blocks = store.list_blocks(conv.id)?;
    assert!(blocks.iter().any(|b| matches!(
        &b.payload,
        BlockPayload::ToolResult { call_id, .. } if call_id == "c1"
    )));
    assert!(blocks.iter().any(|b| matches!(
        &b.payload,
        BlockPayload::ToolError { call_id, message, .. }
            if call_id == "c2" && message.contains("not authorized")
    )));
    let reqs = server.recorded_requests();
    assert!(!reqs[0].tool_names.is_empty());
    assert!(reqs[2].tool_names.is_empty());

    runtime.shutdown().await;
    credentials.shutdown().await;
    server.shutdown().await;
    Ok(())
}
