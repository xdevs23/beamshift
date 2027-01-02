// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beamshift_contracts::HarnessId;
use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind};
use beamshift_core::access::{AccessStore, McpSubjectKind, SEEDED_OWNER_ROLE_NAME};
use beamshift_core::board::BoardStore;
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{SubagentAttenuation, SubagentStatus, SubagentStore};
use beamshift_store::SqliteStore;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::bus::ChangeHub;
use crate::code_review::{
    CodeReviewDeps, CodeReviewRequest, ReviewerSpawnOutcome, run_code_review,
};
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::mcp_tools::{test_claim_runtime, test_draft_renderer};
use crate::model_execution::tools::{BeamshiftMcpToolExecutor, BeamshiftMcpToolHost};
use crate::subagent_manager::SpawnSubagentRequest;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireEvent, image_capabilities_metadata, seed_provider_instance};
use super::turn_loop_tests::TempDir;

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .envs([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_AUTHOR_NAME", "Test"),
            ("GIT_AUTHOR_EMAIL", "test@example.com"),
            ("GIT_COMMITTER_NAME", "Test"),
            ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed with {status}").into());
    }
    Ok(())
}

async fn wait_for_assistant_text(
    store: &Arc<SqliteStore>,
    conv_id: ConversationId,
    expected: &str,
) -> Result<(), Box<dyn Error>> {
    timeout(Duration::from_secs(5), async {
        loop {
            let blocks = store.list_blocks(conv_id)?;
            if blocks.iter().any(|b| {
                matches!(
                    &b.payload,
                    BlockPayload::Text {
                        role: Role::Assistant,
                        content,
                        ..
                    } if content == expected
                )
            }) {
                return Ok::<(), Box<dyn Error>>(());
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn wait_for_subagent_terminal(
    store: &Arc<SqliteStore>,
    subagent_id: beamshift_core::subagent::SubagentId,
) -> Result<beamshift_core::subagent::SubagentRun, Box<dyn Error>> {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Some(run) = store.get_subagent(subagent_id)?
                && run.status.is_terminal()
            {
                return Ok::<_, Box<dyn Error>>(run);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

fn user_text_block(text: &str) -> NewBlock {
    NewBlock::visible(BlockPayload::Text {
        role: Role::User,
        content: text.to_owned(),
        queued_from: None,
    })
}

fn simple_text_reply(response_id: &str, stream_id: &str, content: &str) -> MockHttpReply {
    MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(response_id.to_owned()),
        },
        MockWireEvent::Text {
            stream_id: stream_id.to_owned(),
            content: content.to_owned(),
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(response_id.to_owned()),
        },
    ])
}

fn seed_native_repo_and_catalog(
    dir: &Path,
    store: &SqliteStore,
    harness_id: &HarnessId,
) -> Result<ProjectId, Box<dyn Error>> {
    let repo_dir = dir.join("repo");
    fs::create_dir_all(&repo_dir)?;
    run_git(&repo_dir, &["init", "-b", "main"])?;
    fs::write(repo_dir.join("lib.rs"), "pub fn alpha() -> i32 { 1 }\n")?;
    run_git(&repo_dir, &["add", "lib.rs"])?;
    run_git(&repo_dir, &["commit", "-m", "initial"])?;
    fs::write(repo_dir.join("lib.rs"), "pub fn alpha() -> i32 { 2 }\n")?;

    let replaced = store.replace_harness_models_if_allowed(
        harness_id,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness_id.clone(),
            id: String::from("native-coder"),
            name: String::from("Native Coder"),
            provider: Some(harness_id.as_str().to_owned()),
            context: Some(String::from("128K")),
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Medium],
        }],
    )?;
    assert!(replaced);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness_id.clone(),
        model_id: String::from("native-coder"),
        metadata: image_capabilities_metadata(None),
    })?;

    let project_id = ProjectId::new("proj-native-e2e");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Native E2E"),
        root_path: repo_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

