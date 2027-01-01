// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;

use crate::access::AccessLinkId;
use crate::attachment::StoredAttachment;
use crate::board::{
    BoardAuthor, FieldPatch, MilestoneDependencyId, MilestoneId, NewMilestoneDependency, NewTask,
    NewTaskRelation, SnippetWriteGuard, TaskId, TaskPatch, TaskRelationId, TaskRelationKind,
    TaskStatus, TaskStatusGuard, TaskStatusTransition, TaskTrack, TaskType, TaskWriteGuard,
};
use crate::board_comment::{CommentAttachmentId, CommentBlock, TaskCommentId};
use crate::board_draft::{
    DraftId, DraftKind, DraftSlug, DraftStatus, DraftTarget, StoredDraftStatus,
};
use crate::board_event::{BoardEventActor, BoardEventKind};
use crate::board_evidence::{TaskEvidenceId, TaskEvidenceKind};
use crate::board_request::{TaskRequestId, TaskRequestStatus};
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::task_snippet::TaskSnippetId;

use super::{
    BoardEntityIdAllocator, BoardEntityKind, BoardEntry, BoardFact, BoardFold,
    BoardLedgerAppendResult, BoardLedgerCommitError, BoardLedgerFoldError, BoardLedgerPlannedWrite,
    BoardLedgerStore, BoardLinkError, BoardRowId, BoardRuleError, BoardTransitionError,
    InMemoryBoardLedgerError, InMemoryBoardLedgerStore, NewBoardEntry, TaskWriteRefusal,
    copy_all_project_ledgers, copy_project_ledger, derive_board_events_since, fold_board,
    plan_create_milestone_dependency, plan_create_task, plan_create_task_relation,
    plan_delete_task_relation, plan_update_task, validate_comment_write, validate_draft_decision,
    validate_draft_write_guarded, validate_request_resolution, validate_snippet_write,
};

fn project(name: &str) -> ProjectId {
    ProjectId::new(name)
}

fn entry(
    row_id: i64,
    project_id: &ProjectId,
    created_at: i64,
    facts: Vec<BoardFact>,
) -> Result<BoardEntry, BoardLedgerFoldError> {
    BoardEntry::new(
        BoardRowId::new(row_id),
        project_id.clone(),
        BoardEventActor::user(),
        created_at,
        facts,
    )
}

fn task_facts(
    task_id: TaskId,
    title: &str,
    parent_task_id: Option<TaskId>,
    status: Option<TaskStatus>,
) -> Vec<BoardFact> {
    let mut facts = vec![
        BoardFact::TaskTitle {
            task_id,
            title: title.to_owned(),
        },
        BoardFact::TaskDescription {
            task_id,
            description: String::new(),
        },
        BoardFact::TaskStoredStatus { task_id, status },
        BoardFact::TaskTrack {
            task_id,
            track: TaskTrack::Manual,
        },
        BoardFact::TaskType {
            task_id,
            task_type: TaskType::Feature,
        },
    ];
    if let Some(pid) = parent_task_id {
        facts.push(BoardFact::TaskParent {
            task_id,
            parent_task_id: Some(pid),
        });
    }
    facts
}

fn attachment_facts(task_id: TaskId, conv_id: ConversationId) -> Vec<BoardFact> {
    let snippet_id = TaskSnippetId::new(1);
    let comment_id = TaskCommentId::new(1);
    let reply_id = TaskCommentId::new(2);
    let draft_id = DraftId::new(1);
    let evidence_id = TaskEvidenceId::new(1);
    let request_id = TaskRequestId::new(1);
    vec![
        BoardFact::SnippetTask {
            snippet_id,
            task_id,
        },
        BoardFact::SnippetContent {
            snippet_id,
            content: String::from("quoted text"),
        },
        BoardFact::SnippetSource {
            snippet_id,
            source: Some(String::from("Manager chat")),
        },
        BoardFact::CommentTask {
            comment_id,
            task_id,
        },
        BoardFact::CommentAuthor {
            comment_id,
            author: BoardAuthor::user(),
        },
        BoardFact::CommentBlock {
            comment_id,
            position: 0,
            block: Some(CommentBlock::Text {
                content: String::from("parent comment"),
            }),
        },
        BoardFact::CommentTask {
            comment_id: reply_id,
            task_id,
        },
        BoardFact::CommentParent {
            comment_id: reply_id,
            parent_comment_id: Some(comment_id),
        },
        BoardFact::CommentAuthor {
            comment_id: reply_id,
            author: BoardAuthor::user(),
        },
        BoardFact::CommentBlock {
            comment_id: reply_id,
            position: 0,
            block: Some(CommentBlock::Attachment {
                attachment_id: CommentAttachmentId::new("att-1"),
                attachment: StoredAttachment {
                    storage_name: String::from("att-1.png"),
                    display_name: String::from("wireframe.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 2048,
                },
            }),
        },
        BoardFact::DraftTarget {
            draft_id,
            target: DraftTarget::Task(task_id),
        },
        BoardFact::DraftKind {
            draft_id,
            kind: DraftKind::Design,
        },
        BoardFact::DraftTitle {
            draft_id,
            title: String::from("Mockup"),
        },
        BoardFact::DraftFilePath {
            draft_id,
            file_path: String::from("drafts/mockup.html"),
        },
        BoardFact::DraftLastTouchedConversation {
            draft_id,
            conversation_id: Some(conv_id),
        },
        BoardFact::EvidenceTask {
            evidence_id,
            task_id,
        },
        BoardFact::EvidenceKind {
            evidence_id,
            kind: TaskEvidenceKind::Command,
        },
        BoardFact::EvidenceTitle {
            evidence_id,
            title: String::from("cargo test"),
        },
        BoardFact::RequestTask {
            request_id,
            task_id,
        },
        BoardFact::RequestQuestion {
            request_id,
            question: String::from("Ship?"),
        },
    ]
}

#[test]
fn subtask_numbering_survives_deletes_and_noop_reparents() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-numbering-delete");
    let parent_10 = TaskId::new(10);
    let sub_a = TaskId::new(11);
    let sub_b = TaskId::new(12);
    let sub_c = TaskId::new(13);
    let sub_d = TaskId::new(14);
    let sub_e = TaskId::new(15);

    let entries = vec![
        entry(
            1,
            &proj,
            100,
            task_facts(parent_10, "Parent", None, Some(TaskStatus::InProgress)),
        )?,
        entry(2, &proj, 101, task_facts(sub_a, "A", Some(parent_10), None))?,
        entry(3, &proj, 102, task_facts(sub_b, "B", Some(parent_10), None))?,
        entry(4, &proj, 103, task_facts(sub_c, "C", Some(parent_10), None))?,
        entry(5, &proj, 104, task_facts(sub_d, "D", Some(parent_10), None))?,
        entry(
            6,
            &proj,
            105,
            vec![BoardFact::TaskDeleted {
                task_id: sub_c,
                deleted: true,
            }],
        )?,
        entry(
            7,
            &proj,
            106,
            vec![BoardFact::TaskParent {
                task_id: sub_d,
                parent_task_id: Some(parent_10),
            }],
        )?,
        entry(8, &proj, 107, task_facts(sub_e, "E", Some(parent_10), None))?,
    ];

    let fold = fold_board(proj.clone(), &entries)?;
    assert_eq!(fold.subtask_number(sub_a), Some(1));
    assert_eq!(fold.subtask_number(sub_b), Some(2));
    assert_eq!(fold.subtask_number(sub_c), None);
    assert_eq!(fold.raw_subtask_number(sub_c), Some(3));
    assert_eq!(fold.subtask_number(sub_d), Some(4));
    assert_eq!(fold.task_display_key(sub_d).as_deref(), Some("#10.4"));
    assert_eq!(
        fold.visible_task(sub_d).and_then(|t| t.parent_task_id),
        Some(parent_10)
    );
    assert_eq!(fold.subtask_number(sub_e), Some(5));
    assert_eq!(fold.task_display_key(sub_e).as_deref(), Some("#10.5"));

    let mut incremental = BoardFold::new(proj);
    for item in &entries {
        incremental.apply_entry(item)?;
    }
    assert_eq!(incremental, fold);
    assert_eq!(incremental.to_project_board(), fold.to_project_board());
    Ok(())
}

