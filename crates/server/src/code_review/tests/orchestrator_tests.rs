// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;

use beamshift_contracts::HarnessId;
use beamshift_core::board::{BoardStore, NewTask, TaskTrack};
use beamshift_core::board_draft::{
    DraftDecision, DraftDecisionAction, DraftKind, DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::{
    BlockPayload, InjectedItemKind, LedgerStore, Role, SkillInjectionPhase,
};
use beamshift_core::manager_catalog::{
    CatalogWriteGate, HarnessModelAliasRecord, ManagerCatalogStore,
};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::subagent::{MAX_SUBAGENT_DEPTH, SubagentStore};
use beamshift_core::task_snippet::NewTaskSnippet;
use beamshift_core::terminal::TabId;
use beamshift_skills::{all_review_lenses, review_protocol};
use beamshift_store::SqliteStore;

use super::super::{
    CodeReviewError, CodeReviewRequest, CodeReviewResult, ReviewerSpawnOutcome, run_code_review,
};
use super::fixture::{CodeReviewFixture, run_isolated_git};
use crate::subagent_manager::SubagentRuntimeError;

fn init_fullstack_backend_diff_repo(workspace: &std::path::Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(workspace.join("crates/server/src"))?;
    fs::create_dir_all(workspace.join("crates/web/src/styles"))?;
    run_isolated_git(workspace, &["init"])?;
    fs::write(
        workspace.join("crates/server/src/auth.rs"),
        "pub fn verify(token: &str) -> bool { !token.is_empty() }\n",
    )?;
    fs::write(
        workspace.join("crates/web/src/styles/app.css"),
        ".panel { color: oklch(0.8 0.1 240); }\n",
    )?;
    run_isolated_git(workspace, &["add", "."])?;
    run_isolated_git(workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    fs::write(
        workspace.join("crates/server/src/auth.rs"),
        "pub fn verify(token: &str) -> bool { token.len() > 8 }\n",
    )?;
    Ok(())
}

#[tokio::test]
async fn run_code_review_enforces_permissions_depth_and_lens_validation()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-guards").await?;
    init_fullstack_backend_diff_repo(&fx.workspace_dir)?;
    let pm = fx.provision_manager_principal().await?;

    let mut no_manage = pm.clone();
    assert!(
        no_manage
            .permissions
            .remove(&McpPermission::SubagentsManage)
    );
    let err = run_code_review(fx.deps(&no_manage), CodeReviewRequest::default()).await;
    assert!(matches!(
        err,
        Err(CodeReviewError::Subagent(ref inner))
            if matches!(inner.as_ref(), SubagentRuntimeError::PermissionDenied(McpPermission::SubagentsManage))
    ));

    let mut no_git_read = pm.clone();
    assert!(no_git_read.permissions.remove(&McpPermission::GitRead));
    let err = run_code_review(fx.deps(&no_git_read), CodeReviewRequest::default()).await;
    assert!(matches!(
        err,
        Err(CodeReviewError::Subagent(ref inner))
            if matches!(inner.as_ref(), SubagentRuntimeError::PermissionDenied(McpPermission::GitRead))
    ));

    let mut tab_principal = pm.clone();
    tab_principal.sub = McpSubject::Tab(TabId::new("tab-1"));
    let err = run_code_review(fx.deps(&tab_principal), CodeReviewRequest::default()).await;
    assert!(matches!(
        err,
        Err(CodeReviewError::Subagent(ref inner))
            if matches!(inner.as_ref(), SubagentRuntimeError::RequiresManagerOrSubagentSession)
    ));

    let mut max_depth = pm.clone();
    max_depth.subagent_depth = MAX_SUBAGENT_DEPTH;
    let err = run_code_review(fx.deps(&max_depth), CodeReviewRequest::default()).await;
    assert!(matches!(
        err,
        Err(CodeReviewError::Subagent(ref inner))
            if matches!(inner.as_ref(), SubagentRuntimeError::DepthLimitExceeded { .. })
    ));

    let mut no_board_read = pm.clone();
    assert!(
        no_board_read
            .permissions
            .remove(&McpPermission::BoardTasksRead)
    );
    let err = run_code_review(
        fx.deps(&no_board_read),
        CodeReviewRequest {
            task_id: Some(1),
            ..CodeReviewRequest::default()
        },
    )
    .await;
    assert!(matches!(
        err,
        Err(CodeReviewError::Subagent(ref inner))
            if matches!(inner.as_ref(), SubagentRuntimeError::PermissionDenied(McpPermission::BoardTasksRead))
    ));

    let unknown_err = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::from([String::from("nonexistent-lens")])),
            ..CodeReviewRequest::default()
        },
    )
    .await;
    assert!(matches!(
        unknown_err,
        Err(CodeReviewError::UnknownLens { ref unknown, .. }) if unknown == &vec![String::from("nonexistent-lens")]
    ));

    let empty_err = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::new()),
            ..CodeReviewRequest::default()
        },
    )
    .await;
    assert!(matches!(
        empty_err,
        Err(CodeReviewError::NoApplicableLenses)
    ));

    fx.finish().await
}