async fn verify_pm_coding_and_scratch_native_turns(
    dir: &Path,
    store: &Arc<SqliteStore>,
    runtime: &TestSubagentRuntime,
    server: &LoopbackMockServer,
    project_id: &ProjectId,
    harness_id: &HarnessId,
) -> Result<ConversationId, Box<dyn Error>> {
    let cfg = config_block(ConversationConfig {
        harness: harness_id.clone(),
        model: String::from("native-coder"),
        reasoning_effort: ReasoningEffort::Medium,
    });
    let (pm_conv, _) = store
        .create_conversation_with_blocks(project_id, &[cfg.clone(), user_text_block("Hello PM")])?;
    server.push_reply(simple_text_reply("pm-1", "pm-t1", "PM native response"));
    runtime.manager_runner.wake(pm_conv.id);
    wait_for_assistant_text(store, pm_conv.id, "PM native response").await?;

    let (coding_conv, _) = store.create_in_tree_coding_conversation_with_settled_blocks(
        project_id,
        std::slice::from_ref(&cfg),
    )?;
    let appended = store.append_blocks(coding_conv.id, &[user_text_block("Inspect workspace")])?;
    assert_eq!(appended.len(), 1);
    server.push_reply(simple_text_reply(
        "code-1",
        "code-t1",
        "Coding native response",
    ));
    runtime.manager_runner.wake(coding_conv.id);
    wait_for_assistant_text(store, coding_conv.id, "Coding native response").await?;

    let scratch_dir = dir.join("scratch-dir");
    fs::create_dir_all(&scratch_dir)?;
    let (scratch_conv, _) = store.create_scratch_conversation(
        "native-scratch",
        &scratch_dir.to_string_lossy(),
        &[cfg, user_text_block("Quick scratch question")],
    )?;
    server.push_reply(simple_text_reply(
        "scr-1",
        "scr-t1",
        "Scratch native response",
    ));
    runtime.manager_runner.wake(scratch_conv.id);
    wait_for_assistant_text(store, scratch_conv.id, "Scratch native response").await?;

    assert!(
        runtime
            .agentd
            .connected_peer_for_conversation(pm_conv.id)
            .is_none()
    );
    Ok(pm_conv.id)
}

fn install_subagent_submit_handler(server: &LoopbackMockServer) {
    server.set_dynamic_handler(Arc::new(|req| {
        let is_subagent = req
            .tool_names
            .iter()
            .any(|name| name == "subagent_submit_result");
        if !is_subagent || req.tool_result_call_ids().iter().any(|id| id == "submit-1") {
            return simple_text_reply("sub-done", "sub-t", "Submitted.");
        }
        MockHttpReply::StreamEvents(vec![
            MockWireEvent::ResponseStarted {
                response_id: Some(String::from("sub-call")),
            },
            MockWireEvent::ToolCall {
                stream_id: String::from("sub-tc"),
                call_id: String::from("submit-1"),
                name: String::from("subagent_submit_result"),
                input: serde_json::json!({
                    "summary": "Native subagent summary",
                    "content": "Detailed native findings"
                })
                .to_string(),
                output_position: Some(0),
            },
            MockWireEvent::Finish {
                response_id: Some(String::from("sub-call")),
            },
        ])
    }));
}

