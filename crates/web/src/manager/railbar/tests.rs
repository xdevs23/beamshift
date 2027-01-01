// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{MAX_CONVERSATION_TITLE_CHARS, ManagerConversationDto, TitleRejection};

use crate::chat_role::ChatScope;

use super::chat_list::{ScratchDeleteState, delete_confirmation_copy};
use super::delete_flow::{
    ConfirmDeleteInput, ConfirmDeletePlan, DeleteFlowEffects, DeleteFlowState, DeleteNavigation,
    PendingDelete, UndoTimerAction, plan_confirm_delete,
};
use super::recency::{conversation_timestamp_ms, format_chat_age_with};
use super::rename_flow::{RenameCommit, RenameFlowState, RenameSurface, format_title_rejection};
use super::state::hidden_ids_for_scope;
use super::tree::{
    FilterMode, GuideColumn, LocalCalendarBounds, RecencyGroup, UnreadTracker, build_grouped_tree,
    classify_recency, flatten_tree_ids, pick_next_active_after_delete, visible_effective_parent,
};

const TODAY_START: i64 = 1_765_929_600_000;
const YESTERDAY_START: i64 = TODAY_START - 86_400_000;
const NOW_MS: i64 = TODAY_START + 12 * 3_600_000;

const fn sample_bounds() -> LocalCalendarBounds {
    LocalCalendarBounds {
        now_ms: NOW_MS,
        today_start_ms: TODAY_START,
        yesterday_start_ms: YESTERDAY_START,
        current_year: 2025,
    }
}

fn chat(
    id: i64,
    parent_id: Option<i64>,
    title: Option<&str>,
    preview: &str,
    last_activity_at: i64,
    is_running: bool,
) -> ManagerConversationDto {
    ManagerConversationDto {
        id,
        project_id: Some(String::from("proj-1")),
        scratch: None,
        parent_id,
        inherited_block_count: 0,
        last_processed_block_id: id,
        created_at: last_activity_at,
        board_notifications_enabled: false,
        title: title.map(str::to_owned),
        preview: preview.to_owned(),
        last_activity_at: Some(last_activity_at),
        is_running,
        worktree_id: None,
        worktree_branch: None,
        checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
        checkout_pruned: false,
        task_id: None,
        task_key: None,
        imported_origin: None,
    }
}

#[test]
fn conversation_timestamp_uses_last_activity_or_falls_back_to_created_at() {
    let mut conv = chat(4, None, Some("Topic"), "Preview", 2_000, false);
    conv.created_at = 1_000;
    assert_eq!(conversation_timestamp_ms(&conv), 2_000);

    conv.last_activity_at = None;
    assert_eq!(conversation_timestamp_ms(&conv), 1_000);
}

#[test]
fn recency_grouping_classifies_today_yesterday_earlier_and_missing_bounds() {
    let bounds = Some(sample_bounds());
    assert_eq!(classify_recency(TODAY_START, bounds), RecencyGroup::Today);
    assert_eq!(classify_recency(NOW_MS, bounds), RecencyGroup::Today);
    assert_eq!(
        classify_recency(TODAY_START - 1, bounds),
        RecencyGroup::Yesterday
    );
    assert_eq!(
        classify_recency(YESTERDAY_START, bounds),
        RecencyGroup::Yesterday
    );
    assert_eq!(
        classify_recency(YESTERDAY_START - 1, bounds),
        RecencyGroup::Earlier
    );
    assert_eq!(classify_recency(NOW_MS, None), RecencyGroup::Earlier);
}

