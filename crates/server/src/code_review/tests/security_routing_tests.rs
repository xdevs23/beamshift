// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;

use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::subagent::SubagentStore;

use super::super::{CodeReviewRequest, ReviewerSpawnOutcome, run_code_review};
use super::fixture::{CodeReviewFixture, run_isolated_git};

fn catalog_model(harness: &HarnessId, id: &str, name: &str) -> CatalogModel {
    CatalogModel {
        harness: harness.clone(),
        id: id.to_owned(),
        name: name.to_owned(),
        provider: None,
        context: Some(String::from("200k")),
        default_effort: ReasoningEffort::Medium,
        supported_efforts: vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
    }
}

fn seed_security_review_repo_and_roles(fx: &CodeReviewFixture) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(fx.workspace_dir.join("src"))?;
    run_isolated_git(&fx.workspace_dir, &["init"])?;
    fs::write(
        fx.workspace_dir.join("src/auth.rs"),
        "pub fn verify(token: &str) -> bool { !token.is_empty() }\n",
    )?;
    run_isolated_git(&fx.workspace_dir, &["add", "."])?;
    run_isolated_git(
        &fx.workspace_dir,
        &["commit", "--no-gpg-sign", "-m", "Init"],
    )?;
    fs::write(
        fx.workspace_dir.join("src/auth.rs"),
        "pub fn verify(token: &str) -> bool { token.len() > 12 }\n",
    )?;

    let pi = HarnessId::parse("pi")?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model(&pi, "pi-fast", "Pi Fast"),
            catalog_model(&pi, "pi-reviewer", "Pi Reviewer"),
            catalog_model(&pi, "pi-security", "Pi Security"),
            catalog_model(&pi, "pi-explicit", "Pi Explicit"),
        ],
    )?);
    fx.store.set_model_role_default(
        ModelRole::CodeReviewer,
        &[RoleModelEntry::Specific {
            harness: pi.clone(),
            model_id: String::from("pi-reviewer"),
            reasoning_effort: ReasoningEffort::Medium,
        }],
    )?;
    fx.store.set_model_role_default(
        ModelRole::Security,
        &[RoleModelEntry::Specific {
            harness: pi,
            model_id: String::from("pi-security"),
            reasoning_effort: ReasoningEffort::High,
        }],
    )?;
    Ok(())
}

#[tokio::test]
async fn run_code_review_routes_security_privacy_lens_to_security_model_role()
-> Result<(), Box<dyn Error>> {
    let fx = CodeReviewFixture::new("beamshift-codereview-security-role").await?;
    seed_security_review_repo_and_roles(&fx)?;

    let pm = fx.provision_manager_principal().await?;
    let mut ws = fx.connect_mock_peer().await?;

    let routed = run_code_review(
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
    assert_eq!(routed.reviewers.len(), 2);

    let mut outcomes_by_lens = BTreeMap::new();
    for reviewer in &routed.reviewers {
        let ReviewerSpawnOutcome::Spawned {
            subagent_id,
            model,
            reasoning_effort,
            ..
        } = &reviewer.outcome
        else {
            return Err(format!("lens {} failed to spawn", reviewer.lens_id).into());
        };
        let prev = outcomes_by_lens.insert(
            reviewer.lens_id,
            (*subagent_id, model.as_str().to_owned(), *reasoning_effort),
        );
        assert!(prev.is_none());
    }

    let (correctness_id, correctness_model, correctness_effort) = outcomes_by_lens
        .get("correctness")
        .ok_or("missing correctness lens outcome")?;
    assert_eq!(correctness_model, "pi-reviewer");
    assert_eq!(*correctness_effort, ReasoningEffortLevel::Medium);

    let (security_id, security_model, security_effort) =
        outcomes_by_lens
            .get("security-privacy")
            .ok_or("missing security-privacy lens outcome")?;
    assert_eq!(security_model, "pi-security");
    assert_eq!(*security_effort, ReasoningEffortLevel::High);

    let sessions = fx.collect_started_sessions(&mut ws, 2).await?;
    let mut models_by_id = BTreeMap::new();
    for session in sessions {
        assert!(session.spec.tool_policy.read_only && session.spec.tool_policy.disable_subagents);
        let McpSubject::Subagent(subagent_id) = session.principal.sub else {
            return Err("expected subagent principal".into());
        };
        let run = fx
            .store
            .get_subagent(subagent_id)?
            .ok_or("missing subagent run")?;
        assert_eq!(run.model, session.spec.model);
        assert!(
            models_by_id
                .insert(subagent_id, session.spec.model)
                .is_none()
        );
    }
    assert_eq!(
        models_by_id.get(correctness_id).map(String::as_str),
        Some("pi-reviewer")
    );
    assert_eq!(
        models_by_id.get(security_id).map(String::as_str),
        Some("pi-security")
    );

    let overridden = run_code_review(
        fx.deps(&pm),
        CodeReviewRequest {
            lenses: Some(BTreeSet::from([String::from("security-privacy")])),
            model: Some(String::from("pi-explicit")),
            ..CodeReviewRequest::default()
        },
    )
    .await?;
    let ReviewerSpawnOutcome::Spawned { model, .. } = &overridden.reviewers[0].outcome else {
        return Err("expected explicit-model security lens spawn to succeed".into());
    };
    assert_eq!(model.as_str(), "pi-explicit");
    let explicit_sessions = fx.collect_started_sessions(&mut ws, 1).await?;
    assert_eq!(explicit_sessions[0].spec.model, "pi-explicit");
    assert!(explicit_sessions[0].spec.tool_policy.read_only);

    drop(ws);
    fx.finish().await
}
