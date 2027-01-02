// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;

use beamshift_core::board::{BoardStore, NewTask, TaskId, TaskStatus};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::project::ProjectId;
use beamshift_core::task_claim::{ClaimIsolationMode, ClaimRevocationReason};
use beamshift_store::{AcquireTaskClaimInput, ForceReleaseTaskClaimInput};

use crate::api::tests::StopVmRouteFixture;
use crate::evidence_storage::read_evidence_metadata;

use super::{
    add_file_evidence_via_mcp, invoke_add_file_evidence, seed_evidence_fixture, tab_principal,
};

async fn assert_rejected_without_staging(
    fixture: &StopVmRouteFixture,
    principal: &McpPrincipal,
    task_id: i64,
) -> Result<(), Box<dyn Error>> {
    let result =
        invoke_add_file_evidence(fixture, principal, task_id, "Rejected", "shot.png").await?;
    assert_eq!(result.is_error, Some(true));
    assert!(!fixture.context.data_dir.join("board-evidence").exists());
    Ok(())
}

fn revoke_claim(
    fixture: &StopVmRouteFixture,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), Box<dyn Error>> {
    let claimed = fixture
        .context
        .store
        .acquire_task_claim(&AcquireTaskClaimInput {
            project_id: principal.project_id.clone(),
            task_id,
            isolation_mode: ClaimIsolationMode::ReadOnly,
            canonical_path: None,
            owner_subject: principal.sub.clone(),
            owner_label: principal.author_label.clone(),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: principal.event_actor(),
        })?;
    assert_eq!(claimed.claim.task_id, task_id);
    let released = fixture
        .context
        .store
        .force_release_task_claim(&ForceReleaseTaskClaimInput {
            project_id: principal.project_id.clone(),
            task_id,
            reason: ClaimRevocationReason::ForceReleased,
            new_owner_label: None,
            return_to_ready: false,
            expected_holder: None,
            write_guard: None,
            actor: principal.event_actor(),
        })?;
    assert!(released.is_some());
    Ok(())
}

fn create_sibling_task(
    fixture: &StopVmRouteFixture,
    project_id: &ProjectId,
) -> Result<TaskId, Box<dyn Error>> {
    Ok(fixture
        .context
        .store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Scoped task"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: None,
                task_type: None,
            },
            None,
        )?
        .id)
}

#[tokio::test]
async fn rejected_evidence_calls_never_stage_files_on_disk() -> Result<(), Box<dyn Error>> {
    let (fixture, project_a, project_b, repo_a, task_id) = seed_evidence_fixture().await?;
    let png = b"\x89PNG\r\n\x1a\nshot-bytes";
    fs::write(repo_a.join("shot.png"), png)?;
    fs::write(fixture.context.data_dir.join("repo-b/shot.png"), png)?;

    let foreign = tab_principal(&project_b);
    assert_rejected_without_staging(&fixture, &foreign, task_id).await?;

    let owner = tab_principal(&project_a);
    assert_rejected_without_staging(&fixture, &owner, 999_999).await?;

    let scoped_task = create_sibling_task(&fixture, &project_a)?;
    let scoped = tab_principal(&project_a).with_scoped_task(scoped_task);
    assert_rejected_without_staging(&fixture, &scoped, task_id).await?;

    revoke_claim(&fixture, &owner, TaskId::new(task_id))?;
    assert_rejected_without_staging(&fixture, &owner, task_id).await?;

    let accepted = invoke_add_file_evidence(
        &fixture,
        &scoped,
        scoped_task.as_i64(),
        "Accepted",
        "shot.png",
    )
    .await?;
    assert_eq!(accepted.is_error, None);
    assert!(fixture.context.data_dir.join("board-evidence").exists());
    Ok(())
}

#[tokio::test]
async fn mount_uris_and_line_references_are_snapshotted() -> Result<(), Box<dyn Error>> {
    let (fixture, project_a, _, repo_a, task_id) = seed_evidence_fixture().await?;
    fs::create_dir_all(repo_a.join("out"))?;
    fs::write(repo_a.join("out/report.html"), "<html>ok</html>")?;
    fs::write(repo_a.join("lib.rs"), "fn main() {}\n")?;

    for (reference, filename) in [
        ("file:///project/out/report.html", "report.html"),
        ("/project/lib.rs:1", "lib.rs"),
        ("lib.rs#L1", "lib.rs"),
    ] {
        let id =
            add_file_evidence_via_mcp(&fixture, &project_a, task_id, "Snapshot", reference).await?;
        let meta = read_evidence_metadata(
            &fixture.context.data_dir,
            &project_a,
            beamshift_core::board_evidence::TaskEvidenceId::new(id),
        )
        .ok_or_else(|| format!("{reference} was not snapshotted"))?;
        assert_eq!(meta.filename, filename);
    }
    Ok(())
}