#[test]
fn age_formatting_covers_today_yesterday_earlier_and_fallbacks() {
    let bounds = Some(sample_bounds());
    let no_calendar = |_: i64, _: RecencyGroup, _: Option<i32>| None;

    assert_eq!(
        format_chat_age_with(NOW_MS - 15_000, bounds, no_calendar),
        "now"
    );
    assert_eq!(
        format_chat_age_with(NOW_MS - 4 * 60_000, bounds, no_calendar),
        "4m"
    );
    assert_eq!(
        format_chat_age_with(NOW_MS - 3 * 3_600_000, bounds, no_calendar),
        "3h"
    );

    let yesterday_ts = YESTERDAY_START + 18 * 3_600_000 + 42 * 60_000;
    assert_eq!(
        format_chat_age_with(yesterday_ts, bounds, |ts, group, year| {
            assert_eq!(ts, yesterday_ts);
            assert_eq!(group, RecencyGroup::Yesterday);
            assert_eq!(year, Some(2025));
            Some(String::from("18:42"))
        }),
        "18:42"
    );
    assert_eq!(
        format_chat_age_with(yesterday_ts, bounds, no_calendar),
        "Yesterday"
    );

    let earlier_ts = YESTERDAY_START - 4 * 86_400_000;
    assert_eq!(
        format_chat_age_with(earlier_ts, bounds, |ts, group, year| {
            assert_eq!(ts, earlier_ts);
            assert_eq!(group, RecencyGroup::Earlier);
            assert_eq!(year, Some(2025));
            Some(String::from("Dec 12"))
        }),
        "Dec 12"
    );
    assert_eq!(
        format_chat_age_with(earlier_ts, bounds, no_calendar),
        "Earlier"
    );
    assert_eq!(
        format_chat_age_with(NOW_MS, None, |_, group, year| {
            assert_eq!(group, RecencyGroup::Earlier);
            assert_eq!(year, None);
            None
        }),
        "Earlier"
    );
}

#[test]
fn fork_tree_nests_multi_level_forks_with_exact_guide_columns() {
    let bounds = Some(sample_bounds());
    let list = vec![
        chat(
            13,
            None,
            Some("Railbar polish"),
            "Glass tokens",
            NOW_MS - 4 * 60_000,
            false,
        ),
        chat(
            12,
            None,
            Some("Orchestration"),
            "Multiplexing",
            NOW_MS - 18 * 60_000,
            true,
        ),
        chat(
            15,
            Some(12),
            Some("JWT attenuation"),
            "Narrow claims",
            NOW_MS - 9 * 60_000,
            false,
        ),
        chat(
            16,
            Some(15),
            Some("Depth cap"),
            "Edge cases",
            NOW_MS - 3 * 60_000,
            false,
        ),
        chat(
            11,
            Some(12),
            Some("Liveness split"),
            "Predicates",
            NOW_MS - 14 * 60_000,
            false,
        ),
        chat(
            9,
            None,
            Some("Board drafts"),
            "Pagination",
            YESTERDAY_START + 1000,
            false,
        ),
        chat(
            6,
            None,
            Some("Scheduling"),
            "Single loop",
            YESTERDAY_START - 86_400_000,
            false,
        ),
    ];

    let grouped = build_grouped_tree(
        &list,
        &HashSet::new(),
        &HashSet::new(),
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(grouped.len(), 3);
    assert_eq!(grouped[0].group, RecencyGroup::Today);
    assert_eq!(grouped[1].group, RecencyGroup::Yesterday);
    assert_eq!(grouped[2].group, RecencyGroup::Earlier);

    let today_ids: Vec<i64> = grouped[0].items.iter().map(|e| e.conversation.id).collect();
    assert_eq!(today_ids, vec![12, 15, 16, 11, 13]);

    assert!(grouped[0].items[0].guides.is_empty());
    assert_eq!(grouped[0].items[1].guides, vec![GuideColumn::BranchHasNext]);
    assert_eq!(
        grouped[0].items[2].guides,
        vec![GuideColumn::Trunk, GuideColumn::BranchLast]
    );
    assert_eq!(grouped[0].items[3].guides, vec![GuideColumn::BranchLast]);
    assert!(grouped[0].items[4].guides.is_empty());
}

#[test]
fn parent_delete_and_pending_delete_promote_forks_and_undo_restores_parenting() {
    let bounds = Some(sample_bounds());
    let list = vec![
        chat(
            12,
            None,
            Some("Root"),
            "Root preview",
            NOW_MS - 20 * 60_000,
            false,
        ),
        chat(
            15,
            Some(12),
            Some("Child"),
            "Child preview",
            NOW_MS - 10 * 60_000,
            false,
        ),
        chat(
            16,
            Some(15),
            Some("Grandchild"),
            "Grand preview",
            NOW_MS - 5 * 60_000,
            false,
        ),
    ];

    let hidden_middle = HashSet::from([15]);
    let promoted_tree = build_grouped_tree(
        &list,
        &hidden_middle,
        &HashSet::new(),
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&promoted_tree), vec![12, 16]);
    assert_eq!(promoted_tree[0].items[1].effective_parent_id, Some(12));
    assert_eq!(
        promoted_tree[0].items[1].guides,
        vec![GuideColumn::BranchLast]
    );
    assert_eq!(
        visible_effective_parent(&list, &hidden_middle, 16),
        Some(12)
    );

    let hidden_root = HashSet::from([12]);
    let root_deleted_tree = build_grouped_tree(
        &list,
        &hidden_root,
        &HashSet::new(),
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&root_deleted_tree), vec![15, 16]);
    assert_eq!(root_deleted_tree[0].items[0].effective_parent_id, None);
    assert!(root_deleted_tree[0].items[0].guides.is_empty());
    assert_eq!(root_deleted_tree[0].items[1].effective_parent_id, Some(15));
    assert_eq!(
        root_deleted_tree[0].items[1].guides,
        vec![GuideColumn::BranchLast]
    );

    let restored_tree = build_grouped_tree(
        &list,
        &HashSet::new(),
        &HashSet::new(),
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&restored_tree), vec![12, 15, 16]);
    assert_eq!(restored_tree[0].items[2].effective_parent_id, Some(15));
    assert_eq!(
        restored_tree[0].items[2].guides,
        vec![GuideColumn::Empty, GuideColumn::BranchLast]
    );
}

