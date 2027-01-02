// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;

use axum::http::StatusCode;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

use super::test_support::{
    ResolverFixture, SAMPLE_AGY_CONV_ID, SAMPLE_PNG_BYTES, SAMPLE_SHOT_REL, agy_harness_id,
    path_str, read_opened_bytes, write_file_with_parents,
};

#[test]
fn resolves_state_home_across_manager_coding_and_scratch() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    for conv_id in [
        fx.pm_conv_id,
        fx.coding_root_conv_id,
        fx.coding_wt_conv_id,
        fx.scratch_conv_id,
    ] {
        fx.bind_agy_session(conv_id, SAMPLE_AGY_CONV_ID)?;
    }

    let pm_workspace = fx.data_dir.join(format!(
        "manager-workspaces/conv-{}",
        fx.pm_conv_id.as_i64()
    ));
    fs::create_dir_all(&pm_workspace)?;

    let _pm = fx.seed_state_file(&pm_workspace, SAMPLE_AGY_CONV_ID, SAMPLE_SHOT_REL, b"pm")?;
    let _root = fx.seed_state_file(
        &fx.project_dir,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"coding-root",
    )?;
    let _wt = fx.seed_state_file(
        &fx.wt_dir,
        SAMPLE_AGY_CONV_ID,
        "scratch/capture/wt-shot.png",
        b"coding-wt",
    )?;
    let _scratch = fx.seed_state_file(
        &fx.scratch_dir_guard.path,
        SAMPLE_AGY_CONV_ID,
        "scratch/capture/scratch-shot.png",
        b"scratch",
    )?;

    let p = Some(&fx.project_id);
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.pm_conv_id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"pm"
    );
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"coding-root"
    );
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            "scratch/capture/wt-shot.png",
        ))?,
        b"coding-wt"
    );
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    assert_eq!(
        read_opened_bytes(fx.open_file(
            None,
            fx.scratch_conv_id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            "scratch/capture/scratch-shot.png",
        ))?,
        b"scratch"
    );
    Ok(())
}

#[test]
fn prefers_fork_state_dir_and_rejects_symlinks_with_uniform_not_found() -> Result<(), Box<dyn Error>>
{
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);
    fx.bind_agy_session(fx.coding_root_conv_id, SAMPLE_AGY_CONV_ID)?;
    let _state = fx.seed_state_file(
        &fx.project_dir,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"state-home-png",
    )?;

    let brain_root = fx
        .data_dir
        .join(format!("sessions/conv-{}", fx.coding_root_conv_id.as_i64()))
        .join("agy-state/brain")
        .join(SAMPLE_AGY_CONV_ID);
    write_file_with_parents(&brain_root.join(SAMPLE_SHOT_REL), b"fork-priority-png")?;
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"fork-priority-png"
    );

    let internal_log = brain_root.join(".system_generated/logs/transcript.jsonl");
    write_file_with_parents(&internal_log, b"{\"secret\":true}\n")?;
    symlink(&internal_log, brain_root.join("sneaky.png"))?;
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            "sneaky.png",
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let outside_secret = fx.dir.path.join("outside.png");
    fs::write(&outside_secret, b"outside")?;
    symlink(&outside_secret, brain_root.join("escape.png"))?;
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            "escape.png",
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}

#[test]
fn checkout_pruned_coding_does_not_fallback_to_project_root_but_allows_fork_and_resume()
-> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);

    fx.bind_agy_session(fx.coding_wt_conv_id, SAMPLE_AGY_CONV_ID)?;
    let _root_file = fx.seed_state_file(
        &fx.project_dir,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"project-root-bytes",
    )?;
    assert!(
        fx.store
            .mark_conversation_checkout_pruned(fx.coding_wt_conv_id)?
    );
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let fork_file = fx
        .data_dir
        .join(format!("sessions/conv-{}", fx.coding_wt_conv_id.as_i64()))
        .join("agy-state/brain")
        .join(SAMPLE_AGY_CONV_ID)
        .join(SAMPLE_SHOT_REL);
    write_file_with_parents(&fork_file, b"pruned-fork-bytes")?;
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"pruned-fork-bytes"
    );

    let host_store = fx.home_dir.join(".gemini/antigravity-cli");
    let resume_id = "00000000-0000-4000-8000-000000000009";
    write_file_with_parents(
        &host_store
            .join("brain")
            .join(resume_id)
            .join(SAMPLE_SHOT_REL),
        b"pruned-resume-bytes",
    )?;
    let imported = fx
        .store
        .import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: fx.project_id.clone(),
            kind: ConversationKind::Coding,
            worktree_id: None,
            in_tree: false,
            harness: agy_harness_id()?,
            source_session_id: HarnessSessionId::new(resume_id),
            import_mode: TerminalSessionImportMode::Resume,
            source_root: path_str(&host_store)?,
            history_truncated: false,
            imported_turn_count: 1,
            initial_blocks: Vec::new(),
        })?;
    assert!(
        fx.store
            .mark_conversation_checkout_pruned(imported.conversation.id)?
    );
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            imported.conversation.id,
            ConversationKind::Coding,
            resume_id,
            SAMPLE_SHOT_REL,
        ))?,
        b"pruned-resume-bytes"
    );
    Ok(())
}

#[test]
fn validates_scratch_dir_and_rejects_scratch_dir_registered_as_project()
-> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    fx.bind_agy_session(fx.scratch_conv_id, SAMPLE_AGY_CONV_ID)?;
    let _seeded = fx.seed_state_file(
        &fx.scratch_dir_guard.path,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        SAMPLE_PNG_BYTES,
    )?;

    assert_eq!(
        read_opened_bytes(fx.open_file(
            None,
            fx.scratch_conv_id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        SAMPLE_PNG_BYTES
    );

    let foreign_dir = fx.dir.path.join("not-under-scratch-root");
    fs::create_dir_all(&foreign_dir)?;
    let (foreign_scratch, _) =
        fx.store
            .create_scratch_conversation("foreign", &path_str(&foreign_dir)?, &[])?;
    fx.bind_agy_session(foreign_scratch.id, SAMPLE_AGY_CONV_ID)?;
    let _foreign_file = fx.seed_state_file(
        &foreign_dir,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        SAMPLE_PNG_BYTES,
    )?;
    assert_eq!(
        fx.open_file(
            None,
            foreign_scratch.id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let registered = fx.store.create_project(&NewProject {
        id: ProjectId::new("promoted-scratch"),
        name: String::from("Promoted"),
        root_path: path_str(&fx.scratch_dir_guard.path)?,
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(registered.id.as_str(), "promoted-scratch");

    assert_eq!(
        fx.open_file(
            None,
            fx.scratch_conv_id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}
