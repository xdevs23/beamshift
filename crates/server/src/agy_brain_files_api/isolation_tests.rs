// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;

use axum::http::StatusCode;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{ConversationKind, ForkContinuation, LedgerStore, ReasoningEffort};
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::subagent::{NewSubagentRun, SubagentStore};

use super::test_support::{
    OTHER_AGY_CONV_ID, ResolverFixture, SAMPLE_AGY_CONV_ID, SAMPLE_SHOT_REL, TempDir,
    agy_harness_id, path_str, read_opened_bytes, write_file_with_parents,
};
use crate::scratch;

#[test]
fn isolates_sibling_coding_and_pm_conversations() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);

    let sibling_coding =
        fx.store
            .create_conversation_for_kind(&fx.project_id, ConversationKind::Coding, None)?;
    fx.bind_agy_session(fx.coding_root_conv_id, SAMPLE_AGY_CONV_ID)?;
    fx.bind_agy_session(sibling_coding.id, OTHER_AGY_CONV_ID)?;
    fx.bind_agy_session(fx.pm_conv_id, "00000000-0000-4000-8000-000000000003")?;

    let _file_a = fx.seed_state_file(
        &fx.project_dir,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"conv-a-png",
    )?;
    let _file_b = fx.seed_state_file(
        &fx.project_dir,
        OTHER_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"conv-b-png",
    )?;
    let _file_pm = fx.seed_state_file(
        &fx.project_dir,
        "00000000-0000-4000-8000-000000000003",
        SAMPLE_SHOT_REL,
        b"pm-png",
    )?;

    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"conv-a-png"
    );
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            OTHER_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    assert_eq!(
        fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            "00000000-0000-4000-8000-000000000003",
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}