#[test]
fn active_and_search_filters_match_and_promote_orphaned_matching_forks() {
    let bounds = Some(sample_bounds());
    let list = vec![
        chat(
            12,
            None,
            Some("Orchestration"),
            "Multiplexing",
            NOW_MS - 18 * 60_000,
            false,
        ),
        chat(
            15,
            Some(12),
            Some("JWT attenuation"),
            "Narrow claims",
            NOW_MS - 9 * 60_000,
            false,
        ),
        chat(
            16,
            Some(15),
            Some("Depth cap"),
            "Recursion",
            NOW_MS - 3 * 60_000,
            true,
        ),
    ];
    let unread = HashSet::from([15]);

    let active_only = build_grouped_tree(
        &list,
        &HashSet::new(),
        &unread,
        FilterMode::Active,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&active_only), vec![15, 16]);
    assert_eq!(active_only[0].items[0].effective_parent_id, None);
    assert!(active_only[0].items[0].guides.is_empty());
    assert_eq!(active_only[0].items[1].effective_parent_id, Some(15));

    let search_by_id = build_grouped_tree(
        &list,
        &HashSet::new(),
        &unread,
        FilterMode::All,
        "#16",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&search_by_id), vec![16]);
    assert!(search_by_id[0].items[0].guides.is_empty());

    let search_by_preview = build_grouped_tree(
        &list,
        &HashSet::new(),
        &unread,
        FilterMode::All,
        "narrow",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&search_by_preview), vec![15]);
}

#[test]
fn active_chat_deletion_picks_next_then_previous_then_empty_and_announces_name() {
    let bounds = Some(sample_bounds());
    assert_eq!(pick_next_active_after_delete(&[10, 20, 30], 10), Some(20));
    assert_eq!(pick_next_active_after_delete(&[10, 20, 30], 20), Some(30));
    assert_eq!(pick_next_active_after_delete(&[10, 20, 30], 30), Some(20));
    assert_eq!(pick_next_active_after_delete(&[10], 10), None);

    let list = vec![
        chat(20, None, Some("First chat"), "One", NOW_MS - 60_000, false),
        chat(
            10,
            None,
            Some("Second chat"),
            "Two",
            NOW_MS - 120_000,
            false,
        ),
    ];

    let proj_scope = ChatScope::Project(String::from("proj-1"));
    let empty = HashSet::new();
    let plan_first = plan_confirm_delete(&ConfirmDeleteInput {
        scope: &proj_scope,
        conversations: &list,
        hidden_ids: &empty,
        unread_ids: &empty,
        bounds,
        active_conversation_id: Some(20),
        target_id: 20,
        delete_files: false,
    });
    assert_eq!(
        plan_first,
        Some(ConfirmDeletePlan {
            pending: PendingDelete {
                scope: proj_scope.clone(),
                conversation_id: 20,
                title: String::from("First chat"),
                was_active: true,
                delete_files: false,
            },
            next_active_id: Some(10),
            announcement: String::from("Deleted First chat. Switched to Second chat."),
        })
    );

    let only_one = vec![chat(10, None, Some("Last chat"), "Solo", NOW_MS, false)];
    let plan_last = plan_confirm_delete(&ConfirmDeleteInput {
        scope: &proj_scope,
        conversations: &only_one,
        hidden_ids: &empty,
        unread_ids: &empty,
        bounds,
        active_conversation_id: Some(10),
        target_id: 10,
        delete_files: false,
    });
    assert_eq!(
        plan_last,
        Some(ConfirmDeletePlan {
            pending: PendingDelete {
                scope: proj_scope,
                conversation_id: 10,
                title: String::from("Last chat"),
                was_active: true,
                delete_files: false,
            },
            next_active_id: None,
            announcement: String::from("Deleted Last chat. Switched to New chat."),
        })
    );
}

