// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::DraftScopeKindWire;

use super::model::{
    BoardTaskDraftField, DraftSnapshot, DraftSyncTarget, dtos_to_quotes, merge_draft_snapshots,
    quotes_to_dtos,
};
use super::runs::{
    DraftSyncRun, DraftSyncTone, compute_draft_sync_runs, has_unsynced_text,
    reconcile_dictation_with_unsent_local, should_render_body_mirror,
};
use crate::chat_role::ChatSurfaceRole;

fn run(tone: DraftSyncTone, text: &str) -> DraftSyncRun {
    DraftSyncRun {
        tone,
        text: text.to_owned(),
    }
}

#[test]
fn compute_runs_handles_identical_append_insert_prefix_delete_and_unicode() {
    assert_eq!(compute_draft_sync_runs("", ""), Vec::new());
    assert_eq!(
        compute_draft_sync_runs("hello", "hello"),
        vec![run(DraftSyncTone::Synced, "hello")]
    );
    assert!(!has_unsynced_text("hello", "hello"));

    assert_eq!(
        compute_draft_sync_runs("hello", "hello world"),
        vec![
            run(DraftSyncTone::Synced, "hello"),
            run(DraftSyncTone::Unsynced, " world"),
        ]
    );
    assert!(has_unsynced_text("hello", "hello world"));

    assert_eq!(
        compute_draft_sync_runs("hello world", "hello big world"),
        vec![
            run(DraftSyncTone::Synced, "hello "),
            run(DraftSyncTone::Unsynced, "big "),
            run(DraftSyncTone::Synced, "world"),
        ]
    );

    assert_eq!(
        compute_draft_sync_runs("hello world", "hey world"),
        vec![
            run(DraftSyncTone::Synced, "he"),
            run(DraftSyncTone::Unsynced, "y"),
            run(DraftSyncTone::Synced, " world"),
        ]
    );

    assert_eq!(
        compute_draft_sync_runs("hello world", "hello"),
        vec![run(DraftSyncTone::Synced, "hello")]
    );
    assert!(!has_unsynced_text("hello world", "hello"));

    assert_eq!(
        compute_draft_sync_runs("café 🚀", "café 🎉🚀"),
        vec![
            run(DraftSyncTone::Synced, "café "),
            run(DraftSyncTone::Unsynced, "🎉"),
            run(DraftSyncTone::Synced, "🚀"),
        ]
    );
}

#[test]
fn mirror_hides_during_ime_composition_or_when_synced() {
    assert!(!should_render_body_mirror(false, "same", "same"));
    assert!(should_render_body_mirror(false, "same", "same!"));
    assert!(!should_render_body_mirror(true, "same", "same!"));
}

#[test]
fn dictation_reconciliation_preserves_unsent_local_edits_across_positions_and_utf8() {
    assert_eq!(
        reconcile_dictation_with_unsent_local("Hello", "Hello", "Hello world"),
        "Hello world"
    );
    assert_eq!(
        reconcile_dictation_with_unsent_local("Hello", "Hello!", "Hello world"),
        "Hello world!"
    );
    assert_eq!(
        reconcile_dictation_with_unsent_local("Hello world", "Hi world", "Hello world today"),
        "Hi world today"
    );
    assert_eq!(
        reconcile_dictation_with_unsent_local("café", "café 🚀", "café au lait"),
        "café au lait 🚀"
    );
}

#[test]
fn draft_sync_targets_validate_scopes_and_ids() {
    let scratch = DraftSyncTarget::for_chat(ChatSurfaceRole::ScratchSession, Some("ignored"), None);
    assert_eq!(scratch.project_id, None);
    assert_eq!(scratch.scope_kind, DraftScopeKindWire::ScratchChat);
    assert_eq!(scratch.target_id, "new");
    assert!(scratch.is_valid());

    let invalid_scratch = DraftSyncTarget {
        project_id: Some(String::from("p1")),
        scope_kind: DraftScopeKindWire::ScratchChat,
        target_id: String::from("new"),
    };
    assert!(!invalid_scratch.is_valid());

    let coding = DraftSyncTarget::for_chat(ChatSurfaceRole::CodingSession, Some("p1"), Some(7));
    assert_eq!(coding.scope_kind, DraftScopeKindWire::CodingChat);
    assert_eq!(coding.target_id, "7");
    assert!(coding.is_valid());

    let reply = DraftSyncTarget::for_board_comment("p1", 10, Some(22));
    assert_eq!(reply.scope_kind, DraftScopeKindWire::BoardComment);
    assert_eq!(reply.target_id, "task:10:reply:22");
    assert!(reply.is_valid());

    let title = DraftSyncTarget::for_board_task_field("p1", 5, BoardTaskDraftField::Title);
    assert_eq!(title.target_id, "task:5:title");
    let milestone = DraftSyncTarget::for_board_milestone("p1", None);
    assert_eq!(milestone.target_id, "milestone:new");
}

#[test]
fn snapshot_merge_and_quote_conversions_preserve_order_and_deduplicate() {
    let dtos = quotes_to_dtos(&[String::from("first"), String::new(), String::from("second")]);
    assert_eq!(dtos_to_quotes(&dtos), vec!["first", "second"]);

    let merged = merge_draft_snapshots(
        &DraftSnapshot {
            body: String::from("existing target"),
            title: Some(String::from("Existing title")),
            attachment_ids: vec![String::from("att-existing")],
            quotes: quotes_to_dtos(&[String::from("existing quote")]),
        },
        &DraftSnapshot {
            body: String::from("restored failed"),
            title: None,
            attachment_ids: vec![String::from("att-restored"), String::from("att-existing")],
            quotes: quotes_to_dtos(&[
                String::from("restored quote"),
                String::from("existing quote"),
            ]),
        },
        true,
    );
    assert_eq!(merged.body, "restored failed\n\nexisting target");
    assert_eq!(merged.title.as_deref(), Some("Existing title"));
    assert_eq!(merged.attachment_ids, vec!["att-restored", "att-existing"]);
    assert_eq!(
        dtos_to_quotes(&merged.quotes),
        vec!["restored quote", "existing quote"]
    );
}