fn seed_task_with_snippet_and_approved_draft(
    fx: &CodeReviewFixture,
    title: &str,
) -> Result<beamshift_core::board::Task, Box<dyn Error>> {
    let task = fx.store.create_task(
        &NewTask {
            project_id: fx.project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: format!("Description for {title}"),
            status: None,
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;
    let snippet = NewTaskSnippet::new(String::from("Verbatim task A snippet quote."), "user")?;
    let created_snippet = fx.store.create_task_snippet(task.id, &snippet, None)?;
    assert_eq!(created_snippet.task_id, task.id);

    let draft_input = NewBoardDraft::new(
        DraftKind::Design,
        "Approved Secret Draft",
        "drafts/approved.html",
        "pm",
    )?;
    let draft = fx.store.create_board_draft(
        DraftTarget::Task(task.id),
        &draft_input,
        &BoardEventActor::user(),
    )?;
    let decided = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Approve, "")?,
    )?;
    assert_eq!(decided.id, draft.id);
    Ok(task)
}

fn assert_reviewer_session_invariants(
    store: &SqliteStore,
    session: &super::fixture::CapturedReviewerSession,
) -> Result<(), Box<dyn Error>> {
    assert!(session.spec.tool_policy.disable_subagents);
    assert!(
        !session
            .principal
            .has_permission(McpPermission::SubagentsManage)
    );
    assert!(
        session
            .principal
            .has_permission(McpPermission::SubagentSubmitResult)
    );
    assert!(
        !session
            .principal
            .has_permission(McpPermission::BoardTasksCreate)
    );
    assert!(
        !session
            .principal
            .has_permission(McpPermission::BoardTasksEditFields)
    );
    assert!(
        !session
            .principal
            .has_permission(McpPermission::BoardCommentsCreate)
    );
    let sys_prompt = session
        .spec
        .system_prompt_append
        .as_deref()
        .ok_or("missing system_prompt_append")?;
    assert!(sys_prompt.contains("strict read-only mode"));
    assert!(!sys_prompt.contains(review_protocol().trim()));
    assert!(!sys_prompt.contains("# Review Protocol"));
    assert!(!sys_prompt.contains("# Beamshift Engineering Guidance"));
    assert!(!sys_prompt.contains("Review Lens:"));
    assert!(!session.session_key.as_str().is_empty());

    let McpSubject::Subagent(subagent_id) = session.principal.sub else {
        return Err("expected subagent principal".into());
    };
    let run = store
        .get_subagent(subagent_id)?
        .ok_or("missing reviewer subagent run")?;
    let blocks = store.list_blocks(run.ledger_conversation_id)?;
    let Some(first_block) = blocks.first() else {
        return Err("missing initial subagent ledger blocks".into());
    };
    assert!(!first_block.frontend_visible);
    assert!(matches!(
        &first_block.payload,
        BlockPayload::SystemPrompt { content } if content == sys_prompt
    ));
    let injection_items = blocks
        .iter()
        .find_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => {
                assert!(block.frontend_visible);
                Some(items)
            }
            _ => None,
        })
        .ok_or("expected visible SubagentStart SkillInjection block in reviewer ledger")?;
    assert_eq!(
        injection_items
            .iter()
            .filter(|item| item.kind == InjectedItemKind::ReviewProtocol)
            .count(),
        1
    );
    assert_eq!(
        injection_items
            .iter()
            .filter(|item| item.kind == InjectedItemKind::ReviewLens)
            .count(),
        1
    );
    assert!(
        injection_items
            .iter()
            .any(|item| item.kind == InjectedItemKind::ReviewProtocol
                && item.content.trim() == review_protocol().trim())
    );
    Ok(())
}