#[test]
fn delete_flow_state_handles_superseding_undo_timer_expiry_and_failure_restore() {
    let bounds = Some(sample_bounds());
    let list = vec![
        chat(30, None, Some("Alpha"), "One", NOW_MS - 60_000, false),
        chat(20, None, Some("Beta"), "Two", NOW_MS - 120_000, false),
        chat(10, None, Some("Gamma"), "Three", NOW_MS - 180_000, false),
    ];
    let empty = HashSet::new();
    let proj_scope = ChatScope::Project(String::from("proj-1"));

    let mut flow = DeleteFlowState::default();
    flow.request_confirm(30);
    assert_eq!(flow.confirming_id, Some(30));
    assert!(flow.cancel_confirm());
    assert_eq!(flow.confirming_id, None);
    assert_eq!(flow.restore_delete_focus_id, Some(30));
    assert!(!flow.cancel_confirm());

    let first_delete = flow.start_pending_delete(&ConfirmDeleteInput {
        scope: &proj_scope,
        conversations: &list,
        hidden_ids: &empty,
        unread_ids: &empty,
        bounds,
        active_conversation_id: Some(30),
        target_id: 30,
        delete_files: false,
    });
    assert_eq!(
        first_delete,
        DeleteFlowEffects {
            commit: None,
            navigation: DeleteNavigation::Select(20),
            timer: UndoTimerAction::Restart,
            announcement: Some(String::from("Deleted Alpha. Switched to Beta.")),
            bump_undo_focus: true,
        }
    );

    let undo_effects = flow.undo_pending();
    assert_eq!(
        undo_effects,
        DeleteFlowEffects {
            commit: None,
            navigation: DeleteNavigation::Select(30),
            timer: UndoTimerAction::Cancel,
            announcement: Some(String::from("Restored Alpha.")),
            bump_undo_focus: false,
        }
    );
    assert_eq!(flow.pending_delete, None);

    let redelete = flow.start_pending_delete(&ConfirmDeleteInput {
        scope: &proj_scope,
        conversations: &list,
        hidden_ids: &empty,
        unread_ids: &empty,
        bounds,
        active_conversation_id: Some(30),
        target_id: 30,
        delete_files: false,
    });
    assert_eq!(redelete.commit, None);
    assert_eq!(redelete.navigation, DeleteNavigation::Select(20));

    let superseding = flow.start_pending_delete(&ConfirmDeleteInput {
        scope: &proj_scope,
        conversations: &list,
        hidden_ids: &empty,
        unread_ids: &empty,
        bounds,
        active_conversation_id: Some(20),
        target_id: 20,
        delete_files: true,
    });
    assert_eq!(
        superseding,
        DeleteFlowEffects {
            commit: Some((proj_scope.clone(), 30, false)),
            navigation: DeleteNavigation::Select(10),
            timer: UndoTimerAction::Restart,
            announcement: Some(String::from("Deleted Beta. Switched to Gamma.")),
            bump_undo_focus: true,
        }
    );
    assert_eq!(
        flow.pending_delete
            .as_ref()
            .map(|item| item.conversation_id),
        Some(20)
    );

    let expiry_commit = flow.commit_pending();
    assert_eq!(
        expiry_commit,
        DeleteFlowEffects {
            commit: Some((proj_scope.clone(), 20, true)),
            navigation: DeleteNavigation::Stay,
            timer: UndoTimerAction::Cancel,
            announcement: None,
            bump_undo_focus: false,
        }
    );
    assert_eq!(flow.pending_delete, None);

    let in_flight = HashSet::from([20]);
    let hidden_during_commit =
        hidden_ids_for_scope(Some(&proj_scope), flow.pending_delete.as_ref(), &in_flight);
    let while_deleting = build_grouped_tree(
        &list,
        &hidden_during_commit,
        &empty,
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&while_deleting), vec![30, 10]);

    let after_failed_commit =
        hidden_ids_for_scope(Some(&proj_scope), flow.pending_delete.as_ref(), &empty);
    let restored_after_failure = build_grouped_tree(
        &list,
        &after_failed_commit,
        &empty,
        FilterMode::All,
        "",
        bounds,
    );
    assert_eq!(flatten_tree_ids(&restored_after_failure), vec![30, 20, 10]);
}