#[test]
fn subtask_numbering_handles_older_reparent_unnest_renest_and_cross_parent_move()
-> Result<(), Box<dyn Error>> {
    let proj = project("proj-numbering-reparent");
    let older_task_2 = TaskId::new(2);
    let parent_10 = TaskId::new(10);
    let parent_20 = TaskId::new(20);
    let sub_11 = TaskId::new(11);
    let sub_12 = TaskId::new(12);

    let entries = vec![
        entry(
            1,
            &proj,
            100,
            task_facts(older_task_2, "Old task", None, Some(TaskStatus::Recorded)),
        )?,
        entry(
            2,
            &proj,
            101,
            task_facts(parent_10, "P10", None, Some(TaskStatus::InProgress)),
        )?,
        entry(
            3,
            &proj,
            102,
            task_facts(parent_20, "P20", None, Some(TaskStatus::InProgress)),
        )?,
        entry(
            4,
            &proj,
            103,
            task_facts(sub_11, "S11", Some(parent_10), None),
        )?,
        entry(
            5,
            &proj,
            104,
            task_facts(sub_12, "S12", Some(parent_10), None),
        )?,
        entry(
            6,
            &proj,
            105,
            vec![
                BoardFact::TaskParent {
                    task_id: older_task_2,
                    parent_task_id: Some(parent_10),
                },
                BoardFact::TaskStoredStatus {
                    task_id: older_task_2,
                    status: None,
                },
            ],
        )?,
        entry(
            7,
            &proj,
            106,
            vec![BoardFact::TaskParent {
                task_id: sub_11,
                parent_task_id: None,
            }],
        )?,
        entry(
            8,
            &proj,
            107,
            vec![BoardFact::TaskParent {
                task_id: sub_11,
                parent_task_id: Some(parent_10),
            }],
        )?,
        entry(
            9,
            &proj,
            108,
            vec![BoardFact::TaskParent {
                task_id: sub_12,
                parent_task_id: Some(parent_20),
            }],
        )?,
    ];

    let fold = fold_board(proj, &entries)?;
    assert_eq!(
        fold.task_display_key(older_task_2).as_deref(),
        Some("#10.3")
    );
    assert_eq!(fold.task_display_key(sub_11).as_deref(), Some("#10.4"));
    assert_eq!(fold.task_display_key(sub_12).as_deref(), Some("#20.1"));
    assert_eq!(
        fold.visible_task(sub_12).and_then(|t| t.parent_task_id),
        Some(parent_20)
    );
    assert_eq!(fold.subtask_number(sub_12), Some(1));
    Ok(())
}

#[test]
fn fold_rejects_recorded_and_ready_stored_status_on_subtasks() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-subtask-status-guard");
    let parent = TaskId::new(10);
    let sub = TaskId::new(11);
    let standalone = TaskId::new(12);

    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        task_facts(parent, "Parent", None, Some(TaskStatus::InProgress)),
    )?)?;

    for bad_status in [TaskStatus::Recorded, TaskStatus::Ready] {
        let bad_create = entry(
            2,
            &proj,
            101,
            task_facts(sub, "Bad sub", Some(parent), Some(bad_status)),
        )?;
        let snapshot = fold.clone();
        assert_eq!(
            fold.apply_entry(&bad_create),
            Err(BoardLedgerFoldError::InvalidSubtaskStoredStatus {
                task_id: sub,
                status: bad_status,
            })
        );
        assert_eq!(fold, snapshot);
    }

    fold.apply_entry(&entry(
        2,
        &proj,
        102,
        task_facts(sub, "Valid sub", Some(parent), Some(TaskStatus::InProgress)),
    )?)?;
    for bad_status in [TaskStatus::Recorded, TaskStatus::Ready] {
        let bad_update = entry(
            3,
            &proj,
            103,
            vec![BoardFact::TaskStoredStatus {
                task_id: sub,
                status: Some(bad_status),
            }],
        )?;
        let snapshot = fold.clone();
        assert_eq!(
            fold.apply_entry(&bad_update),
            Err(BoardLedgerFoldError::InvalidSubtaskStoredStatus {
                task_id: sub,
                status: bad_status,
            })
        );
        assert_eq!(fold, snapshot);
    }

    fold.apply_entry(&entry(
        3,
        &proj,
        104,
        task_facts(standalone, "Top", None, Some(TaskStatus::Ready)),
    )?)?;
    let bad_reparent = entry(
        4,
        &proj,
        105,
        vec![BoardFact::TaskParent {
            task_id: standalone,
            parent_task_id: Some(parent),
        }],
    )?;
    assert_eq!(
        fold.apply_entry(&bad_reparent),
        Err(BoardLedgerFoldError::InvalidSubtaskStoredStatus {
            task_id: standalone,
            status: TaskStatus::Ready,
        })
    );
    Ok(())
}

#[test]
fn parent_deletion_hides_children_without_tombstones_and_restore_preserves_numbers()
-> Result<(), Box<dyn Error>> {
    let proj = project("proj-parent-delete");
    let parent = TaskId::new(10);
    let child_1 = TaskId::new(11);
    let child_2 = TaskId::new(12);
    let child_3 = TaskId::new(13);

    let mut fold = BoardFold::new(proj.clone());
    for item in [
        entry(
            1,
            &proj,
            100,
            task_facts(parent, "Parent", None, Some(TaskStatus::InProgress)),
        )?,
        entry(2, &proj, 101, task_facts(child_1, "C1", Some(parent), None))?,
        entry(3, &proj, 102, task_facts(child_2, "C2", Some(parent), None))?,
        entry(4, &proj, 103, task_facts(child_3, "C3", Some(parent), None))?,
        entry(
            5,
            &proj,
            104,
            vec![BoardFact::TaskDeleted {
                task_id: child_2,
                deleted: true,
            }],
        )?,
        entry(
            6,
            &proj,
            105,
            attachment_facts(child_1, ConversationId::new(1)),
        )?,
    ] {
        fold.apply_entry(&item)?;
    }

    fold.apply_entry(&entry(
        7,
        &proj,
        106,
        vec![BoardFact::TaskDeleted {
            task_id: parent,
            deleted: true,
        }],
    )?)?;
    assert!(fold.visible_tasks().is_empty());
    assert!(fold.visible_task_snippets().is_empty());
    assert!(fold.visible_comments().is_empty());
    assert!(fold.visible_drafts().is_empty());
    assert!(fold.visible_all_evidence().is_empty());
    assert!(fold.visible_requests().is_empty());

    fold.apply_entry(&entry(
        8,
        &proj,
        107,
        vec![BoardFact::TaskDeleted {
            task_id: parent,
            deleted: false,
        }],
    )?)?;
    assert_eq!(fold.visible_tasks().len(), 3);
    assert_eq!(fold.task_display_key(child_1).as_deref(), Some("#10.1"));
    assert!(fold.visible_task(child_2).is_none());
    assert_eq!(fold.task_display_key(child_3).as_deref(), Some("#10.3"));
    assert_eq!(fold.visible_task_snippets().len(), 1);
    assert_eq!(fold.visible_comments().len(), 2);
    assert_eq!(fold.visible_drafts().len(), 1);
    assert_eq!(fold.visible_all_evidence().len(), 1);
    assert_eq!(fold.visible_requests().len(), 1);

    fold.apply_entry(&entry(
        9,
        &proj,
        108,
        vec![BoardFact::CommentDeleted {
            comment_id: TaskCommentId::new(1),
            deleted: true,
        }],
    )?)?;
    assert!(fold.visible_comments().is_empty());
    fold.apply_entry(&entry(
        10,
        &proj,
        109,
        vec![BoardFact::CommentDeleted {
            comment_id: TaskCommentId::new(1),
            deleted: false,
        }],
    )?)?;
    assert_eq!(fold.visible_comments().len(), 2);
    Ok(())
}

#[test]
fn milestone_deletion_clears_projected_task_link_and_hides_milestone_drafts()
-> Result<(), Box<dyn Error>> {
    let proj = project("proj-ms-delete");
    let ms = MilestoneId::new(1);
    let task = TaskId::new(1);
    let draft_id = DraftId::new(1);
    let mut fold = BoardFold::new(proj.clone());

    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::MilestoneTitle {
                milestone_id: ms,
                title: String::from("M1"),
            },
            BoardFact::TaskTitle {
                task_id: task,
                title: String::from("T1"),
            },
            BoardFact::TaskMilestone {
                task_id: task,
                milestone_id: Some(ms),
            },
            BoardFact::DraftTarget {
                draft_id,
                target: DraftTarget::Milestone(ms),
            },
            BoardFact::DraftKind {
                draft_id,
                kind: DraftKind::Design,
            },
            BoardFact::DraftTitle {
                draft_id,
                title: String::from("Arch"),
            },
            BoardFact::DraftFilePath {
                draft_id,
                file_path: String::from("arch.md"),
            },
        ],
    )?)?;
    assert_eq!(
        fold.visible_task(task).and_then(|item| item.milestone_id),
        Some(ms)
    );
    assert_eq!(fold.visible_drafts().len(), 1);

    fold.apply_entry(&entry(
        2,
        &proj,
        101,
        vec![BoardFact::MilestoneDeleted {
            milestone_id: ms,
            deleted: true,
        }],
    )?)?;
    assert_eq!(
        fold.visible_task(task).and_then(|item| item.milestone_id),
        None
    );
    assert!(fold.visible_drafts().is_empty());

    fold.apply_entry(&entry(
        3,
        &proj,
        102,
        vec![BoardFact::MilestoneDeleted {
            milestone_id: ms,
            deleted: false,
        }],
    )?)?;
    assert_eq!(
        fold.visible_task(task).and_then(|item| item.milestone_id),
        Some(ms)
    );
    assert_eq!(fold.visible_drafts().len(), 1);
    Ok(())
}