async fn spawn_board_lens_and_capture_prompt(
    fx: &CodeReviewFixture,
    ws: &mut super::fixture::MockWsStream,
    principal: &McpPrincipal,
    task_id: i64,
    lens_id: &'static str,
) -> Result<(Option<String>, String), Box<dyn Error>> {
    let result = run_code_review(
        fx.deps(principal),
        CodeReviewRequest {
            task_id: Some(task_id),
            lenses: Some(BTreeSet::from([String::from(lens_id)])),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    assert_eq!(result.reviewers.len(), 1);
    let sessions = fx.collect_started_sessions(ws, 1).await?;
    assert_reviewer_session_invariants(&fx.store, &sessions[0])?;
    let sys_prompt = sessions[0]
        .spec
        .system_prompt_append
        .as_deref()
        .ok_or("missing system_prompt_append")?;
    assert!(!sys_prompt.contains("Verbatim task A snippet quote."));
    assert!(!sys_prompt.contains("Approved Secret Draft"));
    let ReviewerSpawnOutcome::Spawned { subagent_id, .. } = result.reviewers[0].outcome else {
        return Err("expected reviewer spawn to succeed".into());
    };
    let run = fx
        .store
        .get_subagent(subagent_id)?
        .ok_or("missing reviewer subagent run")?;
    let blocks = fx.store.list_blocks(run.ledger_conversation_id)?;
    let user_prompt = blocks
        .iter()
        .find_map(|block| match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => Some(content.clone()),
            _ => None,
        })
        .ok_or("missing user task prompt block in reviewer ledger")?;
    Ok((result.board_task_key, user_prompt))
}

#[tokio::test]
async fn run_code_review_rejects_unauthorized_task_id_and_gates_board_drafts_read()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-board-gating").await?;
    init_fullstack_backend_diff_repo(&fx.workspace_dir)?;

    let task_a = seed_task_with_snippet_and_approved_draft(&fx, "Authorized task A")?;
    let task_b = fx.store.create_task(
        &NewTask {
            project_id: fx.project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Unauthorized task B"),
            description: String::from("Scope B description"),
            status: None,
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;

    let pm = fx.provision_manager_principal().await?;
    let mut scoped_agent = McpPrincipal::for_role(
        String::from("jti-scoped"),
        pm.sub.clone(),
        fx.project_id.clone(),
        McpRole::OrchestratedAgent,
        String::from("worker"),
    );
    scoped_agent.scoped_task_id = Some(task_a.id);
    scoped_agent
        .permissions
        .extend([McpPermission::SubagentsManage, McpPermission::GitRead]);

    let unauth_err = run_code_review(
        fx.deps(&scoped_agent),
        CodeReviewRequest {
            task_id: Some(task_b.id.as_i64()),
            ..CodeReviewRequest::default()
        },
    )
    .await;
    assert!(matches!(
        unauth_err,
        Err(CodeReviewError::TaskNotFound(id)) if id == task_b.id.as_i64()
    ));

    let board_lens = all_review_lenses()
        .iter()
        .find(|lens| lens.include_board_context())
        .ok_or("expected a lens with include_board_context")?;
    let mut ws = fx.connect_mock_peer().await?;

    let (task_key, prompt_with) =
        spawn_board_lens_and_capture_prompt(&fx, &mut ws, &pm, task_a.id.as_i64(), board_lens.id)
            .await?;
    assert_eq!(task_key.as_deref(), Some(task_a.display_key().as_str()));
    assert!(prompt_with.contains("Verbatim task A snippet quote."));
    assert!(prompt_with.contains("Approved Secret Draft"));

    let mut without_drafts_principal = pm.clone();
    assert!(
        without_drafts_principal
            .permissions
            .remove(&McpPermission::BoardDraftsRead)
    );
    let (_, prompt_without) = spawn_board_lens_and_capture_prompt(
        &fx,
        &mut ws,
        &without_drafts_principal,
        task_a.id.as_i64(),
        board_lens.id,
    )
    .await?;
    assert!(prompt_without.contains("Verbatim task A snippet quote."));
    assert!(!prompt_without.contains("Approved Secret Draft"));

    drop(ws);
    fx.finish().await
}

fn assert_persisted_review_group_and_links(
    store: &SqliteStore,
    result: &CodeReviewResult,
) -> Result<(), Box<dyn Error>> {
    let stored_group = store
        .get_code_review_group(result.review_group_id)?
        .ok_or("missing persisted code review group")?;
    assert_eq!(stored_group.touched_file_count, 1);
    assert!(!stored_group.is_rereview);
    assert!(
        stored_group
            .skipped_lenses
            .iter()
            .any(|lens| lens.id == "ui-copy")
    );
    assert!(result.reviewers.len() >= 2);
    assert_eq!(result.reviewers.len(), result.selected_lenses.len());

    let mut spawned_ids = BTreeSet::new();
    for reviewer in &result.reviewers {
        match &reviewer.outcome {
            ReviewerSpawnOutcome::Spawned { subagent_id, .. } => {
                assert!(spawned_ids.insert(*subagent_id));
                let stored_run = store
                    .get_subagent(*subagent_id)?
                    .ok_or("missing spawned reviewer")?;
                let link = stored_run
                    .review_link
                    .as_ref()
                    .ok_or("expected persisted review_link on reviewer")?;
                assert_eq!(link.review_group_id, result.review_group_id);
                assert_eq!(link.lens_id, reviewer.lens_id);
                assert_eq!(link.lens_title, reviewer.title);
            }
            ReviewerSpawnOutcome::Failed { error } => {
                return Err(format!("unexpected spawn failure: {error}").into());
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn run_code_review_fans_out_parallel_reviewers_without_ui_copy_on_backend_diff()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-fanout").await?;
    init_fullstack_backend_diff_repo(&fx.workspace_dir)?;

    let cc = HarnessId::parse("cc")?;
    let aliased = fx.store.upsert_harness_model_aliases_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[HarnessModelAliasRecord {
            harness: cc.clone(),
            wire_alias: String::from("opus"),
            resolved_model_id: String::from("claude-opus-5-6"),
        }],
    )?;
    assert!(aliased);

    let pm = fx.provision_manager_principal().await?;
    let mut ws = fx.connect_mock_peer().await?;

    let result = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            focus: Some(String::from("Verify token validation logic")),
            author_model: Some(String::from("opus[1m]:high")),
            ..CodeReviewRequest::default()
        },
    )
    .await?;

    assert_eq!(result.author_model.as_deref(), Some("claude-opus-5-6"));
    assert_eq!(result.touched_file_count, 1);
    assert!(!result.diff_truncated);
    assert!(!result.selected_lenses.contains(&"ui-copy"));
    assert!(
        result
            .skipped_lenses
            .iter()
            .any(|lens| lens.id == "ui-copy")
    );
    assert_persisted_review_group_and_links(&fx.store, &result)?;

    let sessions = fx
        .collect_started_sessions(&mut ws, result.reviewers.len())
        .await?;
    assert_eq!(sessions.len(), result.reviewers.len());
    for session in &sessions {
        assert_reviewer_session_invariants(&fx.store, session)?;
        let McpSubject::Subagent(subagent_id) = session.principal.sub else {
            return Err("expected subagent principal".into());
        };
        let run = fx
            .store
            .get_subagent(subagent_id)?
            .ok_or("missing reviewer subagent run")?;
        let blocks = fx.store.list_blocks(run.ledger_conversation_id)?;
        let has_opus_guidance = blocks.iter().any(|block| {
            block.frontend_visible
                && matches!(
                    &block.payload,
                    BlockPayload::SkillInjection {
                        phase: SkillInjectionPhase::SubagentStart,
                        items,
                    } if items.iter().any(|item| {
                        item.kind == InjectedItemKind::ModelGuidance
                            && item.id == "claude-opus"
                            && item.content.contains("claude-opus-5-6")
                    })
                )
        });
        assert!(has_opus_guidance);
    }

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn run_code_review_handles_non_git_workspace_and_unborn_head_end_to_end()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-nongit-e2e").await?;
    fs::create_dir_all(fx.workspace_dir.join("src"))?;
    fs::write(fx.workspace_dir.join("src/lib.rs"), "pub fn ok() {}\n")?;
    let pm = fx.provision_manager_principal().await?;
    let mut ws = fx.connect_mock_peer().await?;

    let non_git = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::from([String::from("correctness")])),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    assert_eq!(non_git.touched_file_count, 0);
    assert_eq!(non_git.reviewers.len(), 1);
    let non_git_sessions = fx.collect_started_sessions(&mut ws, 1).await?;
    assert_eq!(non_git_sessions.len(), 1);

    run_isolated_git(&fx.workspace_dir, &["init"])?;
    run_isolated_git(&fx.workspace_dir, &["add", "src/lib.rs"])?;
    let unborn = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::from([String::from("correctness")])),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    assert_eq!(unborn.touched_file_count, 1);
    assert_eq!(unborn.reviewers.len(), 1);
    let unborn_sessions = fx.collect_started_sessions(&mut ws, 1).await?;
    assert_eq!(unborn_sessions.len(), 1);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn run_code_review_surfaces_partial_spawn_failure_while_returning_succeeded_reviewers()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-partial-fail").await?;
    init_fullstack_backend_diff_repo(&fx.workspace_dir)?;
    let pm = fx.provision_manager_principal().await?;
    let mut ws = fx.connect_mock_peer().await?;

    let subagents_dir = fx
        .runtime
        .manager_vms
        .session_dir(fx.conv_id)
        .join("subagents");
    fs::create_dir_all(&subagents_dir)?;
    fs::write(subagents_dir.join("subagent-2"), "block-second-subagent")?;

    let result = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::from([
                String::from("correctness"),
                String::from("security-privacy"),
            ])),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    assert_eq!(result.reviewers.len(), 2);

    let spawned_count = result
        .reviewers
        .iter()
        .filter(|r| matches!(r.outcome, ReviewerSpawnOutcome::Spawned { .. }))
        .count();
    let failed_errors: Vec<&str> = result
        .reviewers
        .iter()
        .filter_map(|r| {
            if let ReviewerSpawnOutcome::Failed { error } = &r.outcome {
                Some(error.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(spawned_count, 1);
    assert_eq!(failed_errors.len(), 1);
    assert!(!failed_errors[0].is_empty());

    let sessions = fx.collect_started_sessions(&mut ws, 1).await?;
    assert_eq!(sessions.len(), 1);

    drop(ws);
    fx.finish().await
}