async fn verify_native_subagent_and_code_review(
    store: &Arc<SqliteStore>,
    runtime: &TestSubagentRuntime,
    claim_runtime: &crate::task_claims::ClaimRuntime,
    server: &LoopbackMockServer,
    project_id: &ProjectId,
    pm_conv_id: ConversationId,
    harness_id: &HarnessId,
) -> Result<(), Box<dyn Error>> {
    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    store.set_mcp_subject_binding(
        McpSubjectKind::Conversation,
        &pm_conv_id.as_i64().to_string(),
        owner.id,
        None,
    )?;
    let policy = runtime
        .manager_vms
        .resolve_conversation_launch_policy(pm_conv_id)
        .await;
    let pm_principal = runtime
        .mcp_auth
        .ensure_conversation_principal(
            pm_conv_id,
            ConversationKind::Manager,
            project_id,
            Some(&policy),
        )
        .await?
        .ok_or("expected PM credential")?
        .principal;
    install_subagent_submit_handler(server);

    let sub_run = runtime
        .subagents
        .spawn_subagent(
            &pm_principal,
            SpawnSubagentRequest {
                role: String::from("researcher"),
                skill_role: None,
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Check the repo"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                skip_default_skills: true,
                extra_context_items: Vec::new(),
                review_link: None,
                invocation_capture: None,
            },
        )
        .await?;
    let completed_sub = wait_for_subagent_terminal(store, sub_run.id).await?;
    assert_eq!(completed_sub.status, SubagentStatus::Completed);
    assert_eq!(
        completed_sub.result.as_ref().map(|r| r.summary.as_str()),
        Some("Native subagent summary")
    );

    store.set_model_role_default(
        ModelRole::CodeReviewer,
        &[RoleModelEntry::Specific {
            harness: harness_id.clone(),
            model_id: String::from("native-coder"),
            reasoning_effort: ReasoningEffort::Medium,
        }],
    )?;
    let review = run_code_review(
        CodeReviewDeps {
            store,
            claim_runtime,
            subagents: &runtime.subagents,
            principal: &pm_principal,
        },
        CodeReviewRequest {
            lenses: Some(std::collections::BTreeSet::from([String::from(
                "correctness",
            )])),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    assert_eq!(review.reviewers.len(), 1);
    let reviewer_sub_id = match review.reviewers[0].outcome {
        ReviewerSpawnOutcome::Spawned { subagent_id, .. } => subagent_id,
        ReviewerSpawnOutcome::Failed { ref error } => {
            return Err(format!("reviewer failed to spawn: {error}").into());
        }
    };
    assert_eq!(
        wait_for_subagent_terminal(store, reviewer_sub_id)
            .await?
            .status,
        SubagentStatus::Completed
    );
    assert!(store.load_board(project_id)?.tasks.is_empty());
    Ok(())
}

async fn verify_native_title_generation(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    runtime: &TestSubagentRuntime,
    server: &LoopbackMockServer,
    project_id: &ProjectId,
    pm_conv_id: ConversationId,
    harness_id: &HarnessId,
) -> Result<(), Box<dyn Error>> {
    store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[RoleModelEntry::Specific {
            harness: harness_id.clone(),
            model_id: String::from("native-coder"),
            reasoning_effort: ReasoningEffort::None,
        }],
    )?;
    server.push_reply(simple_text_reply(
        "title-1",
        "title-t",
        "Native Model Execution Chat",
    ));
    let title_deriver = Arc::new(AgentdTitleDeriver::new(
        Arc::clone(store),
        Arc::clone(&runtime.agentd),
        Arc::clone(&runtime.manager_vms),
        Arc::clone(&runtime.manager_runner),
    ));
    let title_gen = TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(runtime.manager_vms.harnesses()),
        bus: Arc::clone(bus),
        deriver: title_deriver,
        shutdown: runtime.shutdown.clone(),
    });
    let generated = title_gen
        .regenerate_title(project_id, pm_conv_id, ConversationKind::Manager)
        .await?;
    assert_eq!(generated, "Native Model Execution Chat");
    let next_poll = title_gen.scan_and_dispatch(Instant::now()).await;
    tracing::debug!(?next_poll, "title scan tick completed");
    title_gen.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn pm_coding_scratch_subagent_code_review_and_title_work_natively_without_vm()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-workloads")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let mut runtime =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::clone(&bus))
            .await?;

    let claim_runtime = test_claim_runtime(&store);
    let tool_executor = Arc::new(BeamshiftMcpToolExecutor::new(BeamshiftMcpToolHost {
        store: Arc::clone(&store),
        data_dir: dir.path.clone(),
        bus: Arc::clone(&bus),
        schedule_notify: Arc::new(Notify::new()),
        subagents: Arc::clone(&runtime.subagents),
        claim_runtime: claim_runtime.clone(),
        draft_renderer: test_draft_renderer(&dir.path),
        mcp_auth: Arc::clone(&runtime.mcp_auth),
    }));
    runtime
        .manager_runner
        .set_native_tool_executor(tool_executor);

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-http")?;
    let harness_id = HarnessId::parse("native-http")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    runtime
        .manager_runner
        .provider_registry()
        .register_backend(server.backend(provider_id, ProviderKind::OpenAiCompatible));

    let project_id = seed_native_repo_and_catalog(&dir.path, &store, &harness_id)?;
    let wake_rx = std::mem::replace(
        &mut runtime.wake_rx,
        tokio::sync::mpsc::unbounded_channel().1,
    );
    let runner_loop = runtime.manager_runner.spawn_loop(wake_rx, None);
    runtime.manager_runner.unlatch();

    let pm_conv_id = verify_pm_coding_and_scratch_native_turns(
        &dir.path,
        &store,
        &runtime,
        &server,
        &project_id,
        &harness_id,
    )
    .await?;
    verify_native_subagent_and_code_review(
        &store,
        &runtime,
        &claim_runtime,
        &server,
        &project_id,
        pm_conv_id,
        &harness_id,
    )
    .await?;
    verify_native_title_generation(
        &store,
        &bus,
        &runtime,
        &server,
        &project_id,
        pm_conv_id,
        &harness_id,
    )
    .await?;

    runtime.shutdown().await;
    if let Err(err) = runner_loop.await {
        tracing::debug!(%err, "runner loop task join failed");
    }
    server.shutdown().await;
    Ok(())
}