#[test]
fn sparse_clear_vs_absent_fact_semantics_on_tasks_and_snippets() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-sparse-task");
    let ms = MilestoneId::new(1);
    let task_id = TaskId::new(1);
    let snippet_id = TaskSnippetId::new(1);
    let link_id = AccessLinkId::new(4)?;

    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::MilestoneTitle {
                milestone_id: ms,
                title: String::from("M1"),
            },
            BoardFact::TaskTitle {
                task_id,
                title: String::from("Initial"),
            },
            BoardFact::TaskStoredStatus {
                task_id,
                status: Some(TaskStatus::InProgress),
            },
            BoardFact::TaskMilestone {
                task_id,
                milestone_id: Some(ms),
            },
            BoardFact::TaskActorLink {
                task_id,
                actor_link_id: Some(link_id),
            },
            BoardFact::SnippetTask {
                snippet_id,
                task_id,
            },
            BoardFact::SnippetContent {
                snippet_id,
                content: String::from("quote"),
            },
            BoardFact::SnippetSource {
                snippet_id,
                source: Some(String::from("Manager chat")),
            },
        ],
    )?)?;

    fold.apply_entry(&entry(
        2,
        &proj,
        200,
        vec![BoardFact::TaskTitle {
            task_id,
            title: String::from("Renamed"),
        }],
    )?)?;
    let untouched = fold.visible_task(task_id).ok_or("task missing")?;
    assert_eq!(untouched.title, "Renamed");
    assert_eq!(untouched.milestone_id, Some(ms));
    assert_eq!(untouched.stored_status, Some(TaskStatus::InProgress));
    assert_eq!(untouched.actor_link_id, Some(link_id));
    assert_eq!(untouched.created_at, 100);
    assert_eq!(untouched.updated_at, 200);

    fold.apply_entry(&entry(
        3,
        &proj,
        300,
        vec![
            BoardFact::TaskMilestone {
                task_id,
                milestone_id: None,
            },
            BoardFact::TaskStoredStatus {
                task_id,
                status: None,
            },
            BoardFact::TaskActorLink {
                task_id,
                actor_link_id: None,
            },
            BoardFact::SnippetSource {
                snippet_id,
                source: None,
            },
        ],
    )?)?;
    let cleared = fold.visible_task(task_id).ok_or("task missing")?;
    assert_eq!(cleared.milestone_id, None);
    assert_eq!(cleared.stored_status, None);
    assert_eq!(cleared.status, TaskStatus::Recorded);
    assert_eq!(cleared.actor_link_id, None);
    let snippet = fold
        .visible_task_snippet(snippet_id)
        .ok_or("snippet missing")?;
    assert_eq!(snippet.source, "");
    Ok(())
}

#[test]
fn sparse_clear_works_on_comments_and_requests() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-sparse-comments-requests");
    let task_id = TaskId::new(1);
    let comment_id = TaskCommentId::new(1);
    let request_id = TaskRequestId::new(1);
    let mut fold = BoardFold::new(proj.clone());

    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id,
                title: String::from("T1"),
            },
            BoardFact::CommentTask {
                comment_id,
                task_id,
            },
            BoardFact::CommentBlock {
                comment_id,
                position: 0,
                block: Some(CommentBlock::Text {
                    content: String::from("first"),
                }),
            },
            BoardFact::CommentBlock {
                comment_id,
                position: 1,
                block: Some(CommentBlock::Text {
                    content: String::from("second"),
                }),
            },
            BoardFact::RequestTask {
                request_id,
                task_id,
            },
            BoardFact::RequestQuestion {
                request_id,
                question: String::from("Ready?"),
            },
            BoardFact::RequestAnswer {
                request_id,
                answer: Some(String::from("Yes")),
            },
            BoardFact::RequestResolvedAt {
                request_id,
                resolved_at: Some(100),
            },
        ],
    )?)?;

    fold.apply_entry(&entry(
        2,
        &proj,
        200,
        vec![
            BoardFact::CommentBlock {
                comment_id,
                position: 0,
                block: None,
            },
            BoardFact::RequestAnswer {
                request_id,
                answer: None,
            },
            BoardFact::RequestResolvedAt {
                request_id,
                resolved_at: None,
            },
        ],
    )?)?;

    let comment = fold.visible_comment(comment_id).ok_or("comment missing")?;
    assert_eq!(
        comment.blocks,
        vec![CommentBlock::Text {
            content: String::from("second"),
        }]
    );
    let req = fold.visible_request(request_id).ok_or("request missing")?;
    assert_eq!(req.answer, "");
    assert_eq!(req.resolved_at, None);
    Ok(())
}

#[test]
fn sparse_clear_works_on_drafts() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-sparse-drafts");
    let task_id = TaskId::new(1);
    let draft_id = DraftId::new(1);
    let conv_id = ConversationId::new(9);
    let mut fold = BoardFold::new(proj.clone());

    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id,
                title: String::from("T1"),
            },
            BoardFact::DraftTarget {
                draft_id,
                target: DraftTarget::Task(task_id),
            },
            BoardFact::DraftKind {
                draft_id,
                kind: DraftKind::Design,
            },
            BoardFact::DraftTitle {
                draft_id,
                title: String::from("Spec"),
            },
            BoardFact::DraftFilePath {
                draft_id,
                file_path: String::from("spec.md"),
            },
            BoardFact::DraftStoredFile {
                draft_id,
                stored_file: Some(String::from("blob.md")),
            },
            BoardFact::DraftFeedback {
                draft_id,
                feedback: Some(String::from("revise")),
            },
            BoardFact::DraftDecidedAt {
                draft_id,
                decided_at: Some(100),
            },
            BoardFact::DraftLastTouchedConversation {
                draft_id,
                conversation_id: Some(conv_id),
            },
            BoardFact::DraftPendingRejection {
                draft_id,
                pending: true,
            },
        ],
    )?)?;
    assert_eq!(
        fold.draft_pending_rejection_entry_id(draft_id),
        Some(BoardRowId::new(1))
    );

    fold.apply_entry(&entry(
        2,
        &proj,
        200,
        vec![
            BoardFact::DraftStoredFile {
                draft_id,
                stored_file: None,
            },
            BoardFact::DraftFeedback {
                draft_id,
                feedback: None,
            },
            BoardFact::DraftDecidedAt {
                draft_id,
                decided_at: None,
            },
            BoardFact::DraftLastTouchedConversation {
                draft_id,
                conversation_id: None,
            },
            BoardFact::DraftPendingRejection {
                draft_id,
                pending: false,
            },
        ],
    )?)?;

    let draft = fold.visible_draft(draft_id).ok_or("draft missing")?;
    assert_eq!(draft.stored_file, None);
    assert_eq!(draft.feedback, "");
    assert_eq!(draft.decided_at, None);
    assert_eq!(draft.last_touched_conversation_id, None);
    assert_eq!(fold.draft_pending_rejection_entry_id(draft_id), None);
    Ok(())
}

#[test]
fn fold_rejects_out_of_order_duplicate_empty_and_wrong_project_entries()
-> Result<(), Box<dyn Error>> {
    let proj = project("proj-a");
    let other_proj = project("proj-b");
    let mut fold = BoardFold::new(proj.clone());

    assert_eq!(
        NewBoardEntry::new(proj.clone(), BoardEventActor::user(), 100, Vec::new()),
        Err(BoardLedgerFoldError::EmptyFacts { row_id: None })
    );
    assert_eq!(
        BoardEntry::new(
            BoardRowId::ZERO,
            proj.clone(),
            BoardEventActor::user(),
            100,
            vec![BoardFact::TaskTitle {
                task_id: TaskId::new(1),
                title: String::from("bad"),
            }],
        ),
        Err(BoardLedgerFoldError::InvalidRowId {
            row_id: BoardRowId::ZERO,
        })
    );

    fold.apply_entry(&entry(
        5,
        &proj,
        100,
        task_facts(TaskId::new(1), "First", None, Some(TaskStatus::Recorded)),
    )?)?;
    let snapshot = fold.clone();

    assert_eq!(
        fold.apply_entry(&entry(
            5,
            &proj,
            101,
            vec![BoardFact::TaskTitle {
                task_id: TaskId::new(1),
                title: String::from("dup"),
            }],
        )?),
        Err(BoardLedgerFoldError::NonMonotonicRowId {
            last: BoardRowId::new(5),
            got: BoardRowId::new(5),
        })
    );
    assert_eq!(
        fold.apply_entry(&entry(
            3,
            &proj,
            102,
            vec![BoardFact::TaskTitle {
                task_id: TaskId::new(1),
                title: String::from("past"),
            }],
        )?),
        Err(BoardLedgerFoldError::NonMonotonicRowId {
            last: BoardRowId::new(5),
            got: BoardRowId::new(3),
        })
    );
    assert_eq!(
        fold.apply_entry(&entry(
            6,
            &other_proj,
            103,
            vec![BoardFact::TaskTitle {
                task_id: TaskId::new(2),
                title: String::from("foreign"),
            }],
        )?),
        Err(BoardLedgerFoldError::ProjectMismatch {
            expected: proj.clone(),
            actual: other_proj,
        })
    );
    let raw_empty = BoardEntry {
        row_id: BoardRowId::new(7),
        project_id: proj,
        actor: BoardEventActor::user(),
        created_at: 104,
        facts: Vec::new(),
    };
    assert_eq!(
        fold.apply_entry(&raw_empty),
        Err(BoardLedgerFoldError::EmptyFacts {
            row_id: Some(BoardRowId::new(7)),
        })
    );
    assert_eq!(fold, snapshot);
    Ok(())
}