#[test]
fn unread_tracker_ignores_initial_load_marks_background_updates_and_clears_on_select() {
    let mut tracker = UnreadTracker::default();
    let proj_scope = ChatScope::Project(String::from("proj-1"));
    let initial = vec![
        chat(1, None, Some("Active"), "Hello", NOW_MS - 60_000, false),
        chat(2, None, Some("Other"), "Working", NOW_MS - 120_000, true),
    ];
    let hidden = HashSet::new();

    assert!(!tracker.observe_snapshot(Some(&proj_scope), &initial, Some(1), &hidden));
    assert!(tracker.unread_ids().is_empty());

    let updated = vec![
        chat(1, None, Some("Active"), "Still active", NOW_MS, false),
        chat(2, None, Some("Other"), "Finished reply", NOW_MS, false),
    ];
    assert!(tracker.observe_snapshot(Some(&proj_scope), &updated, Some(1), &hidden));
    assert!(!tracker.unread_ids().contains(&1));
    assert!(tracker.unread_ids().contains(&2));

    assert!(tracker.mark_read(2));
    assert!(tracker.unread_ids().is_empty());
}

#[test]
fn inline_rename_flow_normalizes_submits_cancels_and_handles_blur() {
    let mut flow = RenameFlowState::default();
    assert_eq!(flow.cancel(), None);
    assert_eq!(flow.commit(), None);

    flow.start(
        RenameSurface::StageHeader,
        14,
        String::from("Initial title"),
    );
    assert_eq!(
        flow.active.as_ref().map(|item| item.draft.as_str()),
        Some("Initial title")
    );

    flow.set_draft(String::from("  Initial   title  "));
    assert_eq!(
        flow.commit(),
        Some((
            RenameCommit::Unchanged,
            Some((RenameSurface::StageHeader, 14)),
        ))
    );
    assert!(flow.active.is_none());

    flow.start(RenameSurface::RailbarRow, 14, String::from("Initial title"));
    flow.set_draft(String::from("  \u{200B}\u{202E}\u{FEFF}  "));
    assert_eq!(
        flow.commit(),
        Some((RenameCommit::Invalid(TitleRejection::Blank), None))
    );
    assert!(flow.active.is_some());
    assert_eq!(
        format_title_rejection(TitleRejection::Blank),
        "Chat title cannot be empty."
    );

    flow.set_draft("z".repeat(MAX_CONVERSATION_TITLE_CHARS + 1));
    assert_eq!(
        flow.commit(),
        Some((
            RenameCommit::Invalid(TitleRejection::TooLong {
                max_chars: MAX_CONVERSATION_TITLE_CHARS,
                actual_chars: MAX_CONVERSATION_TITLE_CHARS + 1,
            }),
            None,
        ))
    );
    assert!(flow.active.is_some());

    let emoji_title = "🚀".repeat(MAX_CONVERSATION_TITLE_CHARS);
    flow.set_draft(emoji_title.clone());
    assert_eq!(
        flow.commit(),
        Some((
            RenameCommit::Submit {
                conversation_id: 14,
                title: emoji_title,
            },
            Some((RenameSurface::RailbarRow, 14)),
        ))
    );
    assert!(flow.active.is_none());

    flow.start(RenameSurface::RailbarRow, 14, String::from("Initial title"));
    flow.set_draft(String::from("  \"Refined\n  'v2' title\"  "));
    assert_eq!(
        flow.commit(),
        Some((
            RenameCommit::Submit {
                conversation_id: 14,
                title: String::from("\"Refined 'v2' title\""),
            },
            Some((RenameSurface::RailbarRow, 14)),
        ))
    );
    assert!(flow.active.is_none());

    flow.start(
        RenameSurface::StageHeader,
        14,
        String::from("Refined chat title"),
    );
    flow.set_draft(String::from("   "));
    assert_eq!(flow.commit_on_blur(), Some(RenameCommit::Unchanged));
    assert!(flow.active.is_none());

    flow.start(
        RenameSurface::RailbarRow,
        14,
        String::from("Refined chat title"),
    );
    flow.set_draft(String::from("Updated on blur"));
    assert_eq!(
        flow.commit_on_blur(),
        Some(RenameCommit::Submit {
            conversation_id: 14,
            title: String::from("Updated on blur"),
        })
    );
    assert!(flow.active.is_none());

    flow.start(
        RenameSurface::StageHeader,
        14,
        String::from("Updated on blur"),
    );
    flow.cancel_surface(RenameSurface::RailbarRow);
    assert!(flow.active.is_some());
    assert_eq!(flow.cancel(), Some((RenameSurface::StageHeader, 14)));
    assert!(flow.active.is_none());
}