#[test]
fn allows_subagent_agy_session_for_owning_conversation_only() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);
    let sibling_coding =
        fx.store
            .create_conversation_for_kind(&fx.project_id, ConversationKind::Coding, None)?;

    let subagent = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.coding_root_conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("explorer"),
        task_prompt: String::from("capture screenshot"),
        workspace_subdir: String::new(),
        harness: agy_harness_id()?,
        model: String::from("gemini-test"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let sub_agy_id = "00000000-0000-4000-8000-000000000004";
    fx.bind_agy_session(subagent.ledger_conversation_id, sub_agy_id)?;
    let _sub_file = fx.seed_state_file(
        &fx.project_dir,
        sub_agy_id,
        SAMPLE_SHOT_REL,
        b"subagent-png",
    )?;
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            sub_agy_id,
            SAMPLE_SHOT_REL,
        ))?,
        b"subagent-png"
    );
    assert_eq!(
        fx.open_file(
            p,
            sibling_coding.id,
            ConversationKind::Coding,
            sub_agy_id,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}

#[test]
fn supports_pm_fork_ancestors_and_bounds_depth_to_16_hops() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);

    let pm_parent_ws = fx.data_dir.join(format!(
        "manager-workspaces/conv-{}",
        fx.pm_conv_id.as_i64()
    ));
    fs::create_dir_all(&pm_parent_ws)?;
    fx.bind_agy_session(fx.pm_conv_id, SAMPLE_AGY_CONV_ID)?;
    let _pm_parent = fx.seed_state_file(
        &pm_parent_ws,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"pm-parent-png",
    )?;

    let pm_child = fx.store.fork_conversation(fx.pm_conv_id)?;
    let pm_child_ws = fx
        .data_dir
        .join(format!("manager-workspaces/conv-{}", pm_child.id.as_i64()));
    fs::create_dir_all(&pm_child_ws)?;
    fx.bind_agy_session(pm_child.id, OTHER_AGY_CONV_ID)?;
    let _pm_child = fx.seed_state_file(
        &pm_child_ws,
        OTHER_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"pm-child-png",
    )?;

    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            pm_child.id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"pm-parent-png"
    );
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            pm_child.id,
            ConversationKind::Manager,
            OTHER_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"pm-child-png"
    );
    assert_eq!(
        fx.open_file(
            p,
            fx.pm_conv_id,
            ConversationKind::Manager,
            OTHER_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let mut hop_conv_id = pm_child.id;
    for _ in 0..15 {
        hop_conv_id = fx.store.fork_conversation(hop_conv_id)?.id;
    }
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            hop_conv_id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"pm-parent-png"
    );
    let hop_17 = fx.store.fork_conversation(hop_conv_id)?;
    assert_eq!(
        fx.open_file(
            p,
            hop_17.id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}

#[test]
fn supports_scratch_fork_ancestors() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    fx.bind_agy_session(fx.scratch_conv_id, SAMPLE_AGY_CONV_ID)?;
    let _scratch_parent = fx.seed_state_file(
        &fx.scratch_dir_guard.path,
        SAMPLE_AGY_CONV_ID,
        SAMPLE_SHOT_REL,
        b"scratch-parent-png",
    )?;
    let child_scratch_session = scratch::create_scratch_session_with_check(|_| false)?;
    let child_scratch_guard = TempDir::from_existing(child_scratch_session.dir.clone());
    let (child_scratch_conv, _) = fx.store.fork_scratch_continuation(
        fx.scratch_conv_id,
        &child_scratch_session.name,
        &path_str(&child_scratch_guard.path)?,
        ForkContinuation::Edit {
            up_to_block_id: None,
            blocks: Vec::new(),
        },
    )?;
    assert_eq!(child_scratch_conv.parent_id, Some(fx.scratch_conv_id));
    assert_eq!(
        read_opened_bytes(fx.open_file(
            None,
            child_scratch_conv.id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"scratch-parent-png"
    );

    let detached_session = scratch::create_scratch_session_with_check(|_| false)?;
    let detached_guard = TempDir::from_existing(detached_session.dir.clone());
    let (detached_scratch, _) = fx.store.fork_scratch_continuation(
        fx.scratch_conv_id,
        &detached_session.name,
        &path_str(&detached_guard.path)?,
        ForkContinuation::NewThread {
            up_to_block_id: None,
            blocks: Vec::new(),
        },
    )?;
    assert_eq!(detached_scratch.parent_id, None);
    assert_eq!(
        fx.open_file(
            None,
            detached_scratch.id,
            ConversationKind::Scratch,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}

#[test]
fn supports_validated_resume_imported_agy_sessions_and_fork_children() -> Result<(), Box<dyn Error>>
{
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);

    let host_store = fx.home_dir.join(".gemini/antigravity-cli");
    write_file_with_parents(
        &host_store
            .join("brain")
            .join(SAMPLE_AGY_CONV_ID)
            .join(SAMPLE_SHOT_REL),
        b"resumed-host-png",
    )?;
    write_file_with_parents(
        &host_store
            .join("brain")
            .join(OTHER_AGY_CONV_ID)
            .join(SAMPLE_SHOT_REL),
        b"other-host-secret",
    )?;

    let imported_pm = fx
        .store
        .import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: fx.project_id.clone(),
            kind: ConversationKind::Manager,
            worktree_id: None,
            in_tree: false,
            harness: agy_harness_id()?,
            source_session_id: HarnessSessionId::new(SAMPLE_AGY_CONV_ID),
            import_mode: TerminalSessionImportMode::Resume,
            source_root: path_str(&host_store)?,
            history_truncated: false,
            imported_turn_count: 1,
            initial_blocks: Vec::new(),
        })?;

    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            imported_pm.conversation.id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"resumed-host-png"
    );
    assert_eq!(
        fx.open_file(
            p,
            imported_pm.conversation.id,
            ConversationKind::Manager,
            OTHER_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let forked_from_resume = fx.store.fork_conversation(imported_pm.conversation.id)?;
    assert_eq!(
        read_opened_bytes(fx.open_file(
            p,
            forked_from_resume.id,
            ConversationKind::Manager,
            SAMPLE_AGY_CONV_ID,
            SAMPLE_SHOT_REL,
        ))?,
        b"resumed-host-png"
    );
    Ok(())
}

#[test]
fn blocks_untrusted_and_symlinked_resume_source_roots() -> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let p = Some(&fx.project_id);
    let host_store = fx.home_dir.join(".gemini/antigravity-cli");
    fs::create_dir_all(&host_store)?;

    let rogue_root = fx.dir.path.join("rogue-source-root");
    let rogue_id = "00000000-0000-4000-8000-000000000005";
    write_file_with_parents(
        &rogue_root
            .join("brain")
            .join(rogue_id)
            .join(SAMPLE_SHOT_REL),
        b"rogue-secret",
    )?;
    let rogue_import = fx
        .store
        .import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: fx.project_id.clone(),
            kind: ConversationKind::Coding,
            worktree_id: None,
            in_tree: false,
            harness: agy_harness_id()?,
            source_session_id: HarnessSessionId::new(rogue_id),
            import_mode: TerminalSessionImportMode::Resume,
            source_root: path_str(&rogue_root)?,
            history_truncated: false,
            imported_turn_count: 1,
            initial_blocks: Vec::new(),
        })?;
    assert_eq!(
        fx.open_file(
            p,
            rogue_import.conversation.id,
            ConversationKind::Coding,
            rogue_id,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );

    let symlink_root = fx.dir.path.join("symlink-source-root");
    symlink(&host_store, &symlink_root)?;
    let symlink_id = "00000000-0000-4000-8000-000000000006";
    write_file_with_parents(
        &host_store
            .join("brain")
            .join(symlink_id)
            .join(SAMPLE_SHOT_REL),
        b"symlink-root-secret",
    )?;
    let symlink_import =
        fx.store
            .import_terminal_session_conversation(&ImportTerminalSessionTx {
                project_id: fx.project_id.clone(),
                kind: ConversationKind::Coding,
                worktree_id: None,
                in_tree: false,
                harness: agy_harness_id()?,
                source_session_id: HarnessSessionId::new(symlink_id),
                import_mode: TerminalSessionImportMode::Resume,
                source_root: path_str(&symlink_root)?,
                history_truncated: false,
                imported_turn_count: 1,
                initial_blocks: Vec::new(),
            })?;
    assert_eq!(
        fx.open_file(
            p,
            symlink_import.conversation.id,
            ConversationKind::Coding,
            symlink_id,
            SAMPLE_SHOT_REL,
        )
        .err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    Ok(())
}