fn fold_with_active_parent_and_child(proj: &ProjectId) -> Result<BoardFold, Box<dyn Error>> {
    let parent = TaskId::new(1);
    let child = TaskId::new(2);
    let mut fold = BoardFold::new(proj.clone());
    let create_parent = plan_create_task(
        &fold,
        parent,
        &NewTask {
            project_id: proj.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: Some(TaskType::Feature),
        },
        None,
        &BoardEventActor::user(),
        None,
    )?;
    fold.apply_entry(&entry(1, proj, 100, create_parent)?)?;
    let create_child = plan_create_task(
        &fold,
        child,
        &NewTask {
            project_id: proj.clone(),
            parent_task_id: Some(parent),
            milestone_id: None,
            title: String::from("Child"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
        &BoardEventActor::user(),
        None,
    )?;
    fold.apply_entry(&entry(2, proj, 101, create_child)?)?;
    let start_child = plan_update_task(
        &fold,
        child,
        &TaskPatch {
            status: Some(TaskStatus::InProgress),
            ..TaskPatch::default()
        },
        None,
    )?;
    fold.apply_entry(&entry(3, proj, 102, start_child)?)?;
    Ok(fold)
}

#[test]
fn effective_status_paused_by_parent_and_transition_invariants_hold() -> Result<(), Box<dyn Error>>
{
    let proj = project("proj-status");
    let parent = TaskId::new(1);
    let child = TaskId::new(2);
    let mut fold = fold_with_active_parent_and_child(&proj)?;

    assert_eq!(
        plan_update_task(
            &fold,
            parent,
            &TaskPatch {
                status: Some(TaskStatus::Ready),
                ..TaskPatch::default()
            },
            None,
        ),
        Err(BoardRuleError::Transition(
            BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
                task_id: parent,
                active_count: 1,
            }
        ))
    );
    assert_eq!(
        plan_update_task(
            &fold,
            parent,
            &TaskPatch {
                status: Some(TaskStatus::Done),
                ..TaskPatch::default()
            },
            None,
        ),
        Err(BoardRuleError::Transition(
            BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                task_id: parent,
                target_status: TaskStatus::Done,
                incomplete_count: 1,
            }
        ))
    );

    let shelve = plan_update_task(
        &fold,
        parent,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    fold.apply_entry(&entry(4, &proj, 103, shelve)?)?;
    let paused = fold.visible_task(child).ok_or("child missing")?;
    assert_eq!(paused.status, TaskStatus::Recorded);
    assert_eq!(paused.stored_status, Some(TaskStatus::InProgress));
    assert!(paused.paused_by_parent);

    assert_eq!(
        plan_update_task(
            &fold,
            child,
            &TaskPatch {
                status: Some(TaskStatus::Done),
                ..TaskPatch::default()
            },
            None,
        ),
        Err(BoardRuleError::Transition(
            BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                task_id: child,
                parent_task_id: parent,
                parent_status: TaskStatus::Recorded,
            }
        ))
    );
    Ok(())
}

fn fold_with_done_child_and_milestone(proj: &ProjectId) -> Result<BoardFold, Box<dyn Error>> {
    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        proj,
        100,
        vec![
            BoardFact::MilestoneTitle {
                milestone_id: MilestoneId::new(1),
                title: String::from("M1"),
            },
            BoardFact::TaskTitle {
                task_id: TaskId::new(1),
                title: String::from("Parent"),
            },
            BoardFact::TaskStoredStatus {
                task_id: TaskId::new(1),
                status: Some(TaskStatus::InProgress),
            },
            BoardFact::TaskTrack {
                task_id: TaskId::new(1),
                track: TaskTrack::Manual,
            },
            BoardFact::TaskTitle {
                task_id: TaskId::new(2),
                title: String::from("Child"),
            },
            BoardFact::TaskParent {
                task_id: TaskId::new(2),
                parent_task_id: Some(TaskId::new(1)),
            },
            BoardFact::TaskStoredStatus {
                task_id: TaskId::new(2),
                status: Some(TaskStatus::Done),
            },
            BoardFact::TaskTrack {
                task_id: TaskId::new(2),
                track: TaskTrack::Manual,
            },
        ],
    )?)?;
    Ok(fold)
}

#[test]
fn write_guards_and_nesting_rules_are_enforced() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-guards");
    let parent = TaskId::new(1);
    let child = TaskId::new(2);
    let fold = fold_with_done_child_and_milestone(&proj)?;

    assert_eq!(
        plan_create_task(
            &fold,
            TaskId::new(3),
            &NewTask {
                project_id: proj.clone(),
                parent_task_id: Some(child),
                milestone_id: None,
                title: String::from("Grandchild"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
            &BoardEventActor::user(),
            None,
        ),
        Err(BoardRuleError::CannotNestUnderSubtask { parent_id: child })
    );

    let guard = TaskWriteGuard {
        project_id: proj,
        actor: BoardEventActor::user(),
        allowed_tracks: BTreeSet::from([TaskTrack::Manual]),
        allow_track_change: false,
        status_guard: TaskStatusGuard::Transitions {
            top_level: BTreeSet::from([TaskStatusTransition::new(
                TaskStatus::InProgress,
                TaskStatus::InReview,
            )]),
            subtask: BTreeSet::from([TaskStatusTransition::new(
                TaskStatus::Done,
                TaskStatus::Done,
            )]),
            allow_recorded_reparent: false,
        },
    };
    assert_eq!(
        plan_update_task(
            &fold,
            parent,
            &TaskPatch {
                track: Some(TaskTrack::Orchestrated),
                ..TaskPatch::default()
            },
            Some(&guard),
        ),
        Err(BoardRuleError::WriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                id: parent,
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
            }
        ))
    );
    assert_eq!(
        validate_draft_write_guarded(&fold, child, &guard),
        Err(BoardRuleError::WriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                id: child,
                status: TaskStatus::Done,
            }
        ))
    );
    assert_eq!(
        validate_comment_write(&fold, parent, Some(TaskCommentId::new(999)), None),
        Err(BoardRuleError::ParentCommentNotFound {
            id: TaskCommentId::new(999),
        })
    );
    assert_eq!(
        validate_request_resolution(&fold, TaskRequestId::new(999)),
        Err(BoardRuleError::TaskRequestNotFound {
            id: TaskRequestId::new(999),
        })
    );
    Ok(())
}

#[test]
fn parent_update_syncs_child_inheritance_and_snippet_scope() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-sync");
    let ms = MilestoneId::new(1);
    let parent = TaskId::new(1);
    let child = TaskId::new(2);
    let mut fold = fold_with_done_child_and_milestone(&proj)?;

    let sync_facts = plan_update_task(
        &fold,
        parent,
        &TaskPatch {
            milestone_id: FieldPatch::Set(ms),
            track: Some(TaskTrack::Orchestrated),
            ..TaskPatch::default()
        },
        None,
    )?;
    let events = fold.apply_entry_with_events(&entry(2, &proj, 101, sync_facts)?)?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].task_id, Some(parent));
    let updated_child = fold.visible_task(child).ok_or("child missing")?;
    assert_eq!(updated_child.milestone_id, Some(ms));
    assert_eq!(updated_child.track, TaskTrack::Orchestrated);

    let snippet_guard = SnippetWriteGuard {
        write: TaskWriteGuard {
            project_id: proj,
            actor: BoardEventActor::user(),
            allowed_tracks: BTreeSet::from([TaskTrack::Orchestrated]),
            allow_track_change: false,
            status_guard: TaskStatusGuard::Unrestricted,
        },
        scoped_task_id: Some(parent),
    };
    assert_eq!(
        validate_snippet_write(&fold, child, Some(&snippet_guard))?.id,
        child
    );
    Ok(())
}