#[test]
fn delete_confirmation_copy_clarifies_imported_scratch_and_forked_child_behavior() {
    assert_eq!(
        delete_confirmation_copy(false, ScratchDeleteState::None, false),
        "Delete this chat?"
    );
    assert_eq!(
        delete_confirmation_copy(true, ScratchDeleteState::None, false),
        "Delete this imported chat? Removes this chat here. Original session stays untouched."
    );

    let with_forks = delete_confirmation_copy(false, ScratchDeleteState::None, true);
    assert!(with_forks.contains("Forked child chats"));
    assert!(with_forks.contains("intact"));

    assert_eq!(
        delete_confirmation_copy(true, ScratchDeleteState::None, true),
        "Delete this imported chat? Removes this chat here. Original session stays untouched, and forked child chats will move up intact."
    );

    let scratch_empty = delete_confirmation_copy(false, ScratchDeleteState::EmptyFolder, false);
    assert!(scratch_empty.contains("empty folder"));
    assert!(!scratch_empty.contains(';'));

    let scratch_non_empty = delete_confirmation_copy(false, ScratchDeleteState::HasFiles, false);
    assert!(scratch_non_empty.contains("keep or delete"));
    assert!(!scratch_non_empty.contains(';'));

    let scratch_with_forks = delete_confirmation_copy(false, ScratchDeleteState::HasFiles, true);
    assert!(scratch_with_forks.contains("keep or delete"));
    assert!(scratch_with_forks.contains("Forked child chats"));
    assert!(!scratch_with_forks.contains(';'));

    let bounds = Some(sample_bounds());
    let list = vec![
        chat(
            12,
            None,
            Some("Parent"),
            "Root",
            NOW_MS - 20 * 60_000,
            false,
        ),
        chat(
            15,
            Some(12),
            Some("Forked child"),
            "Child",
            NOW_MS - 10 * 60_000,
            false,
        ),
    ];
    let grouped = build_grouped_tree(
        &list,
        &HashSet::new(),
        &HashSet::new(),
        FilterMode::All,
        "Parent",
        bounds,
    );
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].items.len(), 1);
    assert_eq!(grouped[0].items[0].conversation.id, 12);
    assert!(grouped[0].items[0].has_forked_children);

    let child_deleted = build_grouped_tree(
        &list,
        &HashSet::from([15]),
        &HashSet::new(),
        FilterMode::All,
        "",
        bounds,
    );
    assert!(!child_deleted[0].items[0].has_forked_children);
}