#[test]
fn task_relation_cycle_detection_and_symmetry_work_over_fold() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-task-cycles");
    let (t1, t2, t3) = (TaskId::new(1), TaskId::new(2), TaskId::new(3));
    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id: t1,
                title: String::from("T1"),
            },
            BoardFact::TaskTitle {
                task_id: t2,
                title: String::from("T2"),
            },
            BoardFact::TaskTitle {
                task_id: t3,
                title: String::from("T3"),
            },
        ],
    )?)?;

    let rel1 = plan_create_task_relation(
        &fold,
        TaskRelationId::new(1),
        &NewTaskRelation {
            project_id: proj.clone(),
            from_task_id: t1,
            to_task_id: t2,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;
    fold.apply_entry(&entry(2, &proj, 101, rel1)?)?;
    let rel2 = plan_create_task_relation(
        &fold,
        TaskRelationId::new(2),
        &NewTaskRelation {
            project_id: proj.clone(),
            from_task_id: t2,
            to_task_id: t3,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;
    fold.apply_entry(&entry(3, &proj, 102, rel2)?)?;

    assert_eq!(
        plan_create_task_relation(
            &fold,
            TaskRelationId::new(3),
            &NewTaskRelation {
                project_id: proj.clone(),
                from_task_id: t3,
                to_task_id: t1,
                kind: TaskRelationKind::DependsOn,
            },
            None,
        ),
        Err(BoardRuleError::Link(BoardLinkError::TaskRelationCycle {
            from_task_id: t3,
            to_task_id: t1,
            existing_path: vec![t1, t2, t3],
        }))
    );

    let sym = plan_create_task_relation(
        &fold,
        TaskRelationId::new(4),
        &NewTaskRelation {
            project_id: proj.clone(),
            from_task_id: t3,
            to_task_id: t1,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;
    fold.apply_entry(&entry(4, &proj, 103, sym)?)?;
    let stored = fold
        .visible_task_relation(TaskRelationId::new(4))
        .ok_or("relation missing")?;
    assert_eq!((stored.from_task_id, stored.to_task_id), (t1, t3));

    let (_, delete_facts) = plan_delete_task_relation(&fold, TaskRelationId::new(2), None)?
        .ok_or("relation 2 missing")?;
    fold.apply_entry(&entry(5, &proj, 104, delete_facts)?)?;
    let acyclic = plan_create_task_relation(
        &fold,
        TaskRelationId::new(6),
        &NewTaskRelation {
            project_id: proj.clone(),
            from_task_id: t3,
            to_task_id: t1,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;
    fold.apply_entry(&entry(6, &proj, 105, acyclic)?)?;
    assert_eq!(fold.visible_task_relations().len(), 3);
    Ok(())
}

#[test]
fn milestone_dependency_cycle_detection_works_over_fold() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-ms-cycles");
    let (m1, m2, m3) = (
        MilestoneId::new(1),
        MilestoneId::new(2),
        MilestoneId::new(3),
    );
    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::MilestoneTitle {
                milestone_id: m1,
                title: String::from("M1"),
            },
            BoardFact::MilestoneTitle {
                milestone_id: m2,
                title: String::from("M2"),
            },
            BoardFact::MilestoneTitle {
                milestone_id: m3,
                title: String::from("M3"),
            },
        ],
    )?)?;

    let md1 = plan_create_milestone_dependency(
        &fold,
        MilestoneDependencyId::new(1),
        &NewMilestoneDependency {
            project_id: proj.clone(),
            milestone_id: m1,
            depends_on_milestone_id: m2,
        },
    )?;
    fold.apply_entry(&entry(2, &proj, 101, md1)?)?;
    let md2 = plan_create_milestone_dependency(
        &fold,
        MilestoneDependencyId::new(2),
        &NewMilestoneDependency {
            project_id: proj.clone(),
            milestone_id: m2,
            depends_on_milestone_id: m3,
        },
    )?;
    fold.apply_entry(&entry(3, &proj, 102, md2)?)?;

    assert_eq!(
        plan_create_milestone_dependency(
            &fold,
            MilestoneDependencyId::new(3),
            &NewMilestoneDependency {
                project_id: proj,
                milestone_id: m3,
                depends_on_milestone_id: m1,
            },
        ),
        Err(BoardRuleError::Link(
            BoardLinkError::MilestoneDependencyCycle {
                milestone_id: m3,
                depends_on_milestone_id: m1,
                existing_path: vec![m1, m2, m3],
            }
        ))
    );
    Ok(())
}

fn sample_draft_event_entries(
    proj: &ProjectId,
    task_id: TaskId,
    draft_id: DraftId,
) -> Result<Vec<BoardEntry>, BoardLedgerFoldError> {
    Ok(vec![
        entry(
            3,
            proj,
            102,
            vec![
                BoardFact::DraftTarget {
                    draft_id,
                    target: DraftTarget::Task(task_id),
                },
                BoardFact::DraftKind {
                    draft_id,
                    kind: DraftKind::Design,
                },
                BoardFact::DraftTitle {
                    draft_id,
                    title: String::from("Landing"),
                },
                BoardFact::DraftFilePath {
                    draft_id,
                    file_path: String::from("landing.html"),
                },
            ],
        )?,
        entry(
            4,
            proj,
            103,
            vec![
                BoardFact::DraftStatus {
                    draft_id,
                    status: StoredDraftStatus::Rejected,
                },
                BoardFact::DraftFeedback {
                    draft_id,
                    feedback: Some(String::from("Increase contrast")),
                },
                BoardFact::DraftPendingRejection {
                    draft_id,
                    pending: true,
                },
            ],
        )?,
        entry(
            5,
            proj,
            104,
            vec![BoardFact::DraftPendingRejection {
                draft_id,
                pending: false,
            }],
        )?,
    ])
}

fn sample_event_entries(proj: &ProjectId) -> Result<Vec<BoardEntry>, BoardLedgerFoldError> {
    let t1 = TaskId::new(1);
    let request_id = TaskRequestId::new(1);
    let mut entries = vec![
        entry(
            1,
            proj,
            100,
            task_facts(t1, "Alpha", None, Some(TaskStatus::Recorded)),
        )?,
        entry(
            2,
            proj,
            101,
            vec![
                BoardFact::TaskStoredStatus {
                    task_id: t1,
                    status: Some(TaskStatus::InProgress),
                },
                BoardFact::TaskTrack {
                    task_id: t1,
                    track: TaskTrack::Orchestrated,
                },
            ],
        )?,
    ];
    entries.extend(sample_draft_event_entries(proj, t1, DraftId::new(1))?);
    entries.push(entry(
        6,
        proj,
        105,
        vec![
            BoardFact::RequestTask {
                request_id,
                task_id: t1,
            },
            BoardFact::RequestQuestion {
                request_id,
                question: String::from("Use SVG?"),
            },
        ],
    )?);
    entries.push(entry(
        7,
        proj,
        106,
        vec![
            BoardFact::RequestStatus {
                request_id,
                status: TaskRequestStatus::Answered,
            },
            BoardFact::RequestAnswer {
                request_id,
                answer: Some(String::from("Yes, Lucide")),
            },
        ],
    )?);
    Ok(entries)
}

#[test]
fn board_events_derive_purely_from_entries_with_row_id_cursor() -> Result<(), Box<dyn Error>> {
    let proj = project("proj-events");
    let entries = sample_event_entries(&proj)?;

    let all = derive_board_events_since(proj.clone(), &entries, BoardRowId::ZERO, 100)?;
    assert_eq!(all.len(), 6);
    assert_eq!((all[0].seq, all[0].kind), (1, BoardEventKind::TaskCreated));
    assert_eq!(
        (all[1].seq, all[1].kind, all[1].previous_track, all[1].track),
        (
            2,
            BoardEventKind::TaskStatusMoved,
            Some(TaskTrack::Manual),
            Some(TaskTrack::Orchestrated),
        )
    );
    assert_eq!(
        (all[2].seq, all[2].kind),
        (3, BoardEventKind::DraftAttached)
    );
    assert_eq!((all[3].seq, all[3].kind), (4, BoardEventKind::DraftDecided));
    assert!(all[3].summary.contains("Increase contrast"));
    assert_eq!(
        (all[4].seq, all[4].kind),
        (6, BoardEventKind::RequestCreated)
    );
    assert_eq!(
        (all[5].seq, all[5].kind),
        (7, BoardEventKind::RequestAnswered)
    );

    let paged = derive_board_events_since(proj, &entries, BoardRowId::new(3), 2)?;
    assert_eq!(paged.len(), 2);
    assert_eq!((paged[0].seq, paged[1].seq), (4, 6));
    Ok(())
}

#[test]
fn in_memory_store_enforces_cas_project_isolation_and_commit_retries() -> Result<(), Box<dyn Error>>
{
    let store = InMemoryBoardLedgerStore::new();
    let p1 = project("proj-1");
    let p2 = project("proj-2");
    let ms_id = store.allocate_milestone_id()?;
    let t1 = store.allocate_task_id()?;
    let t2 = store.allocate_task_id()?;

    let first = NewBoardEntry::new(
        p1.clone(),
        BoardEventActor::user(),
        1_000,
        vec![BoardFact::MilestoneTitle {
            milestone_id: ms_id,
            title: String::from("Release 1"),
        }],
    )?;
    assert!(matches!(
        store.append_entry(&first, Some(BoardRowId::ZERO))?,
        BoardLedgerAppendResult::Appended(ref committed) if committed.row_id == BoardRowId::new(1)
    ));
    assert_eq!(
        store.append_entry(&first, Some(BoardRowId::ZERO))?,
        BoardLedgerAppendResult::Conflict {
            current_latest_row_id: BoardRowId::new(1),
        }
    );

    let hijack = NewBoardEntry::new(
        p2.clone(),
        BoardEventActor::user(),
        1_001,
        vec![BoardFact::MilestoneTitle {
            milestone_id: ms_id,
            title: String::from("Hijack"),
        }],
    )?;
    assert_eq!(
        store.append_entry(&hijack, None),
        Err(InMemoryBoardLedgerError::EntityProjectConflict {
            kind: BoardEntityKind::Milestone,
            entity_id: ms_id.as_i64(),
            existing: p1.clone(),
            incoming: p2,
        })
    );

    let noop = store.commit_with_fold::<_, BoardRuleError, _>(&p1, 2, |_, _| {
        Ok(BoardLedgerPlannedWrite::NoOp(77usize))
    })?;
    assert!(noop.entry.is_none());
    assert_eq!(noop.output, 77);

    let retry_err = store.commit_with_fold::<_, BoardRuleError, _>(&p1, 1, |fold, _| {
        let concurrent = NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            1_002,
            task_facts(t1, "Concurrent", None, Some(TaskStatus::Recorded)),
        )
        .map_err(|_| BoardRuleError::TaskNotFound { id: t1 })?;
        assert!(matches!(
            store.append_entry(&concurrent, None),
            Ok(BoardLedgerAppendResult::Appended(_))
        ));
        let competing = NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            1_003,
            task_facts(t2, "Competing", None, Some(TaskStatus::Recorded)),
        )
        .map_err(|_| BoardRuleError::TaskNotFound { id: t2 })?;
        assert!(fold.latest_row_id() < store.latest_row_id(&p1).unwrap_or(BoardRowId::ZERO));
        Ok(BoardLedgerPlannedWrite::Append {
            entry: competing,
            output: (),
        })
    });
    assert_eq!(
        retry_err,
        Err(BoardLedgerCommitError::RetryLimitExceeded { attempts: 1 })
    );
    Ok(())
}

fn populate_migration_source(
    source: &InMemoryBoardLedgerStore,
    p1: &ProjectId,
    p2: &ProjectId,
    conv_id: ConversationId,
) -> Result<(TaskId, TaskId, TaskId), Box<dyn Error>> {
    let t1 = source.allocate_task_id()?;
    let t2 = source.allocate_task_id()?;
    let t3 = source.allocate_task_id()?;
    let p2_task = source.allocate_task_id()?;
    let relation_id = source.allocate_task_relation_id()?;

    let mut parent_facts = task_facts(t1, "Parent", None, Some(TaskStatus::InProgress));
    parent_facts.extend(attachment_facts(t1, conv_id));
    let entries = [
        NewBoardEntry::new(p1.clone(), BoardEventActor::user(), 100, parent_facts)?,
        NewBoardEntry::new(
            p2.clone(),
            BoardEventActor::user(),
            101,
            task_facts(p2_task, "Other", None, Some(TaskStatus::Ready)),
        )?,
        NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            102,
            task_facts(t2, "Sub 1", Some(t1), None),
        )?,
        NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            103,
            task_facts(t3, "Sub 2", Some(t1), None),
        )?,
        NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            104,
            vec![
                BoardFact::TaskRelationFrom {
                    relation_id,
                    from_task_id: t3,
                },
                BoardFact::TaskRelationTo {
                    relation_id,
                    to_task_id: t2,
                },
                BoardFact::TaskRelationKind {
                    relation_id,
                    kind: TaskRelationKind::DependsOn,
                },
                BoardFact::TaskDeleted {
                    task_id: t2,
                    deleted: true,
                },
                BoardFact::DraftStatus {
                    draft_id: DraftId::new(1),
                    status: StoredDraftStatus::Rejected,
                },
                BoardFact::DraftFeedback {
                    draft_id: DraftId::new(1),
                    feedback: Some(String::from("Tighten spacing")),
                },
                BoardFact::DraftPendingRejection {
                    draft_id: DraftId::new(1),
                    pending: true,
                },
            ],
        )?,
    ];
    for item in &entries {
        assert!(matches!(
            source.append_entry(item, None)?,
            BoardLedgerAppendResult::Appended(_)
        ));
    }
    Ok((t1, t3, p2_task))
}

#[test]
fn cross_store_migration_reproduces_identical_folded_state_and_ids() -> Result<(), Box<dyn Error>> {
    let source = InMemoryBoardLedgerStore::new();
    let p1 = project("proj-1");
    let p2 = project("proj-2");
    let conv_id = ConversationId::new(42);
    let (t1, t3, p2_task) = populate_migration_source(&source, &p1, &p2, conv_id)?;

    assert_eq!(
        source.find_entity_project(BoardEntityKind::Task, t1.as_i64())?,
        Some(p1.clone())
    );
    assert_eq!(
        source.find_entity_project(BoardEntityKind::Task, p2_task.as_i64())?,
        Some(p2)
    );

    let destination = InMemoryBoardLedgerStore::new();
    assert_eq!(copy_all_project_ledgers(&source, &destination, 2)?, 5);

    let src_fold = source.fold_project(&p1)?;
    let dst_fold = destination.fold_project(&p1)?;
    assert_eq!(
        dst_fold.to_project_board().tasks,
        src_fold.to_project_board().tasks
    );
    assert_eq!(
        dst_fold.to_project_board().comments,
        src_fold.to_project_board().comments
    );
    assert_eq!(
        dst_fold.to_project_board().drafts,
        src_fold.to_project_board().drafts
    );
    assert_eq!(
        dst_fold.to_project_board().task_snippets,
        src_fold.to_project_board().task_snippets
    );
    assert_eq!(
        dst_fold.to_project_board().evidence,
        src_fold.to_project_board().evidence
    );
    assert_eq!(
        dst_fold.to_project_board().requests,
        src_fold.to_project_board().requests
    );
    assert_eq!(dst_fold.subtask_number(t3), Some(2));
    assert_eq!(
        dst_fold.find_comment_attachment(&CommentAttachmentId::new("att-1")),
        src_fold.find_comment_attachment(&CommentAttachmentId::new("att-1"))
    );
    let dst_rejections = dst_fold.pending_draft_rejections_for_conversation(conv_id);
    assert_eq!(dst_rejections.len(), 1);
    assert_eq!(
        dst_rejections[0].event_seq,
        dst_fold.latest_row_id().as_i64()
    );
    assert!(destination.allocate_task_id()? > p2_task);

    let single_dest = InMemoryBoardLedgerStore::new();
    assert_eq!(copy_project_ledger(&source, &single_dest, &p1, 2)?, 4);
    assert_eq!(
        single_dest.fold_project(&p1)?.to_project_board().tasks,
        src_fold.to_project_board().tasks
    );
    Ok(())
}

fn apply_status_update(
    fold: &mut BoardFold,
    row_id: i64,
    proj: &ProjectId,
    task_id: TaskId,
    status: TaskStatus,
) -> Result<(), Box<dyn Error>> {
    let facts = plan_update_task(
        fold,
        task_id,
        &TaskPatch {
            status: Some(status),
            ..TaskPatch::default()
        },
        None,
    )?;
    fold.apply_entry(&entry(row_id, proj, 100 + row_id, facts)?)?;
    Ok(())
}

#[test]
fn acyclic_two_layer_parent_effective_status_tracks_subtasks_without_mutating_parent()
-> Result<(), Box<dyn Error>> {
    let proj = project("proj-acyclic");
    let (parent_id, sub1_id, sub2_id) = (TaskId::new(1), TaskId::new(2), TaskId::new(3));
    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id: parent_id,
                title: String::from("Parent"),
            },
            BoardFact::TaskStoredStatus {
                task_id: parent_id,
                status: Some(TaskStatus::Ready),
            },
            BoardFact::TaskTrack {
                task_id: parent_id,
                track: TaskTrack::Manual,
            },
            BoardFact::TaskTitle {
                task_id: sub1_id,
                title: String::from("Sub 1"),
            },
            BoardFact::TaskParent {
                task_id: sub1_id,
                parent_task_id: Some(parent_id),
            },
            BoardFact::TaskTitle {
                task_id: sub2_id,
                title: String::from("Sub 2"),
            },
            BoardFact::TaskParent {
                task_id: sub2_id,
                parent_task_id: Some(parent_id),
            },
        ],
    )?)?;

    assert_eq!(
        fold.visible_task(parent_id)
            .map(|t| (t.status, t.stored_status)),
        Some((TaskStatus::Ready, Some(TaskStatus::Ready)))
    );

    apply_status_update(&mut fold, 2, &proj, sub1_id, TaskStatus::InProgress)?;
    assert_eq!(
        fold.visible_task(parent_id)
            .map(|t| (t.status, t.stored_status)),
        Some((TaskStatus::InProgress, Some(TaskStatus::Ready)))
    );
    let sub1 = fold.visible_task(sub1_id).ok_or("sub1 missing")?;
    assert_eq!(
        (sub1.status, sub1.stored_status, sub1.paused_by_parent),
        (TaskStatus::InProgress, Some(TaskStatus::InProgress), false)
    );
    let sub2 = fold.visible_task(sub2_id).ok_or("sub2 missing")?;
    assert_eq!(
        (sub2.status, sub2.stored_status, sub2.paused_by_parent),
        (TaskStatus::Ready, None, false)
    );

    apply_status_update(&mut fold, 3, &proj, parent_id, TaskStatus::Recorded)?;
    let paused_sub1 = fold.visible_task(sub1_id).ok_or("sub1 missing")?;
    assert_eq!(
        (
            paused_sub1.status,
            paused_sub1.stored_status,
            paused_sub1.paused_by_parent
        ),
        (TaskStatus::Recorded, Some(TaskStatus::InProgress), true)
    );
    let paused_sub2 = fold.visible_task(sub2_id).ok_or("sub2 missing")?;
    assert_eq!(
        (
            paused_sub2.status,
            paused_sub2.stored_status,
            paused_sub2.paused_by_parent
        ),
        (TaskStatus::Recorded, None, false)
    );

    apply_status_update(&mut fold, 4, &proj, parent_id, TaskStatus::InProgress)?;
    apply_status_update(&mut fold, 5, &proj, sub1_id, TaskStatus::Ready)?;
    apply_status_update(&mut fold, 6, &proj, parent_id, TaskStatus::Ready)?;
    apply_status_update(&mut fold, 7, &proj, sub2_id, TaskStatus::InProgress)?;
    assert_eq!(
        fold.visible_task(parent_id)
            .map(|t| (t.status, t.stored_status)),
        Some((TaskStatus::InProgress, Some(TaskStatus::Ready)))
    );

    apply_status_update(&mut fold, 8, &proj, sub2_id, TaskStatus::Ready)?;
    assert_eq!(
        fold.visible_task(parent_id)
            .map(|t| (t.status, t.stored_status)),
        Some((TaskStatus::Ready, Some(TaskStatus::Ready)))
    );
    Ok(())
}

fn draft_attach_facts(
    draft_id: DraftId,
    target: DraftTarget,
    slug: Option<DraftSlug>,
    title: &str,
) -> Vec<BoardFact> {
    let mut facts = vec![
        BoardFact::DraftTarget { draft_id, target },
        BoardFact::DraftKind {
            draft_id,
            kind: DraftKind::Design,
        },
        BoardFact::DraftTitle {
            draft_id,
            title: title.to_owned(),
        },
        BoardFact::DraftFilePath {
            draft_id,
            file_path: format!("drafts/{}.html", draft_id.as_i64()),
        },
        BoardFact::DraftAuthor {
            draft_id,
            author: String::from("Designer"),
        },
        BoardFact::DraftStatus {
            draft_id,
            status: StoredDraftStatus::Waiting,
        },
    ];
    if let Some(slug) = slug {
        facts.push(BoardFact::DraftSlug {
            draft_id,
            slug: Some(slug),
        });
    }
    facts
}

fn seed_slug_test_board(
    proj: &ProjectId,
    task_a: TaskId,
    task_b: TaskId,
    ms_1: MilestoneId,
) -> Result<BoardFold, Box<dyn Error>> {
    let mut fold = BoardFold::new(proj.clone());
    fold.apply_entry(&entry(
        1,
        proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id: task_a,
                title: String::from("Task A"),
            },
            BoardFact::TaskStoredStatus {
                task_id: task_a,
                status: Some(TaskStatus::InProgress),
            },
            BoardFact::TaskTitle {
                task_id: task_b,
                title: String::from("Task B"),
            },
            BoardFact::TaskStoredStatus {
                task_id: task_b,
                status: Some(TaskStatus::InProgress),
            },
            BoardFact::MilestoneTitle {
                milestone_id: ms_1,
                title: String::from("Milestone 1"),
            },
        ],
    )?)?;
    Ok(fold)
}

fn draft_summary(
    fold: &BoardFold,
    id: DraftId,
) -> Option<(DraftStatus, StoredDraftStatus, Option<DraftId>)> {
    fold.visible_draft(id)
        .map(|draft| (draft.status, draft.stored_status, draft.superseded_by))
}

#[test]
fn draft_slugs_derive_superseding_and_restore_on_delete_without_mutating_history()
-> Result<(), Box<dyn Error>> {
    let proj = project("p-draft-slugs");
    let (task_a, task_b, ms_1) = (TaskId::new(1), TaskId::new(2), MilestoneId::new(1));
    let hero = DraftSlug::parse("hero-layout")?;
    let mut fold = seed_slug_test_board(&proj, task_a, task_b, ms_1)?;

    let (d1, d2, d3) = (DraftId::new(1), DraftId::new(2), DraftId::new(3));
    for (row, id, title) in [(2, d1, "Hero v1"), (3, d2, "Hero v2")] {
        fold.apply_entry(&entry(
            row,
            &proj,
            100 + row,
            draft_attach_facts(id, DraftTarget::Task(task_a), Some(hero.clone()), title),
        )?)?;
    }

    assert_eq!(
        draft_summary(&fold, d1),
        Some((
            DraftStatus::Superseded,
            StoredDraftStatus::Waiting,
            Some(d2)
        ))
    );
    assert_eq!(
        draft_summary(&fold, d2),
        Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
    );
    assert_eq!(
        validate_draft_decision(&fold, d1),
        Err(BoardRuleError::DraftSuperseded {
            id: d1,
            superseded_by: Some(d2),
        })
    );
    assert!(validate_draft_decision(&fold, d2).is_ok());

    fold.apply_entry(&entry(
        4,
        &proj,
        104,
        draft_attach_facts(d3, DraftTarget::Task(task_a), Some(hero), "Hero v3"),
    )?)?;
    assert_eq!(
        draft_summary(&fold, d1),
        Some((
            DraftStatus::Superseded,
            StoredDraftStatus::Waiting,
            Some(d3)
        ))
    );
    assert_eq!(
        draft_summary(&fold, d2),
        Some((
            DraftStatus::Superseded,
            StoredDraftStatus::Waiting,
            Some(d3)
        ))
    );
    assert_eq!(
        draft_summary(&fold, d3),
        Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
    );

    fold.apply_entry(&entry(
        5,
        &proj,
        105,
        vec![BoardFact::DraftDeleted {
            draft_id: d3,
            deleted: true,
        }],
    )?)?;
    assert_eq!(
        draft_summary(&fold, d2),
        Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
    );
    assert_eq!(
        draft_summary(&fold, d1),
        Some((
            DraftStatus::Superseded,
            StoredDraftStatus::Waiting,
            Some(d2)
        ))
    );

    fold.apply_entry(&entry(
        6,
        &proj,
        106,
        vec![BoardFact::DraftDeleted {
            draft_id: d2,
            deleted: true,
        }],
    )?)?;
    assert_eq!(
        draft_summary(&fold, d1),
        Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
    );
    assert!(validate_draft_decision(&fold, d1).is_ok());
    Ok(())
}

#[test]
fn unslugged_and_distinct_slug_or_target_drafts_never_supersede_each_other()
-> Result<(), Box<dyn Error>> {
    let proj = project("p-draft-slug-isolation");
    let (task_a, task_b, ms_1) = (TaskId::new(1), TaskId::new(2), MilestoneId::new(1));
    let hero = DraftSlug::parse("hero-layout")?;
    let nav = DraftSlug::parse("nav-bar")?;
    let mut fold = seed_slug_test_board(&proj, task_a, task_b, ms_1)?;

    let cases = [
        (
            DraftId::new(1),
            DraftTarget::Task(task_a),
            Some(hero.clone()),
            "Hero",
        ),
        (DraftId::new(2), DraftTarget::Task(task_a), Some(nav), "Nav"),
        (
            DraftId::new(3),
            DraftTarget::Task(task_b),
            Some(hero.clone()),
            "Task B Hero",
        ),
        (
            DraftId::new(4),
            DraftTarget::Milestone(ms_1),
            Some(hero),
            "Milestone Hero",
        ),
        (DraftId::new(5), DraftTarget::Task(task_a), None, "Legacy 1"),
        (DraftId::new(6), DraftTarget::Task(task_a), None, "Legacy 2"),
    ];
    for (idx, (id, target, slug, title)) in cases.iter().enumerate() {
        let row = i64::try_from(idx)? + 2;
        fold.apply_entry(&entry(
            row,
            &proj,
            100 + row,
            draft_attach_facts(*id, *target, slug.clone(), title),
        )?)?;
    }
    for (id, _, _, _) in cases {
        assert_eq!(
            draft_summary(&fold, id),
            Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
        );
    }
    Ok(())
}

#[test]
fn decided_drafts_keep_effective_decision_and_record_superseded_by_lineage()
-> Result<(), Box<dyn Error>> {
    let proj = project("p-draft-decided-lineage");
    let task = TaskId::new(1);
    let slug = DraftSlug::parse("checkout-flow")?;
    let mut fold = seed_slug_test_board(&proj, task, TaskId::new(2), MilestoneId::new(1))?;

    let decided_cases = [
        (
            DraftId::new(1),
            "v1",
            StoredDraftStatus::Approved,
            DraftStatus::Approved,
        ),
        (
            DraftId::new(2),
            "v2",
            StoredDraftStatus::Rejected,
            DraftStatus::Rejected,
        ),
        (
            DraftId::new(3),
            "v3",
            StoredDraftStatus::Dismissed,
            DraftStatus::Dismissed,
        ),
    ];
    let mut row_id = 2_i64;
    for (draft_id, title, stored_status, _) in decided_cases {
        fold.apply_entry(&entry(
            row_id,
            &proj,
            100 + row_id,
            draft_attach_facts(draft_id, DraftTarget::Task(task), Some(slug.clone()), title),
        )?)?;
        row_id += 1;
        fold.apply_entry(&entry(
            row_id,
            &proj,
            100 + row_id,
            vec![BoardFact::DraftStatus {
                draft_id,
                status: stored_status,
            }],
        )?)?;
        row_id += 1;
    }

    let latest_id = DraftId::new(4);
    fold.apply_entry(&entry(
        row_id,
        &proj,
        100 + row_id,
        draft_attach_facts(latest_id, DraftTarget::Task(task), Some(slug), "v4"),
    )?)?;

    let by_id: std::collections::BTreeMap<DraftId, _> = fold
        .visible_drafts()
        .into_iter()
        .map(|draft| (draft.id, draft))
        .collect();
    for (draft_id, _, stored_status, expected_status) in decided_cases {
        assert_eq!(
            by_id
                .get(&draft_id)
                .map(|d| (d.status, d.stored_status, d.superseded_by)),
            Some((expected_status, stored_status, Some(latest_id)))
        );
        assert!(validate_draft_decision(&fold, draft_id).is_ok());
    }
    assert_eq!(
        by_id
            .get(&latest_id)
            .map(|d| (d.status, d.stored_status, d.superseded_by)),
        Some((DraftStatus::Waiting, StoredDraftStatus::Waiting, None))
    );
    for id in [DraftId::new(1), DraftId::new(2), DraftId::new(3), latest_id] {
        assert_eq!(fold.visible_draft(id), by_id.get(&id).cloned());
    }
    Ok(())
}

fn plan_creator_test_task(
    fold: &BoardFold,
    proj: &ProjectId,
    task_id: TaskId,
    title: &str,
    actor: &BoardEventActor,
    creator_conversation: Option<crate::board::TaskCreatorConversation>,
) -> Result<Vec<BoardFact>, Box<dyn Error>> {
    Ok(plan_create_task(
        fold,
        task_id,
        &NewTask {
            project_id: proj.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::Recorded),
            track: None,
            task_type: None,
        },
        None,
        actor,
        creator_conversation,
    )?)
}

#[test]
fn task_creator_attribution_folds_immutably_and_preserves_legacy_none() -> Result<(), Box<dyn Error>>
{
    use crate::board::{AuthorKind, TaskCreator, TaskCreatorConversation};
    use crate::ledger::ConversationKind;

    let proj = project("proj-creator");
    let mut fold = BoardFold::new(proj.clone());

    let legacy_id = TaskId::new(1);
    fold.apply_entry(&entry(
        1,
        &proj,
        100,
        vec![
            BoardFact::TaskTitle {
                task_id: legacy_id,
                title: String::from("Legacy task"),
            },
            BoardFact::TaskStoredStatus {
                task_id: legacy_id,
                status: Some(TaskStatus::Recorded),
            },
        ],
    )?)?;
    let legacy = fold.visible_task(legacy_id).ok_or("missing legacy task")?;
    assert_eq!(legacy.created_by, None);
    assert_eq!(legacy.created_by_conversation_id(), None);
    assert_eq!(legacy.created_by_conversation_kind(), None);

    let pm_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Project Manager"),
        subject: Some(String::from("manager:77")),
        link_id: None,
    };
    let pm_task_id = TaskId::new(2);
    let pm_facts = plan_creator_test_task(&fold, &proj, pm_task_id, "PM task", &pm_actor, None)?;
    fold.apply_entry(&entry(2, &proj, 200, pm_facts)?)?;

    fold.apply_entry(&entry(
        3,
        &proj,
        300,
        vec![BoardFact::TaskCreator {
            task_id: pm_task_id,
            creator: TaskCreator {
                author: BoardAuthor::user(),
                conversation: Some(TaskCreatorConversation::coding(ConversationId::new(999))),
            },
        }],
    )?)?;

    let pm_task = fold.visible_task(pm_task_id).ok_or("missing pm task")?;
    assert_eq!(
        pm_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Project Manager")),
            conversation: Some(TaskCreatorConversation::manager(ConversationId::new(77))),
        })
    );
    assert_eq!(
        pm_task.created_by_conversation_id(),
        Some(ConversationId::new(77))
    );
    assert_eq!(
        pm_task.created_by_conversation_kind(),
        Some(ConversationKind::Manager)
    );
    assert_eq!(pm_task.updated_at, 200);
    Ok(())
}

#[test]
fn task_creator_attribution_supports_coding_subagent_and_human_actors() -> Result<(), Box<dyn Error>>
{
    use crate::board::{AuthorKind, TaskCreator, TaskCreatorConversation};
    use crate::ledger::ConversationKind;

    let proj = project("proj-creator-actors");
    let mut fold = BoardFold::new(proj.clone());

    let coding_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Coding Session"),
        subject: Some(String::from("coding:88")),
        link_id: None,
    };
    let coding_id = TaskId::new(3);
    let coding_facts =
        plan_creator_test_task(&fold, &proj, coding_id, "Coding task", &coding_actor, None)?;
    fold.apply_entry(&entry(1, &proj, 400, coding_facts)?)?;
    let coding_task = fold.visible_task(coding_id).ok_or("missing coding task")?;
    assert_eq!(
        coding_task.created_by_conversation_id(),
        Some(ConversationId::new(88))
    );
    assert_eq!(
        coding_task.created_by_conversation_kind(),
        Some(ConversationKind::Coding)
    );

    let subagent_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("planner-subagent"),
        subject: Some(String::from("subagent:14")),
        link_id: None,
    };
    let subagent_id = TaskId::new(4);
    let subagent_facts = plan_creator_test_task(
        &fold,
        &proj,
        subagent_id,
        "Subagent task",
        &subagent_actor,
        Some(TaskCreatorConversation::manager(ConversationId::new(77))),
    )?;
    fold.apply_entry(&entry(2, &proj, 500, subagent_facts)?)?;
    let subagent_task = fold
        .visible_task(subagent_id)
        .ok_or("missing subagent task")?;
    assert_eq!(
        subagent_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("planner-subagent")),
            conversation: Some(TaskCreatorConversation::manager(ConversationId::new(77))),
        })
    );

    let human_link = AccessLinkId::new(5)?;
    let human_actor = BoardEventActor::user_with_link(human_link);
    let human_id = TaskId::new(5);
    let human_facts =
        plan_creator_test_task(&fold, &proj, human_id, "Human task", &human_actor, None)?;
    fold.apply_entry(&entry(3, &proj, 600, human_facts)?)?;
    let human_task = fold.visible_task(human_id).ok_or("missing human task")?;
    assert_eq!(human_task.actor_link_id, Some(human_link));
    assert_eq!(
        human_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::user(),
            conversation: None,
        })
    );
    Ok(())
}
