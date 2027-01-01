// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use beamshift_core::access::AccessLinkId;
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, MilestoneDependencyId, MilestoneId, NewTask, TaskId,
    TaskRelationId, TaskRelationKind, TaskStatus, TaskTrack, TaskType,
};
use beamshift_core::board_comment::{CommentAttachmentId, CommentBlock, TaskCommentId};
use beamshift_core::board_draft::{
    DraftId, DraftKind, DraftSlug, DraftStatus, DraftTarget, StoredDraftStatus,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_evidence::{TaskEvidenceId, TaskEvidenceKind};
use beamshift_core::board_ledger::{
    BoardEntityIdAllocator, BoardEntityKind, BoardFact, BoardFold, BoardLedgerAppendResult,
    BoardLedgerCommitError, BoardLedgerPlannedWrite, BoardLedgerStore, BoardRowId, BoardRuleError,
    InMemoryBoardLedgerStore, NewBoardEntry, copy_all_project_ledgers, copy_project_ledger,
    derive_board_events_since,
};
use beamshift_core::board_request::{TaskRequestId, TaskRequestStatus};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, Migration, SchemaVersion};
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Connection, params};
use uuid::Uuid;

use crate::{
    BoardLedgerStoreError, RowAction, SqliteStore, StoreError, TableChange, apply_migrations,
    build_permission_registry, configure_connection, migrations,
};

struct TempStoreDir {
    path: PathBuf,
}

impl TempStoreDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let path =
            std::env::temp_dir().join(format!("beamshift-board-ledger-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempStoreDir {
    fn drop(&mut self) {
        if self.path.exists() {
            drop(fs::remove_dir_all(&self.path));
        }
    }
}

fn create_test_project(store: &SqliteStore, id: &str) -> Result<ProjectId, Box<dyn Error>> {
    let project = store.create_project(&NewProject {
        id: ProjectId::new(id),
        name: format!("Project {id}"),
        root_path: format!("/tmp/beamshift-test/{id}-{}", Uuid::new_v4()),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    Ok(project.id)
}

fn append_unconditional(
    store: &SqliteStore,
    entry: &NewBoardEntry,
) -> Result<BoardRowId, Box<dyn Error>> {
    match store.append_entry(entry, None)? {
        BoardLedgerAppendResult::Appended(committed) => Ok(committed.row_id),
        BoardLedgerAppendResult::Conflict { .. } => Err("unexpected append conflict".into()),
    }
}

fn append_all(store: &SqliteStore, entries: &[NewBoardEntry]) -> Result<(), Box<dyn Error>> {
    for item in entries {
        assert!(append_unconditional(store, item)? > BoardRowId::ZERO);
    }
    Ok(())
}

fn task_creation_facts(
    task_id: TaskId,
    title: &str,
    parent_task_id: Option<TaskId>,
    milestone_id: Option<MilestoneId>,
    status: Option<TaskStatus>,
) -> Vec<BoardFact> {
    let mut facts = vec![
        BoardFact::TaskTitle {
            task_id,
            title: title.to_owned(),
        },
        BoardFact::TaskDescription {
            task_id,
            description: format!("Details for {title}"),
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
    if let Some(mid) = milestone_id {
        facts.push(BoardFact::TaskMilestone {
            task_id,
            milestone_id: Some(mid),
        });
    }
    facts
}

struct RichBoardIds {
    m1: MilestoneId,
    m2: MilestoneId,
    parent: TaskId,
    parent_two: TaskId,
    sub_a: TaskId,
    sub_b: TaskId,
    sub_c: TaskId,
    sub_d: TaskId,
    older_task: TaskId,
    rel_dep: TaskRelationId,
    rel_sym: TaskRelationId,
    ms_dep: MilestoneDependencyId,
    snippet_id: TaskSnippetId,
    comment_root: TaskCommentId,
    comment_reply: TaskCommentId,
    draft_task: DraftId,
    draft_milestone: DraftId,
    evidence_id: TaskEvidenceId,
    request_id: TaskRequestId,
    conv_id: ConversationId,
}

fn allocate_rich_board_ids(store: &SqliteStore) -> Result<RichBoardIds, Box<dyn Error>> {
    Ok(RichBoardIds {
        m1: store.allocate_milestone_id()?,
        m2: store.allocate_milestone_id()?,
        parent: store.allocate_task_id()?,
        parent_two: store.allocate_task_id()?,
        sub_a: store.allocate_task_id()?,
        sub_b: store.allocate_task_id()?,
        sub_c: store.allocate_task_id()?,
        sub_d: store.allocate_task_id()?,
        older_task: store.allocate_task_id()?,
        rel_dep: store.allocate_task_relation_id()?,
        rel_sym: store.allocate_task_relation_id()?,
        ms_dep: store.allocate_milestone_dependency_id()?,
        snippet_id: store.allocate_task_snippet_id()?,
        comment_root: store.allocate_task_comment_id()?,
        comment_reply: store.allocate_task_comment_id()?,
        draft_task: store.allocate_draft_id()?,
        draft_milestone: store.allocate_draft_id()?,
        evidence_id: store.allocate_task_evidence_id()?,
        request_id: store.allocate_task_request_id()?,
        conv_id: ConversationId::new(42),
    })
}

fn populate_rich_milestones(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
    link_id: AccessLinkId,
) -> Result<(), Box<dyn Error>> {
    let entries = vec![
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user_with_link(link_id),
            1_000,
            vec![
                BoardFact::MilestoneTitle {
                    milestone_id: ids.m1,
                    title: String::from("M1 Core"),
                },
                BoardFact::MilestoneDescription {
                    milestone_id: ids.m1,
                    description: String::from("Initial milestone"),
                },
                BoardFact::MilestoneTitle {
                    milestone_id: ids.m2,
                    title: String::from("M2 Polish"),
                },
                BoardFact::MilestoneDescription {
                    milestone_id: ids.m2,
                    description: String::from("Follow-up"),
                },
                BoardFact::MilestoneDependencyMilestone {
                    dependency_id: ids.ms_dep,
                    milestone_id: ids.m2,
                },
                BoardFact::MilestoneDependencyTarget {
                    dependency_id: ids.ms_dep,
                    depends_on_milestone_id: ids.m1,
                },
            ],
        )?,
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_010,
            vec![
                BoardFact::MilestoneDeleted {
                    milestone_id: ids.m2,
                    deleted: true,
                },
                BoardFact::MilestoneDependencyDeleted {
                    dependency_id: ids.ms_dep,
                    deleted: true,
                },
            ],
        )?,
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_020,
            vec![
                BoardFact::MilestoneDeleted {
                    milestone_id: ids.m2,
                    deleted: false,
                },
                BoardFact::MilestoneDependencyDeleted {
                    dependency_id: ids.ms_dep,
                    deleted: false,
                },
            ],
        )?,
    ];
    append_all(store, &entries)
}

fn populate_rich_tasks(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
    link_id: AccessLinkId,
    agent_actor: &BoardEventActor,
) -> Result<(), Box<dyn Error>> {
    populate_rich_task_creations(store, proj, ids, link_id, agent_actor)?;
    populate_rich_task_mutations_and_relations(store, proj, ids)
}

fn populate_rich_task_creations(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
    link_id: AccessLinkId,
    agent_actor: &BoardEventActor,
) -> Result<(), Box<dyn Error>> {
    let mut parents = task_creation_facts(
        ids.parent,
        "Ledger rewrite",
        None,
        Some(ids.m1),
        Some(TaskStatus::InProgress),
    );
    parents.push(BoardFact::TaskActorLink {
        task_id: ids.parent,
        actor_link_id: Some(link_id),
    });
    parents.extend(task_creation_facts(
        ids.parent_two,
        "Second epic",
        None,
        Some(ids.m2),
        Some(TaskStatus::InProgress),
    ));
    parents.extend(task_creation_facts(
        ids.older_task,
        "Older standalone",
        None,
        Some(ids.m1),
        Some(TaskStatus::Recorded),
    ));

    let mut subs = task_creation_facts(ids.sub_a, "Sub A", Some(ids.parent), Some(ids.m1), None);
    subs.extend(task_creation_facts(
        ids.sub_b,
        "Sub B",
        Some(ids.parent),
        Some(ids.m1),
        None,
    ));
    subs.extend(task_creation_facts(
        ids.sub_c,
        "Sub C",
        Some(ids.parent),
        Some(ids.m1),
        None,
    ));
    subs.extend(task_creation_facts(
        ids.sub_d,
        "Sub D",
        Some(ids.parent),
        Some(ids.m1),
        None,
    ));

    let entries = vec![
        NewBoardEntry::new(proj.clone(), agent_actor.clone(), 1_030, parents)?,
        NewBoardEntry::new(proj.clone(), BoardEventActor::user(), 1_040, subs)?,
    ];
    append_all(store, &entries)
}

fn populate_rich_task_mutations_and_relations(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
) -> Result<(), Box<dyn Error>> {
    let entries = vec![
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_050,
            vec![
                BoardFact::TaskDeleted {
                    task_id: ids.sub_b,
                    deleted: true,
                },
                BoardFact::TaskParent {
                    task_id: ids.older_task,
                    parent_task_id: Some(ids.parent),
                },
                BoardFact::TaskStoredStatus {
                    task_id: ids.older_task,
                    status: None,
                },
                BoardFact::TaskParent {
                    task_id: ids.sub_c,
                    parent_task_id: None,
                },
                BoardFact::TaskParent {
                    task_id: ids.sub_c,
                    parent_task_id: Some(ids.parent_two),
                },
                BoardFact::TaskMilestone {
                    task_id: ids.sub_d,
                    milestone_id: None,
                },
                BoardFact::TaskStoredStatus {
                    task_id: ids.sub_d,
                    status: Some(TaskStatus::InProgress),
                },
                BoardFact::TaskActorLink {
                    task_id: ids.parent,
                    actor_link_id: None,
                },
                BoardFact::TaskTrack {
                    task_id: ids.parent,
                    track: TaskTrack::Orchestrated,
                },
                BoardFact::TaskType {
                    task_id: ids.parent,
                    task_type: TaskType::Bug,
                },
            ],
        )?,
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_060,
            vec![
                BoardFact::TaskStoredStatus {
                    task_id: ids.sub_d,
                    status: None,
                },
                BoardFact::TaskDeleted {
                    task_id: ids.sub_a,
                    deleted: true,
                },
                BoardFact::TaskDeleted {
                    task_id: ids.sub_a,
                    deleted: false,
                },
                BoardFact::TaskRelationFrom {
                    relation_id: ids.rel_dep,
                    from_task_id: ids.sub_d,
                },
                BoardFact::TaskRelationTo {
                    relation_id: ids.rel_dep,
                    to_task_id: ids.sub_a,
                },
                BoardFact::TaskRelationKind {
                    relation_id: ids.rel_dep,
                    kind: TaskRelationKind::DependsOn,
                },
                BoardFact::TaskRelationFrom {
                    relation_id: ids.rel_sym,
                    from_task_id: ids.parent,
                },
                BoardFact::TaskRelationTo {
                    relation_id: ids.rel_sym,
                    to_task_id: ids.parent_two,
                },
                BoardFact::TaskRelationKind {
                    relation_id: ids.rel_sym,
                    kind: TaskRelationKind::RelatedTo,
                },
                BoardFact::TaskRelationDeleted {
                    relation_id: ids.rel_sym,
                    deleted: true,
                },
            ],
        )?,
    ];
    append_all(store, &entries)
}

fn populate_rich_snippets_and_comments(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
    link_id: AccessLinkId,
    agent_actor: &BoardEventActor,
) -> Result<(), Box<dyn Error>> {
    let create_entry = NewBoardEntry::new(
        proj.clone(),
        agent_actor.clone(),
        1_070,
        vec![
            BoardFact::SnippetTask {
                snippet_id: ids.snippet_id,
                task_id: ids.parent,
            },
            BoardFact::SnippetContent {
                snippet_id: ids.snippet_id,
                content: String::from("Keep history immutable"),
            },
            BoardFact::SnippetSource {
                snippet_id: ids.snippet_id,
                source: Some(String::from("Manager chat")),
            },
            BoardFact::CommentTask {
                comment_id: ids.comment_root,
                task_id: ids.parent,
            },
            BoardFact::CommentAuthor {
                comment_id: ids.comment_root,
                author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Planner")),
            },
            BoardFact::CommentActorLink {
                comment_id: ids.comment_root,
                actor_link_id: Some(link_id),
            },
            BoardFact::CommentBlock {
                comment_id: ids.comment_root,
                position: 0,
                block: Some(CommentBlock::Text {
                    content: String::from("First paragraph"),
                }),
            },
            BoardFact::CommentBlock {
                comment_id: ids.comment_root,
                position: 1,
                block: Some(CommentBlock::Attachment {
                    attachment_id: CommentAttachmentId::new("att-wireframe"),
                    attachment: StoredAttachment {
                        storage_name: String::from("wireframe-01.png"),
                        display_name: String::from("wireframe.png"),
                        media_type: String::from("image/png"),
                        size_bytes: 8_192,
                    },
                }),
            },
            BoardFact::CommentTask {
                comment_id: ids.comment_reply,
                task_id: ids.parent,
            },
            BoardFact::CommentParent {
                comment_id: ids.comment_reply,
                parent_comment_id: Some(ids.comment_root),
            },
            BoardFact::CommentAuthor {
                comment_id: ids.comment_reply,
                author: BoardAuthor::user(),
            },
            BoardFact::CommentBlock {
                comment_id: ids.comment_reply,
                position: 0,
                block: Some(CommentBlock::Text {
                    content: String::from("Looks good"),
                }),
            },
        ],
    )?;
    append_all(store, &[create_entry])?;
    populate_rich_snippet_and_comment_clears(store, proj, ids)
}

fn populate_rich_snippet_and_comment_clears(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
) -> Result<(), Box<dyn Error>> {
    let clear_entry = NewBoardEntry::new(
        proj.clone(),
        BoardEventActor::user(),
        1_080,
        vec![
            BoardFact::SnippetSource {
                snippet_id: ids.snippet_id,
                source: None,
            },
            BoardFact::SnippetDeleted {
                snippet_id: ids.snippet_id,
                deleted: true,
            },
            BoardFact::SnippetDeleted {
                snippet_id: ids.snippet_id,
                deleted: false,
            },
            BoardFact::CommentActorLink {
                comment_id: ids.comment_root,
                actor_link_id: None,
            },
            BoardFact::CommentBlock {
                comment_id: ids.comment_root,
                position: 0,
                block: None,
            },
            BoardFact::CommentParent {
                comment_id: ids.comment_reply,
                parent_comment_id: None,
            },
            BoardFact::CommentDeleted {
                comment_id: ids.comment_reply,
                deleted: true,
            },
            BoardFact::CommentDeleted {
                comment_id: ids.comment_reply,
                deleted: false,
            },
        ],
    )?;
    append_all(store, &[clear_entry])
}

fn populate_rich_drafts(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
    agent_actor: &BoardEventActor,
) -> Result<(), Box<dyn Error>> {
    let create_entry = NewBoardEntry::new(
        proj.clone(),
        agent_actor.clone(),
        1_090,
        vec![
            BoardFact::DraftTarget {
                draft_id: ids.draft_task,
                target: DraftTarget::Task(ids.parent),
            },
            BoardFact::DraftKind {
                draft_id: ids.draft_task,
                kind: DraftKind::Design,
            },
            BoardFact::DraftTitle {
                draft_id: ids.draft_task,
                title: String::from("Board schema draft"),
            },
            BoardFact::DraftFilePath {
                draft_id: ids.draft_task,
                file_path: String::from("drafts/schema.html"),
            },
            BoardFact::DraftStoredFile {
                draft_id: ids.draft_task,
                stored_file: Some(String::from("schema-blob.html")),
            },
            BoardFact::DraftAuthor {
                draft_id: ids.draft_task,
                author: String::from("Designer"),
            },
            BoardFact::DraftStatus {
                draft_id: ids.draft_task,
                status: StoredDraftStatus::Waiting,
            },
            BoardFact::DraftSlug {
                draft_id: ids.draft_task,
                slug: Some(DraftSlug::parse("schema-layout")?),
            },
            BoardFact::DraftLastTouchedConversation {
                draft_id: ids.draft_task,
                conversation_id: Some(ids.conv_id),
            },
            BoardFact::DraftTarget {
                draft_id: ids.draft_milestone,
                target: DraftTarget::Milestone(ids.m1),
            },
            BoardFact::DraftKind {
                draft_id: ids.draft_milestone,
                kind: DraftKind::Design,
            },
            BoardFact::DraftTitle {
                draft_id: ids.draft_milestone,
                title: String::from("Milestone spec"),
            },
            BoardFact::DraftFilePath {
                draft_id: ids.draft_milestone,
                file_path: String::from("drafts/m1.md"),
            },
            BoardFact::DraftStoredFile {
                draft_id: ids.draft_milestone,
                stored_file: Some(String::from("m1.md")),
            },
            BoardFact::DraftAuthor {
                draft_id: ids.draft_milestone,
                author: String::from("Architect"),
            },
            BoardFact::DraftStatus {
                draft_id: ids.draft_milestone,
                status: StoredDraftStatus::Rejected,
            },
            BoardFact::DraftFeedback {
                draft_id: ids.draft_milestone,
                feedback: Some(String::from("Trim scope")),
            },
            BoardFact::DraftDecidedAt {
                draft_id: ids.draft_milestone,
                decided_at: Some(1_090),
            },
            BoardFact::DraftLastTouchedConversation {
                draft_id: ids.draft_milestone,
                conversation_id: Some(ids.conv_id),
            },
            BoardFact::DraftPendingRejection {
                draft_id: ids.draft_milestone,
                pending: true,
            },
        ],
    )?;
    append_all(store, &[create_entry])?;
    populate_rich_draft_decisions(store, proj, ids)
}

fn populate_rich_draft_decisions(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
) -> Result<(), Box<dyn Error>> {
    let decide_entry = NewBoardEntry::new(
        proj.clone(),
        BoardEventActor::user(),
        1_100,
        vec![
            BoardFact::DraftStoredFile {
                draft_id: ids.draft_milestone,
                stored_file: None,
            },
            BoardFact::DraftFeedback {
                draft_id: ids.draft_milestone,
                feedback: None,
            },
            BoardFact::DraftDecidedAt {
                draft_id: ids.draft_milestone,
                decided_at: None,
            },
            BoardFact::DraftLastTouchedConversation {
                draft_id: ids.draft_milestone,
                conversation_id: None,
            },
            BoardFact::DraftPendingRejection {
                draft_id: ids.draft_milestone,
                pending: false,
            },
            BoardFact::DraftDeleted {
                draft_id: ids.draft_milestone,
                deleted: true,
            },
            BoardFact::DraftDeleted {
                draft_id: ids.draft_milestone,
                deleted: false,
            },
            BoardFact::DraftStatus {
                draft_id: ids.draft_task,
                status: StoredDraftStatus::Rejected,
            },
            BoardFact::DraftFeedback {
                draft_id: ids.draft_task,
                feedback: Some(String::from("Clarify indexes")),
            },
            BoardFact::DraftDecidedAt {
                draft_id: ids.draft_task,
                decided_at: Some(1_100),
            },
            BoardFact::DraftPendingRejection {
                draft_id: ids.draft_task,
                pending: true,
            },
        ],
    )?;
    append_all(store, &[decide_entry])
}

fn populate_rich_evidence_and_requests(
    store: &SqliteStore,
    proj: &ProjectId,
    ids: &RichBoardIds,
) -> Result<(), Box<dyn Error>> {
    let entries = vec![
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_105,
            vec![
                BoardFact::EvidenceTask {
                    evidence_id: ids.evidence_id,
                    task_id: ids.parent,
                },
                BoardFact::EvidenceKind {
                    evidence_id: ids.evidence_id,
                    kind: TaskEvidenceKind::Command,
                },
                BoardFact::EvidenceTitle {
                    evidence_id: ids.evidence_id,
                    title: String::from("cargo test -p beamshift-store"),
                },
                BoardFact::EvidenceSummary {
                    evidence_id: ids.evidence_id,
                    summary: String::from("All tests passed"),
                },
                BoardFact::EvidenceReference {
                    evidence_id: ids.evidence_id,
                    reference: String::from("crates/store/src/board_ledger"),
                },
                BoardFact::EvidenceAuthor {
                    evidence_id: ids.evidence_id,
                    author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Worker")),
                },
                BoardFact::EvidenceDeleted {
                    evidence_id: ids.evidence_id,
                    deleted: false,
                },
                BoardFact::RequestTask {
                    request_id: ids.request_id,
                    task_id: ids.parent,
                },
                BoardFact::RequestQuestion {
                    request_id: ids.request_id,
                    question: String::from("Keep legacy tables?"),
                },
                BoardFact::RequestStatus {
                    request_id: ids.request_id,
                    status: TaskRequestStatus::Open,
                },
                BoardFact::RequestAuthor {
                    request_id: ids.request_id,
                    author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Worker")),
                },
                BoardFact::RequestAnswer {
                    request_id: ids.request_id,
                    answer: Some(String::from("Until cutover")),
                },
                BoardFact::RequestResolvedAt {
                    request_id: ids.request_id,
                    resolved_at: Some(1_105),
                },
                BoardFact::RequestStatus {
                    request_id: ids.request_id,
                    status: TaskRequestStatus::Answered,
                },
                BoardFact::RequestDeleted {
                    request_id: ids.request_id,
                    deleted: false,
                },
            ],
        )?,
        NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_110,
            vec![
                BoardFact::RequestAnswer {
                    request_id: ids.request_id,
                    answer: None,
                },
                BoardFact::RequestResolvedAt {
                    request_id: ids.request_id,
                    resolved_at: None,
                },
            ],
        )?,
    ];
    append_all(store, &entries)
}

#[test]
fn full_round_trip_portability_across_sqlite_and_in_memory() -> Result<(), Box<dyn Error>> {
    let dir_a = TempStoreDir::new("roundtrip-a")?;
    let dir_b = TempStoreDir::new("roundtrip-b")?;
    let store_a = SqliteStore::open(&dir_a.path)?;
    let store_b = SqliteStore::open(&dir_b.path)?;
    let mem_store = InMemoryBoardLedgerStore::new();

    let proj = create_test_project(&store_a, "proj-rich")?;
    assert_eq!(create_test_project(&store_b, "proj-rich")?, proj);

    let ids = allocate_rich_board_ids(&store_a)?;
    let link_id = AccessLinkId::new(7)?;
    let agent_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Manager"),
        subject: Some(String::from("manager:42")),
        link_id: Some(link_id),
    };

    populate_rich_milestones(&store_a, &proj, &ids, link_id)?;
    populate_rich_tasks(&store_a, &proj, &ids, link_id, &agent_actor)?;
    populate_rich_snippets_and_comments(&store_a, &proj, &ids, link_id, &agent_actor)?;
    populate_rich_drafts(&store_a, &proj, &ids, &agent_actor)?;
    populate_rich_evidence_and_requests(&store_a, &proj, &ids)?;

    let entries_a = store_a.read_all_entries(&proj)?;
    assert_eq!(entries_a.len(), 13);

    assert_eq!(
        copy_project_ledger(&store_a, &store_b, &proj, 2)?,
        entries_a.len()
    );
    assert_eq!(
        copy_project_ledger(&store_a, &mem_store, &proj, 3)?,
        entries_a.len()
    );

    let entries_b = store_b.read_all_entries(&proj)?;
    let entries_mem = mem_store.read_all_entries(&proj)?;
    assert_eq!(entries_b, entries_a);
    assert_eq!(entries_mem, entries_a);

    let fold_a = store_a.fold_project(&proj)?;
    let fold_b = store_b.fold_project(&proj)?;
    let fold_mem = mem_store.fold_project(&proj)?;
    assert_eq!(fold_b, fold_a);
    assert_eq!(fold_mem, fold_a);
    assert_eq!(fold_b.to_project_board(), fold_a.to_project_board());
    assert_eq!(fold_mem.to_project_board(), fold_a.to_project_board());

    let events_a = derive_board_events_since(proj.clone(), &entries_a, BoardRowId::ZERO, 1_000)?;
    let events_b = derive_board_events_since(proj.clone(), &entries_b, BoardRowId::ZERO, 1_000)?;
    let events_mem = derive_board_events_since(proj, &entries_mem, BoardRowId::ZERO, 1_000)?;
    assert_ne!(events_a.len(), 0);
    assert_eq!(events_b, events_a);
    assert_eq!(events_mem, events_a);

    for tid in [ids.sub_a, ids.sub_b, ids.sub_c, ids.sub_d, ids.older_task] {
        assert_eq!(fold_b.task_display_key(tid), fold_a.task_display_key(tid));
        assert_eq!(fold_mem.task_display_key(tid), fold_a.task_display_key(tid));
        assert_eq!(
            fold_b.raw_subtask_number(tid),
            fold_a.raw_subtask_number(tid)
        );
    }
    assert_eq!(
        fold_a.task_display_key(ids.sub_a).as_deref(),
        Some(format!("#{}.1", ids.parent.as_i64()).as_str())
    );
    assert_eq!(fold_a.task_display_key(ids.sub_b), None);
    assert_eq!(fold_a.raw_subtask_number(ids.sub_b), Some(2));
    assert_eq!(
        fold_a.task_display_key(ids.sub_d).as_deref(),
        Some(format!("#{}.4", ids.parent.as_i64()).as_str())
    );
    assert_eq!(
        fold_a.task_display_key(ids.older_task).as_deref(),
        Some(format!("#{}.5", ids.parent.as_i64()).as_str())
    );
    assert_eq!(
        fold_a.task_display_key(ids.sub_c).as_deref(),
        Some(format!("#{}.1", ids.parent_two.as_i64()).as_str())
    );

    assert_eq!(
        fold_b.find_comment_attachment(&CommentAttachmentId::new("att-wireframe")),
        fold_a.find_comment_attachment(&CommentAttachmentId::new("att-wireframe"))
    );
    assert_eq!(
        fold_b.pending_draft_rejections_for_conversation(ids.conv_id),
        fold_a.pending_draft_rejections_for_conversation(ids.conv_id)
    );
    assert_eq!(
        fold_b
            .pending_draft_rejections_for_conversation(ids.conv_id)
            .len(),
        1
    );

    assert!(store_b.allocate_task_id()? > ids.older_task);
    assert!(store_b.allocate_milestone_id()? > ids.m2);
    assert!(store_b.allocate_task_relation_id()? > ids.rel_sym);
    assert!(store_b.allocate_milestone_dependency_id()? > ids.ms_dep);
    assert!(store_b.allocate_task_snippet_id()? > ids.snippet_id);
    assert!(store_b.allocate_task_comment_id()? > ids.comment_reply);
    assert!(store_b.allocate_draft_id()? > ids.draft_milestone);
    assert!(store_b.allocate_task_evidence_id()? > ids.evidence_id);
    assert!(store_b.allocate_task_request_id()? > ids.request_id);
    assert!(mem_store.allocate_task_id()? > ids.older_task);
    Ok(())
}

#[test]
fn copy_all_project_ledgers_preserves_multi_project_state_and_sequences()
-> Result<(), Box<dyn Error>> {
    let dir_a = TempStoreDir::new("copy-all-a")?;
    let dir_b = TempStoreDir::new("copy-all-b")?;
    let store_a = SqliteStore::open(&dir_a.path)?;
    let store_b = SqliteStore::open(&dir_b.path)?;
    let mem_store = InMemoryBoardLedgerStore::new();

    let p1 = create_test_project(&store_a, "proj-alpha")?;
    let p2 = create_test_project(&store_a, "proj-beta")?;
    assert_eq!(create_test_project(&store_b, "proj-alpha")?, p1);
    assert_eq!(create_test_project(&store_b, "proj-beta")?, p2);

    let t1 = store_a.allocate_task_id()?;
    let t2 = store_a.allocate_task_id()?;
    let t3 = store_a.allocate_task_id()?;

    let entries = vec![
        NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            100,
            task_creation_facts(t1, "Alpha parent", None, None, Some(TaskStatus::InProgress)),
        )?,
        NewBoardEntry::new(
            p2.clone(),
            BoardEventActor::user(),
            101,
            task_creation_facts(t2, "Beta task", None, None, Some(TaskStatus::Ready)),
        )?,
        NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            102,
            task_creation_facts(t3, "Alpha child", Some(t1), None, None),
        )?,
    ];
    append_all(&store_a, &entries)?;

    assert_eq!(copy_all_project_ledgers(&store_a, &store_b, 2)?, 3);
    assert_eq!(copy_all_project_ledgers(&store_a, &mem_store, 2)?, 3);

    for pid in [&p1, &p2] {
        let src_fold = store_a.fold_project(pid)?;
        let dst_fold = store_b.fold_project(pid)?;
        let mem_fold = mem_store.fold_project(pid)?;
        let src_board = src_fold.to_project_board();
        let dst_board = dst_fold.to_project_board();
        let mem_board = mem_fold.to_project_board();
        assert_eq!(dst_board, mem_board);
        assert_eq!(dst_board.milestones, src_board.milestones);
        assert_eq!(dst_board.tasks, src_board.tasks);
        assert_eq!(dst_board.task_relations, src_board.task_relations);
        assert_eq!(
            dst_board.milestone_dependencies,
            src_board.milestone_dependencies
        );
        assert_eq!(dst_board.task_snippets, src_board.task_snippets);
        assert_eq!(dst_board.drafts, src_board.drafts);
        assert_eq!(dst_board.comments, src_board.comments);
        assert_eq!(dst_board.evidence, src_board.evidence);
        assert_eq!(dst_board.requests, src_board.requests);
    }
    assert_eq!(
        store_b.fold_project(&p1)?.task_display_key(t3),
        store_a.fold_project(&p1)?.task_display_key(t3)
    );
    assert!(store_b.allocate_task_id()? > t3);
    assert!(mem_store.allocate_task_id()? > t3);
    Ok(())
}

#[test]
fn persistence_across_reopen_preserves_sequences_and_folded_state() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("reopen")?;
    let proj_keep;
    let t1;
    let allocated_before: Vec<(BoardEntityKind, i64)>;
    let board_before;

    {
        let store = SqliteStore::open(&dir.path)?;
        proj_keep = create_test_project(&store, "proj-keep")?;
        let proj_drop = create_test_project(&store, "proj-drop")?;

        t1 = store.allocate_task_id()?;
        let t2 = store.allocate_task_id()?;
        let t_drop = store.allocate_task_id()?;

        let entries = vec![
            NewBoardEntry::new(
                proj_keep.clone(),
                BoardEventActor::user(),
                500,
                task_creation_facts(
                    t1,
                    "Persistent parent",
                    None,
                    None,
                    Some(TaskStatus::InProgress),
                ),
            )?,
            NewBoardEntry::new(
                proj_keep.clone(),
                BoardEventActor::user(),
                501,
                task_creation_facts(t2, "Persistent child", Some(t1), None, None),
            )?,
            NewBoardEntry::new(
                proj_drop.clone(),
                BoardEventActor::user(),
                502,
                task_creation_facts(t_drop, "Ephemeral", None, None, Some(TaskStatus::Recorded)),
            )?,
            NewBoardEntry::new(
                proj_keep.clone(),
                BoardEventActor::user(),
                503,
                vec![BoardFact::TaskDeleted {
                    task_id: t2,
                    deleted: true,
                }],
            )?,
        ];
        append_all(&store, &entries)?;
        assert!(store.delete_project(&proj_drop)?);

        let mut pairs = Vec::new();
        for &kind in BoardEntityKind::ALL {
            pairs.push((kind, store.allocate_entity_id(kind)?));
        }
        allocated_before = pairs;
        board_before = store.fold_project(&proj_keep)?.to_project_board();
    }

    let reopened = SqliteStore::open(&dir.path)?;
    assert_eq!(reopened.status()?.schema_version, SchemaVersion::new(66));
    assert_eq!(
        reopened.fold_project(&proj_keep)?.to_project_board(),
        board_before
    );
    assert_eq!(
        reopened.find_entity_project(BoardEntityKind::Task, t1.as_i64())?,
        Some(proj_keep)
    );
    for (kind, prev_id) in allocated_before {
        assert_eq!(reopened.allocate_entity_id(kind)?, prev_id + 1);
    }
    Ok(())
}

#[test]
fn optimistic_concurrency_conflict_and_commit_with_fold_retries() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("cas")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj = create_test_project(&store, "proj-cas")?;

    let t1 = store.allocate_task_id()?;
    let t2 = store.allocate_task_id()?;
    let t3 = store.allocate_task_id()?;

    let first = NewBoardEntry::new(
        proj.clone(),
        BoardEventActor::user(),
        1_000,
        task_creation_facts(t1, "First", None, None, Some(TaskStatus::Recorded)),
    )?;
    let committed = match store.append_entry(&first, Some(BoardRowId::ZERO))? {
        BoardLedgerAppendResult::Appended(entry) => entry,
        BoardLedgerAppendResult::Conflict { .. } => return Err("expected initial append".into()),
    };
    assert_eq!(committed.row_id, BoardRowId::new(1));

    assert_eq!(
        store.append_entry(&first, Some(BoardRowId::ZERO))?,
        BoardLedgerAppendResult::Conflict {
            current_latest_row_id: committed.row_id,
        }
    );

    let noop = store.commit_with_fold::<_, BoardRuleError, _>(&proj, 2, |_, _| {
        Ok(BoardLedgerPlannedWrite::NoOp(99usize))
    })?;
    assert!(noop.entry.is_none());
    assert_eq!(noop.output, 99);

    let attempts = AtomicUsize::new(0);
    let retried = store.commit_with_fold::<_, BoardRuleError, _>(&proj, 3, |fold, s| {
        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
        if attempt == 0 {
            let racer = NewBoardEntry::new(
                proj.clone(),
                BoardEventActor::user(),
                1_001,
                task_creation_facts(t2, "Racer", None, None, Some(TaskStatus::Ready)),
            )
            .map_err(|_| BoardRuleError::TaskNotFound { id: t2 })?;
            assert!(matches!(
                s.append_entry(&racer, None),
                Ok(BoardLedgerAppendResult::Appended(_))
            ));
            assert!(fold.latest_row_id() < s.latest_row_id(&proj).unwrap_or(BoardRowId::ZERO));
        }
        let mine = NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_002,
            task_creation_facts(t3, "Winner", None, None, Some(TaskStatus::Ready)),
        )
        .map_err(|_| BoardRuleError::TaskNotFound { id: t3 })?;
        Ok(BoardLedgerPlannedWrite::Append {
            entry: mine,
            output: attempt,
        })
    })?;
    assert_eq!(retried.output, 1);
    assert!(retried.entry.is_some());
    assert_eq!(retried.fold.visible_tasks().len(), 3);
    assert_commit_retry_limit_exceeded(&store, &proj, t1);
    Ok(())
}

fn assert_commit_retry_limit_exceeded(store: &SqliteStore, proj: &ProjectId, t1: TaskId) {
    let exhausted = store.commit_with_fold::<_, BoardRuleError, _>(proj, 1, |_, s| {
        let racer_id = s
            .allocate_task_id()
            .map_err(|_| BoardRuleError::TaskNotFound { id: t1 })?;
        let racer = NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_003,
            task_creation_facts(
                racer_id,
                "Always races",
                None,
                None,
                Some(TaskStatus::Ready),
            ),
        )
        .map_err(|_| BoardRuleError::TaskNotFound { id: racer_id })?;
        assert!(matches!(
            s.append_entry(&racer, None),
            Ok(BoardLedgerAppendResult::Appended(_))
        ));
        let blocked = NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            1_004,
            vec![BoardFact::TaskTitle {
                task_id: t1,
                title: String::from("Never lands"),
            }],
        )
        .map_err(|_| BoardRuleError::TaskNotFound { id: t1 })?;
        Ok(BoardLedgerPlannedWrite::Append {
            entry: blocked,
            output: (),
        })
    });
    assert!(matches!(
        exhausted,
        Err(BoardLedgerCommitError::RetryLimitExceeded { attempts: 1 })
    ));
}

#[test]
fn multi_project_isolation_ownership_and_cascade_delete() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("isolation")?;
    let store = SqliteStore::open(&dir.path)?;
    let p1 = create_test_project(&store, "proj-one")?;
    let p2 = create_test_project(&store, "proj-two")?;
    assert_eq!(
        create_test_project(&store, "proj-empty")?,
        ProjectId::new("proj-empty")
    );

    let m1 = store.allocate_milestone_id()?;
    let t1 = store.allocate_task_id()?;
    let t2 = store.allocate_task_id()?;

    let r1 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            100,
            vec![BoardFact::MilestoneTitle {
                milestone_id: m1,
                title: String::from("P1 Milestone"),
            }],
        )?,
    )?;
    let r2 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            p2.clone(),
            BoardEventActor::user(),
            101,
            task_creation_facts(t2, "P2 Task", None, None, Some(TaskStatus::Ready)),
        )?,
    )?;
    let r3 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            p1.clone(),
            BoardEventActor::user(),
            102,
            task_creation_facts(t1, "P1 Task", None, Some(m1), Some(TaskStatus::Recorded)),
        )?,
    )?;

    assert_eq!(store.list_project_ids()?, vec![p1.clone(), p2.clone()]);
    assert_eq!(store.latest_row_id(&p1)?, r3);
    assert_eq!(store.latest_row_id(&p2)?, r2);
    assert!(r1 < r2 && r2 < r3);

    assert_eq!(store.read_all_entries(&p1)?.len(), 2);
    assert_eq!(store.read_all_entries(&p2)?.len(), 1);
    assert_eq!(
        store.find_entity_project(BoardEntityKind::Milestone, m1.as_i64())?,
        Some(p1.clone())
    );
    assert_eq!(
        store.find_entity_project(BoardEntityKind::Task, t2.as_i64())?,
        Some(p2.clone())
    );
    assert_eq!(
        store.find_entity_project(BoardEntityKind::Task, 999_999)?,
        None
    );

    let hijack = NewBoardEntry::new(
        p2.clone(),
        BoardEventActor::user(),
        103,
        vec![BoardFact::MilestoneTitle {
            milestone_id: m1,
            title: String::from("Hijacked"),
        }],
    )?;
    assert!(matches!(
        store.append_entry(&hijack, None),
        Err(StoreError::BoardLedger(
            BoardLedgerStoreError::EntityProjectConflict {
                kind: BoardEntityKind::Milestone,
                entity_id,
                existing,
                incoming,
            }
        )) if entity_id == m1.as_i64() && existing == p1 && incoming == p2
    ));

    assert!(store.delete_project(&p1)?);
    assert_eq!(store.list_project_ids()?, vec![p2.clone()]);
    assert_eq!(store.latest_row_id(&p1)?, BoardRowId::ZERO);
    assert_eq!(
        store.find_entity_project(BoardEntityKind::Milestone, m1.as_i64())?,
        None
    );
    assert_eq!(store.fold_project(&p2)?.visible_tasks().len(), 1);
    assert!(store.allocate_task_id()? > t2);
    assert!(store.allocate_milestone_id()? > m1);
    Ok(())
}

#[test]
fn incremental_cursor_pagination_and_sync_fold() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("cursor")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj = create_test_project(&store, "proj-cursor")?;
    let task_id = store.allocate_task_id()?;

    let r1 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            10,
            task_creation_facts(task_id, "V1", None, None, Some(TaskStatus::Recorded)),
        )?,
    )?;
    let r2 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            20,
            vec![BoardFact::TaskTitle {
                task_id,
                title: String::from("V2"),
            }],
        )?,
    )?;
    let r3 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            30,
            vec![BoardFact::TaskTitle {
                task_id,
                title: String::from("V3"),
            }],
        )?,
    )?;
    let r4 = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            40,
            vec![BoardFact::TaskTitle {
                task_id,
                title: String::from("V4"),
            }],
        )?,
    )?;

    assert_eq!(
        store.read_entries(&proj, BoardRowId::ZERO, Some(0))?,
        Vec::new()
    );

    let page1 = store.read_entries(&proj, BoardRowId::ZERO, Some(2))?;
    assert_eq!(
        page1.iter().map(|e| e.row_id).collect::<Vec<_>>(),
        vec![r1, r2]
    );

    let page2 = store.read_entries(&proj, r2, Some(2))?;
    assert_eq!(
        page2.iter().map(|e| e.row_id).collect::<Vec<_>>(),
        vec![r3, r4]
    );

    assert_eq!(store.read_entries(&proj, r4, None)?, Vec::new());
    assert_eq!(
        store.read_entries(&proj, BoardRowId::new(r4.as_i64() + 10), None)?,
        Vec::new()
    );

    let mut fold = BoardFold::new(proj.clone());
    for entry in &page1 {
        fold.apply_entry(entry)?;
    }
    assert_eq!(
        fold.visible_task(task_id).map(|t| t.title),
        Some(String::from("V2"))
    );
    assert_eq!(store.sync_fold(&mut fold)?, 2);
    assert_eq!(fold, store.fold_project(&proj)?);
    assert_eq!(
        fold.visible_task(task_id).map(|t| t.title),
        Some(String::from("V4"))
    );
    Ok(())
}

fn read_milestone_fact_storage_snapshot(
    store: &SqliteStore,
    set_row: BoardRowId,
    untouched_row: BoardRowId,
    cleared_row: BoardRowId,
) -> Result<(Option<i64>, i64, Option<i64>), StoreError> {
    store.with_connection(move |conn| {
        let set_val: Option<i64> = conn
            .query_row(
                "SELECT milestone_id FROM board_fact_task_milestone WHERE entry_row_id = ?1;",
                params![set_row.as_i64()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "test read set milestone",
                source,
            })?;
        let untouched_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM board_fact_task_milestone WHERE entry_row_id = ?1;",
                params![untouched_row.as_i64()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "test count untouched milestone",
                source,
            })?;
        let cleared_val: Option<i64> = conn
            .query_row(
                "SELECT milestone_id FROM board_fact_task_milestone WHERE entry_row_id = ?1;",
                params![cleared_row.as_i64()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "test read cleared milestone",
                source,
            })?;
        Ok((set_val, untouched_count, cleared_val))
    })
}

#[test]
fn migration_v46_upgrades_from_v45_and_validates_inputs() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("v46-upgrade")?;
    {
        let db_path = dir.path.join(crate::DATABASE_FILENAME);
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        let registry = build_permission_registry()?;
        let pre_v46: Vec<Migration> = migrations::MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(46))
            .collect();
        apply_migrations(&mut connection, &pre_v46, &registry)?;
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let orphan = NewBoardEntry::new(
        ProjectId::new("does-not-exist"),
        BoardEventActor::user(),
        10,
        vec![BoardFact::TaskTitle {
            task_id: TaskId::new(1),
            title: String::from("Orphan"),
        }],
    )?;
    assert!(matches!(
        store.append_entry(&orphan, None),
        Err(StoreError::ProjectNotFound { .. })
    ));

    let proj = create_test_project(&store, "proj-empty-facts")?;
    let empty_entry = NewBoardEntry {
        project_id: proj,
        actor: BoardEventActor::user(),
        created_at: 10,
        facts: Vec::new(),
    };
    assert!(matches!(
        store.append_entry(&empty_entry, None),
        Err(StoreError::BoardLedger(BoardLedgerStoreError::EmptyFacts))
    ));
    Ok(())
}

#[test]
fn unset_vs_clear_storage_and_change_feed_signals() -> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("sparse-change-feed")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj = create_test_project(&store, "proj-sparse")?;

    let m1 = store.allocate_milestone_id()?;
    let t1 = store.allocate_task_id()?;
    let consumer = store.change_log().consumer();

    let set_row = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            100,
            vec![
                BoardFact::MilestoneTitle {
                    milestone_id: m1,
                    title: String::from("M1"),
                },
                BoardFact::TaskTitle {
                    task_id: t1,
                    title: String::from("T1"),
                },
                BoardFact::TaskMilestone {
                    task_id: t1,
                    milestone_id: Some(m1),
                },
            ],
        )?,
    )?;
    let untouched_row = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            200,
            vec![BoardFact::TaskTitle {
                task_id: t1,
                title: String::from("T1 renamed"),
            }],
        )?,
    )?;
    let cleared_row = append_unconditional(
        &store,
        &NewBoardEntry::new(
            proj.clone(),
            BoardEventActor::user(),
            300,
            vec![BoardFact::TaskMilestone {
                task_id: t1,
                milestone_id: None,
            }],
        )?,
    )?;

    let (set_val, untouched_count, cleared_val) =
        read_milestone_fact_storage_snapshot(&store, set_row, untouched_row, cleared_row)?;
    assert_eq!(set_val, Some(m1.as_i64()));
    assert_eq!(untouched_count, 0);
    assert_eq!(cleared_val, None);

    let changes = consumer.drain();
    assert!(changes.iter().any(|c| c.table == "board_entries"));
    assert!(
        changes
            .iter()
            .any(|c| c.table == "board_fact_task_milestone")
    );
    let signals = store.resolve_table_change_signals(changes)?;
    assert_eq!(
        signals,
        vec![ChangeSignal::for_project(ChangeTopic::Board, proj)]
    );

    assert_eq!(
        TableChange {
            action: RowAction::Insert,
            table: String::from("board_entries"),
            rowid: 1,
        }
        .topic(),
        Some(ChangeTopic::Board)
    );
    assert_eq!(
        TableChange {
            action: RowAction::Insert,
            table: String::from("board_fact_task_parent"),
            rowid: 1,
        }
        .topic(),
        Some(ChangeTopic::Board)
    );
    assert_eq!(
        TableChange {
            action: RowAction::Update,
            table: String::from("board_entity_sequences"),
            rowid: 1,
        }
        .topic(),
        None
    );
    Ok(())
}

fn seed_rich_v46_legacy_db(db_path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let mut connection = Connection::open(db_path)?;
    configure_connection(&connection)?;
    let registry = build_permission_registry()?;
    let pre_v47: Vec<Migration> = migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(47))
        .collect();
    apply_migrations(&mut connection, &pre_v47, &registry)?;
    seed_v46_projects_and_tasks(&connection)?;
    seed_v46_board_children_and_events(&connection)?;
    Ok(())
}

fn seed_v46_projects_and_tasks(connection: &Connection) -> Result<(), Box<dyn Error>> {
    let statements = [
        "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
         VALUES ('proj-v47', 'Rich V47', '/tmp/proj-v47', 'local', 100, 100);",
        "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
         VALUES ('proj-empty', 'Empty V47', '/tmp/proj-empty', 'local', 100, 100);",
        "INSERT INTO roles (id, name, immutable, created_at, updated_at)
         VALUES (70, 'v47-role', 0, 100, 100);",
        "INSERT INTO access_links
            (id, role_id, token_hash, label, single_use, created_at)
         VALUES (71, 70, 'hash-v47-link', 'Reviewer Key', 0, 100);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (40, 'proj-v47', NULL, 0, 0, 150, 1, 3, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (41, 'proj-empty', NULL, 0, 0, 150, 1, 9, 'manager', NULL);",
        "INSERT INTO milestones (id, project_id, title, description, created_at, updated_at)
         VALUES (10, 'proj-v47', 'Milestone Alpha', 'First wave', 200, 210);",
        "INSERT INTO milestones (id, project_id, title, description, created_at, updated_at)
         VALUES (11, 'proj-v47', 'Milestone Beta', 'Second wave', 205, 205);",
        "INSERT INTO milestone_dependencies
            (id, project_id, milestone_id, depends_on_milestone_id, created_at, updated_at)
         VALUES (30, 'proj-v47', 11, 10, 220, 220);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (100, 'proj-v47', NULL, 10, 'Parent Task', 'Top body', 'in_progress',
                 'orchestrated', 'feature', 71, 300, 310);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (102, 'proj-v47', 100, 10, 'First Sub', 'Sub 1', NULL,
                 'orchestrated', 'todo', NULL, 301, 301);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (105, 'proj-v47', 100, 10, 'Second Sub', 'Sub 2', 'in_review',
                 'orchestrated', 'bug', 71, 302, 315);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (109, 'proj-v47', 100, 10, 'Third Sub', 'Sub 3', 'done',
                 'orchestrated', 'chore', NULL, 303, 303);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (120, 'proj-v47', NULL, 11, 'Blocked Task', 'Waits on parent', 'ready',
                 'manual', 'research', NULL, 305, 305);",
    ];
    for sql in statements {
        assert_eq!(connection.execute(sql, [])?, 1);
    }
    Ok(())
}

fn seed_v46_board_children_and_events(connection: &Connection) -> Result<(), Box<dyn Error>> {
    let statements = [
        "INSERT INTO task_relations
            (id, project_id, from_task_id, to_task_id, kind, created_at, updated_at)
         VALUES (50, 'proj-v47', 120, 100, 'depends_on', 320, 320);",
        "INSERT INTO task_snippets
            (id, project_id, task_id, content, source, created_at, updated_at)
         VALUES (60, 'proj-v47', 105, 'critical quote', 'notes.md', 330, 330);",
        "INSERT INTO task_comments
            (id, task_id, parent_comment_id, author_kind, author_label, actor_link_id,
             created_at, updated_at)
         VALUES (70, 105, NULL, 'user', 'User', 71, 340, 340);",
        "INSERT INTO task_comment_blocks (id, comment_id, position, kind)
         VALUES (700, 70, 0, 'attachment');",
        "INSERT INTO task_comment_block_attachment
            (block_id, attachment_id, storage_name, display_name, media_type, size_bytes)
         VALUES (700, 'att-v47-1', 'shot-v47.png', 'shot.png', 'image/png', 4096);",
        "INSERT INTO task_comment_blocks (id, comment_id, position, kind)
         VALUES (701, 70, 1, 'text');",
        "INSERT INTO task_comment_block_text (block_id, content)
         VALUES (701, 'See screenshot above');",
        "INSERT INTO task_comments
            (id, task_id, parent_comment_id, author_kind, author_label, actor_link_id,
             created_at, updated_at)
         VALUES (71, 105, 70, 'agent', 'PM', NULL, 345, 345);",
        "INSERT INTO task_comment_blocks (id, comment_id, position, kind)
         VALUES (702, 71, 0, 'text');",
        "INSERT INTO task_comment_block_text (block_id, content)
         VALUES (702, 'Acknowledged');",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, summary, created_at)
         VALUES (1, 'proj-v47', 100, 'task_created', 'user', 'User', 'Created #100', 300);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, summary, created_at)
         VALUES (2, 'proj-v47', 105, 'draft_decided', 'user', 'User', 'Rejected draft', 360);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, summary, created_at)
         VALUES (3, 'proj-v47', 120, 'task_created', 'user', 'User', 'Created #120', 370);",
        "INSERT INTO board_events
            (seq, project_id, kind, actor_kind, actor_label, summary, created_at)
         VALUES (9, 'proj-empty', 'task_deleted', 'user', 'User', 'Old deleted task', 380);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, stored_file,
             author, status, feedback, created_at, updated_at, decided_at,
             last_touched_conversation_id, pending_rejection_event_seq)
         VALUES (80, 'proj-v47', 105, NULL, 'design', 'UI Mock', 'mock.html', 'abc.html',
                 'PM', 'rejected', 'Fix spacing', 350, 360, 360, 40, 2);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, stored_file,
             author, status, feedback, created_at, updated_at, decided_at,
             last_touched_conversation_id, pending_rejection_event_seq)
         VALUES (81, 'proj-v47', NULL, 10, 'technical', 'Arch Spec', 'arch.md', NULL,
                 'PM', 'waiting', '', 355, 355, NULL, 40, NULL);",
        "INSERT INTO task_evidence
            (id, task_id, kind, title, summary, reference, author_kind, author_label,
             created_at, updated_at)
         VALUES (90, 105, 'command', 'cargo test', 'all green', 'cargo test', 'agent', 'Worker',
                 365, 365);",
        "INSERT INTO task_requests
            (id, task_id, question, status, answer, author_kind, author_label,
             created_at, updated_at, resolved_at)
         VALUES (95, 105, 'Ship today?', 'open', '', 'agent', 'Worker', 370, 370, NULL);",
        "INSERT INTO task_requests
            (id, task_id, question, status, answer, author_kind, author_label,
             created_at, updated_at, resolved_at)
         VALUES (96, 105, 'Use cache?', 'answered', 'Yes', 'agent', 'Worker', 371, 375, 375);",
        "UPDATE sqlite_sequence SET seq = 250 WHERE name = 'tasks';",
    ];
    for sql in statements {
        assert_eq!(connection.execute(sql, [])?, 1);
    }
    Ok(())
}

fn assert_legacy_board_objects_dropped(store: &SqliteStore) -> Result<(), Box<dyn Error>> {
    let legacy_objects = [
        "milestones",
        "tasks",
        "task_relations",
        "milestone_dependencies",
        "task_snippets",
        "board_drafts",
        "task_comments",
        "task_comment_blocks",
        "task_comment_block_text",
        "task_comment_block_attachment",
        "task_evidence",
        "task_requests",
        "board_events",
        "trg_conversations_clear_draft_pending",
        "trg_board_drafts_clear_pending_on_conv_null",
    ];
    let existing: Vec<String> = store.with_connection(|conn| {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'trigger');")
            .map_err(|source| StoreError::Query {
                operation: "inspect sqlite_master after v47",
                source,
            })?;
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .map_err(|source| StoreError::Query {
                operation: "query sqlite_master after v47",
                source,
            })?
            .collect::<Result<_, _>>()
            .map_err(|source| StoreError::Query {
                operation: "read sqlite_master after v47",
                source,
            })?;
        Ok(names)
    })?;
    for object_name in legacy_objects {
        assert!(
            !existing.iter().any(|name| name == object_name),
            "legacy schema object {object_name} should be dropped"
        );
    }
    Ok(())
}

fn assert_v47_migrated_board_contents(
    board: &beamshift_core::board::ProjectBoard,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(board.milestones.len(), 2);
    assert_eq!(board.milestones[0].id, MilestoneId::new(10));
    assert_eq!(board.milestones[0].created_at, 200);
    assert_eq!(board.milestones[0].updated_at, 210);
    assert_eq!(board.milestone_dependencies.len(), 1);
    assert_eq!(
        board.milestone_dependencies[0].id,
        MilestoneDependencyId::new(30)
    );

    assert_eq!(board.tasks.len(), 5);
    let sub1 = board
        .tasks
        .iter()
        .find(|task| task.id == TaskId::new(102))
        .ok_or("missing subtask 102")?;
    let sub2 = board
        .tasks
        .iter()
        .find(|task| task.id == TaskId::new(105))
        .ok_or("missing subtask 105")?;
    let sub3 = board
        .tasks
        .iter()
        .find(|task| task.id == TaskId::new(109))
        .ok_or("missing subtask 109")?;
    assert_eq!(sub1.display_key(), "#100.1");
    assert_eq!(sub2.display_key(), "#100.2");
    assert_eq!(sub3.display_key(), "#100.3");
    assert_eq!(sub2.created_at, 302);
    assert_eq!(sub2.updated_at, 315);
    assert_eq!(sub2.actor_link_id, Some(AccessLinkId::new(71)?));

    assert_eq!(board.task_relations.len(), 1);
    assert_eq!(board.task_relations[0].id, TaskRelationId::new(50));
    assert_eq!(board.task_snippets.len(), 1);
    assert_eq!(board.task_snippets[0].id, TaskSnippetId::new(60));
    assert_eq!(board.task_snippets[0].source, "notes.md");

    assert_eq!(board.comments.len(), 2);
    assert_eq!(board.comments[0].id, TaskCommentId::new(70));
    assert_eq!(
        board.comments[0].actor_link_label.as_deref(),
        Some("Reviewer Key")
    );
    assert_eq!(
        board.comments[0].blocks,
        vec![
            CommentBlock::Attachment {
                attachment_id: CommentAttachmentId::new("att-v47-1"),
                attachment: StoredAttachment {
                    storage_name: String::from("shot-v47.png"),
                    display_name: String::from("shot.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 4096,
                },
            },
            CommentBlock::Text {
                content: String::from("See screenshot above"),
            },
        ]
    );
    assert_eq!(
        board.comments[1].parent_comment_id,
        Some(TaskCommentId::new(70))
    );

    assert_eq!(board.drafts.len(), 2);
    let rejected_draft = board
        .drafts
        .iter()
        .find(|draft| draft.id == DraftId::new(80))
        .ok_or("missing draft 80")?;
    assert_eq!(rejected_draft.status, DraftStatus::Rejected);
    assert_eq!(rejected_draft.feedback, "Fix spacing");
    assert_eq!(rejected_draft.stored_file.as_deref(), Some("abc.html"));
    assert_eq!(rejected_draft.created_at, 350);
    assert_eq!(rejected_draft.updated_at, 360);
    assert_eq!(rejected_draft.decided_at, Some(360));
    assert_eq!(
        rejected_draft.last_touched_conversation_id,
        Some(ConversationId::new(40))
    );
    let migrated_legacy = board
        .drafts
        .iter()
        .find(|draft| draft.id == DraftId::new(81))
        .ok_or("missing migrated draft 81")?;
    assert_eq!(migrated_legacy.kind, DraftKind::Design);
    assert_eq!(migrated_legacy.title, "Arch Spec");
    assert_eq!(migrated_legacy.file_path, "arch.md");

    assert_eq!(board.evidence.len(), 1);
    assert_eq!(board.evidence[0].id, TaskEvidenceId::new(90));
    assert_eq!(board.requests.len(), 2);
    assert_eq!(board.requests[0].status, TaskRequestStatus::Open);
    assert_eq!(board.requests[1].status, TaskRequestStatus::Answered);
    assert_eq!(board.requests[1].answer, "Yes");
    assert_eq!(board.requests[1].resolved_at, Some(375));
    Ok(())
}

#[test]
fn migration_v47_migrates_legacy_board_data_cursors_and_drops_legacy_tables()
-> Result<(), Box<dyn Error>> {
    let dir = TempStoreDir::new("v47-migration")?;
    let db_path = dir.path.join(crate::DATABASE_FILENAME);
    seed_rich_v46_legacy_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);
    assert_legacy_board_objects_dropped(&store)?;

    let project_id = ProjectId::new("proj-v47");
    let board = store.load_board(&project_id)?;
    assert_v47_migrated_board_contents(&board)?;

    let pending_rejections =
        store.list_pending_draft_rejections_for_conversation(ConversationId::new(40))?;
    assert_eq!(pending_rejections.len(), 1);
    assert_eq!(pending_rejections[0].draft.id, DraftId::new(80));
    assert!(pending_rejections[0].event_seq > 0);
    assert!(pending_rejections[0].event_seq <= board.latest_cursor);

    let conv = store
        .get_conversation(ConversationId::new(40))?
        .ok_or("missing conversation 40")?;
    assert_eq!(conv.board_notifications_cursor, board.latest_cursor);
    assert!(
        store
            .list_board_events_since(&project_id, conv.board_notifications_cursor, 50)?
            .is_empty()
    );

    let empty_conv = store
        .get_conversation(ConversationId::new(41))?
        .ok_or("missing conversation 41")?;
    assert_eq!(empty_conv.board_notifications_cursor, 0);

    let next_task = store.create_task(
        &NewTask {
            project_id,
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Post-v47 task"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
    assert!(next_task.id.as_i64() > 250);
    assert_eq!(store.board_legacy_cursor_ceiling()?, 9);
    assert!(board.latest_cursor > 9);
    Ok(())
}

fn seed_v47_unread_pm_and_actors_db(db_path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let registry = build_permission_registry()?;
    let pre_v47: Vec<Migration> = migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(47))
        .collect();
    apply_migrations(&mut conn, &pre_v47, &registry)?;

    let stmts = [
        "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
         VALUES ('proj-pm', 'PM Unread', '/tmp/proj-pm', 'local', 100, 100);",
        "INSERT INTO roles (id, name, immutable, created_at, updated_at)
         VALUES (80, 'pm-role', 0, 100, 100);",
        "INSERT INTO access_links
            (id, role_id, token_hash, label, single_use, created_at)
         VALUES (81, 80, 'hash-pm-link', 'Owner Link', 0, 100);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (50, 'proj-pm', NULL, 0, 0, 110, 0, 200, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (51, 'proj-pm', NULL, 0, 0, 111, 1, 102, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (52, 'proj-pm', NULL, 0, 0, 112, 0, 105, 'manager', NULL);",
        "INSERT INTO milestones (id, project_id, title, description, created_at, updated_at)
         VALUES (1, 'proj-pm', 'M1', 'Desc', 200, 200);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (10, 'proj-pm', NULL, 1, 'Baseline Task', 'Body', 'in_progress',
                 'manual', 'feature', 81, 210, 210);",
        "INSERT INTO tasks
            (id, project_id, parent_task_id, milestone_id, title, description, status,
             track, task_type, actor_link_id, created_at, updated_at)
         VALUES (11, 'proj-pm', NULL, 1, 'Unread Task', 'Body', 'ready',
                 'manual', 'bug', NULL, 230, 230);",
        "INSERT INTO board_events
            (seq, project_id, milestone_id, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES (101, 'proj-pm', 1, 'milestone_created', 'agent', 'Planner', 'manager:50', 'Created M1', 200);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_link_id, summary, created_at)
         VALUES (102, 'proj-pm', 10, 'task_created', 'user', 'User', 81, 'Created #10', 210);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES (103, 'proj-pm', 10, 'draft_attached', 'agent', 'Designer', 'vm:des-1', 'Attached Mockup', 220);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES (104, 'proj-pm', 11, 'task_created', 'agent', 'Builder', 'vm:bld-1', 'Created #11', 230);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_link_id, summary, created_at)
         VALUES (105, 'proj-pm', 10, 'draft_decided', 'user', 'User', 81, 'Rejected Mockup', 240);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_subject, summary, created_at)
         VALUES (106, 'proj-pm', 10, 'request_created', 'agent', 'Worker', 'vm:wrk-1', 'Opened request: Use WAL?', 225);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, actor_link_id, summary, created_at)
         VALUES (107, 'proj-pm', 10, 'request_answered', 'user', 'User', 81, 'Answered request: Yes please', 250);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, milestone_id, kind, title, file_path, stored_file,
             author, status, feedback, created_at, updated_at, decided_at,
             last_touched_conversation_id, pending_rejection_event_seq)
         VALUES (20, 'proj-pm', 10, NULL, 'design', 'Mockup', 'mock.html', NULL,
                 'Designer', 'rejected', 'Adjust padding', 220, 240, 240, 51, 105);",
        "INSERT INTO task_requests
            (id, task_id, question, status, answer, author_kind, author_label,
             created_at, updated_at, resolved_at)
         VALUES (30, 10, 'Use WAL?', 'answered', 'Yes please', 'agent', 'Worker',
                 225, 250, 250);",
        "UPDATE sqlite_sequence SET seq = 200 WHERE name = 'board_events';",
    ];
    for sql in stmts {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_v47_preserves_unread_pm_events_real_actors_and_sequence_floor()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::board_event::BoardEventKind;

    let dir = TempStoreDir::new("v47-unread-and-actors")?;
    seed_v47_unread_pm_and_actors_db(&dir.path.join(crate::DATABASE_FILENAME))?;

    let store = SqliteStore::open(&dir.path)?;
    let proj = ProjectId::new("proj-pm");
    assert_eq!(store.board_legacy_cursor_ceiling()?, 200);

    let all_entries = store.read_all_entries(&proj)?;
    assert!(!all_entries.is_empty());
    assert!(all_entries.iter().all(|entry| entry.row_id.as_i64() > 200));

    let all_events = store.list_board_events_since(&proj, 0, 100)?;
    let ms_created = all_events
        .iter()
        .find(|ev| ev.kind == BoardEventKind::MilestoneCreated)
        .ok_or("missing milestone created event")?;
    assert_eq!(ms_created.actor_kind, AuthorKind::Agent);
    assert_eq!(ms_created.actor_label, "Planner");
    assert_eq!(ms_created.actor_subject.as_deref(), Some("manager:50"));

    let req_created = all_events
        .iter()
        .find(|ev| ev.kind == BoardEventKind::RequestCreated)
        .ok_or("missing request created event")?;
    assert_eq!(req_created.actor_kind, AuthorKind::Agent);
    assert_eq!(req_created.actor_label, "Worker");
    assert_eq!(req_created.actor_subject.as_deref(), Some("vm:wrk-1"));

    let req_answered = all_events
        .iter()
        .find(|ev| ev.kind == BoardEventKind::RequestAnswered)
        .ok_or("missing request answered event")?;
    assert_eq!(req_answered.actor_kind, AuthorKind::User);
    assert_eq!(req_answered.actor_label, "User");
    assert_eq!(req_answered.actor_link_id, Some(AccessLinkId::new(81)?));

    let draft_attached = all_events
        .iter()
        .find(|ev| ev.kind == BoardEventKind::DraftAttached)
        .ok_or("missing draft attached event")?;
    assert_eq!(draft_attached.actor_kind, AuthorKind::Agent);
    assert_eq!(draft_attached.actor_label, "Designer");

    let draft_decided = all_events
        .iter()
        .find(|ev| ev.kind == BoardEventKind::DraftDecided)
        .ok_or("missing draft decided event")?;
    assert_eq!(draft_decided.actor_kind, AuthorKind::User);
    assert_eq!(draft_decided.actor_link_id, Some(AccessLinkId::new(81)?));

    let caught_up = store
        .get_conversation(ConversationId::new(50))?
        .ok_or("missing conv 50")?;
    assert_eq!(
        caught_up.board_notifications_cursor,
        store.latest_board_event_cursor(&proj)?
    );
    assert!(
        store
            .list_board_events_since(&proj, caught_up.board_notifications_cursor, 50)?
            .is_empty()
    );

    let behind_early = store
        .get_conversation(ConversationId::new(51))?
        .ok_or("missing conv 51")?;
    assert!(behind_early.board_notifications_cursor > 200);
    let unread_early =
        store.list_board_events_since(&proj, behind_early.board_notifications_cursor, 50)?;
    let unread_early_kinds: Vec<BoardEventKind> = unread_early.iter().map(|ev| ev.kind).collect();
    assert_eq!(
        unread_early_kinds,
        vec![
            BoardEventKind::DraftAttached,
            BoardEventKind::TaskCreated,
            BoardEventKind::DraftDecided,
            BoardEventKind::RequestCreated,
            BoardEventKind::RequestAnswered,
        ]
    );
    assert_eq!(unread_early[1].task_id, Some(TaskId::new(11)));
    assert_eq!(unread_early[1].actor_label, "Builder");

    let behind_mid = store
        .get_conversation(ConversationId::new(52))?
        .ok_or("missing conv 52")?;
    let unread_mid =
        store.list_board_events_since(&proj, behind_mid.board_notifications_cursor, 50)?;
    let unread_mid_kinds: Vec<BoardEventKind> = unread_mid.iter().map(|ev| ev.kind).collect();
    assert_eq!(
        unread_mid_kinds,
        vec![
            BoardEventKind::RequestCreated,
            BoardEventKind::RequestAnswered,
        ]
    );
    Ok(())
}

fn assert_invalid_attachment_storage_names_rejected(store: &SqliteStore) {
    for bad_storage_name in ["", "a/b.png", "a\\b.png", ".", ".."] {
        let bad_name = bad_storage_name.to_owned();
        let res = store.transact(move |tx| {
            let entry_row_id: i64 = tx
                .query_row("SELECT MAX(row_id) FROM board_entries;", [], |row| {
                    row.get(0)
                })
                .map_err(|source| StoreError::Query {
                    operation: "read entry_row_id",
                    source,
                })?;
            assert_eq!(
                tx.execute(
                    "INSERT INTO board_entry_facts
                        (entry_row_id, fact_index, fact_kind, entity_kind, entity_id)
                     VALUES (?1, 90, 'comment_block', 'task_comment', 1);",
                    params![entry_row_id],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert fact spine",
                    source,
                })?,
                1
            );
            assert_eq!(
                tx.execute(
                    "INSERT INTO board_fact_comment_block
                        (entry_row_id, fact_index, comment_id, position, kind)
                     VALUES (?1, 90, 1, 9, 'attachment');",
                    params![entry_row_id],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert comment block",
                    source,
                })?,
                1
            );
            tx.execute(
                "INSERT INTO board_fact_comment_block_attachment
                    (entry_row_id, fact_index, attachment_id, storage_name, display_name, media_type, size_bytes)
                 VALUES (?1, 90, 'att-bad-name', ?2, 'x.png', 'image/png', 10);",
                params![entry_row_id, bad_name],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert bad storage_name",
                source,
            })
        });
        assert!(matches!(
            res,
            Err(StoreError::Query {
                source: rusqlite::Error::SqliteFailure(err, _),
                ..
            }) if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        ));
    }
}

fn assert_invalid_draft_stored_files_rejected(store: &SqliteStore) {
    let overlong = format!("{}.html", "a".repeat(125));
    let bad_stored_files = [
        "",
        "   ",
        "dir/file.html",
        "dir\\file.html",
        "..",
        &overlong,
    ];
    for bad_file in bad_stored_files {
        let bad_value = bad_file.to_owned();
        let res = store.transact(move |tx| {
            let entry_row_id: i64 = tx
                .query_row("SELECT MAX(row_id) FROM board_entries;", [], |row| {
                    row.get(0)
                })
                .map_err(|source| StoreError::Query {
                    operation: "read entry_row_id",
                    source,
                })?;
            assert_eq!(
                tx.execute(
                    "INSERT INTO board_entry_facts
                        (entry_row_id, fact_index, fact_kind, entity_kind, entity_id)
                     VALUES (?1, 91, 'draft_stored_file', 'draft', 1);",
                    params![entry_row_id],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert draft_stored_file spine",
                    source,
                })?,
                1
            );
            tx.execute(
                "INSERT INTO board_fact_draft_stored_file
                    (entry_row_id, fact_index, draft_id, stored_file)
                 VALUES (?1, 91, 1, ?2);",
                params![entry_row_id, bad_value],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert bad draft_stored_file",
                source,
            })
        });
        assert!(matches!(
            res,
            Err(StoreError::Query {
                source: rusqlite::Error::SqliteFailure(err, _),
                ..
            }) if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        ));
    }
}

#[test]
fn board_fact_attachment_and_draft_stored_file_constraints_enforced() -> Result<(), Box<dyn Error>>
{
    use beamshift_core::board_comment::NewTaskComment;

    let dir = TempStoreDir::new("fact-constraints")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj = create_test_project(&store, "proj-guards")?;
    let task = store.create_task(
        &NewTask {
            project_id: proj,
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Guard target"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;

    let first_comment = store.create_task_comment(
        task.id,
        &NewTaskComment::from_parts(
            None,
            BoardAuthor::user(),
            None,
            vec![(
                CommentAttachmentId::new("att-unique-1"),
                StoredAttachment {
                    storage_name: String::from("valid.png"),
                    display_name: String::from("valid.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 128,
                },
            )],
        )?,
        None,
    )?;
    assert!(first_comment.id.as_i64() > 0);

    let duplicate_att = store.create_task_comment(
        task.id,
        &NewTaskComment::from_parts(
            None,
            BoardAuthor::user(),
            None,
            vec![(
                CommentAttachmentId::new("att-unique-1"),
                StoredAttachment {
                    storage_name: String::from("other.png"),
                    display_name: String::from("other.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 64,
                },
            )],
        )?,
        None,
    );
    assert!(matches!(
        duplicate_att,
        Err(StoreError::Query {
            source: rusqlite::Error::SqliteFailure(err, _),
            ..
        }) if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    ));

    assert_invalid_attachment_storage_names_rejected(&store);
    assert_invalid_draft_stored_files_rejected(&store);
    Ok(())
}

#[test]
fn bookkeeping_entries_use_non_user_automated_actor() -> Result<(), Box<dyn Error>> {
    use beamshift_core::board_draft::{DraftDecision, NewBoardDraft, PendingDraftRejectionRef};
    use beamshift_core::ledger::{
        BlockPayload, BoardNotificationAppendOutcome, BoardNotificationCursorUpdate, NewBlock,
    };

    let dir = TempStoreDir::new("bookkeeping-actor")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_test_project(&store, "proj-book-a")?;
    let proj_b = create_test_project(&store, "proj-book-b")?;

    let conv_a = store.create_conversation(&proj_a)?;
    let conv_b = store.create_conversation(&proj_a)?;
    let task = store.create_task(
        &NewTask {
            project_id: proj_a.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Draft task"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;

    let draft_1 = store.create_board_draft(
        DraftTarget::Task(task.id),
        &NewBoardDraft::new(DraftKind::Design, "D1", "d1.html", "PM")?
            .with_touched_conversation(conv_a.id),
        &BoardEventActor::agent("PM"),
    )?;
    drop(store.decide_board_draft(
        draft_1.id,
        &DraftDecision::Reject {
            feedback: String::from("Redo"),
        },
    )?);
    let pending = store.list_pending_draft_rejections_for_conversation(conv_a.id)?;
    assert_eq!(pending.len(), 1);
    let append_outcome = store.try_append_board_notification(
        conv_a.id,
        BoardNotificationCursorUpdate::Unchanged,
        &[PendingDraftRejectionRef {
            draft_id: pending[0].draft.id,
            event_seq: pending[0].event_seq,
        }],
        &NewBlock::visible(BlockPayload::BoardNotification {
            from_cursor: 0,
            to_cursor: pending[0].event_seq,
            event_count: 1,
            markdown: String::from("Rejected"),
            delivered_at: 1_000,
        }),
        false,
    )?;
    assert!(matches!(
        append_outcome,
        BoardNotificationAppendOutcome::Appended(_)
    ));

    let entries_after_delivery = store.read_all_entries(&proj_a)?;
    let delivery_clear = entries_after_delivery
        .last()
        .ok_or("missing delivery bookkeeping entry")?;
    assert_eq!(delivery_clear.actor.kind, AuthorKind::Agent);
    assert_eq!(delivery_clear.actor.label, "Beamshift");

    let _draft_2 = store.create_board_draft(
        DraftTarget::Task(task.id),
        &NewBoardDraft::new(DraftKind::Design, "D2", "d2.html", "PM")?
            .with_touched_conversation(conv_b.id),
        &BoardEventActor::agent("PM"),
    )?;
    let _moved = store.move_conversation(&proj_a, conv_b.id, &proj_b)?;
    let entries_after_move = store.read_all_entries(&proj_a)?;
    let move_clear = entries_after_move
        .last()
        .ok_or("missing move bookkeeping entry")?;
    assert_eq!(move_clear.actor.kind, AuthorKind::Agent);
    assert_eq!(move_clear.actor.label, "Beamshift");

    assert!(store.delete_conversation(&proj_a, conv_a.id)?);
    let entries_after_delete = store.read_all_entries(&proj_a)?;
    let delete_clear = entries_after_delete
        .last()
        .ok_or("missing delete bookkeeping entry")?;
    assert_eq!(delete_clear.actor.kind, AuthorKind::Agent);
    assert_eq!(delete_clear.actor.label, "Beamshift");
    Ok(())
}

fn assert_cache_external_writes_and_events(
    store: &SqliteStore,
    cache: &super::BoardFoldCache,
    conn_1: &mut Connection,
    conn_2: &mut Connection,
    proj_a: &ProjectId,
    proj_b: &ProjectId,
    initial_alpha: &std::sync::Arc<BoardFold>,
) -> Result<(), Box<dyn Error>> {
    use std::sync::Arc;

    use beamshift_core::board_event::BoardEventKind;

    use super::write::append_entry_in_tx;

    {
        let tx2 = conn_2.transaction()?;
        let t_ext = TaskId::new(4);
        let ext_entry = NewBoardEntry::new(
            proj_a.clone(),
            BoardEventActor::agent("Ext"),
            130,
            task_creation_facts(t_ext, "External", None, None, Some(TaskStatus::InProgress)),
        )?;
        drop(append_entry_in_tx(&tx2, &ext_entry, None)?);
        tx2.commit()?;
    }
    {
        let tx = conn_1.transaction()?;
        let alpha_after_ext = cache.sync_fold_in_tx(&tx, proj_a)?;
        assert_eq!(alpha_after_ext.visible_tasks().len(), 2);
        assert!(!Arc::ptr_eq(initial_alpha, &alpha_after_ext));

        let all_events = cache.list_events_since_in_tx(&tx, proj_a, 0, 10)?;
        assert_eq!(all_events.len(), 2);
        assert_eq!(all_events[0].kind, BoardEventKind::TaskCreated);
        assert_eq!(all_events[1].actor_label, "Ext");
        let page_1 = cache.list_events_since_in_tx(&tx, proj_a, 0, 1)?;
        assert_eq!(page_1, vec![all_events[0].clone()]);
        let page_2 = cache.list_events_since_in_tx(&tx, proj_a, page_1[0].seq, 10)?;
        assert_eq!(page_2, vec![all_events[1].clone()]);
        let empty = cache.list_events_since_in_tx(&tx, proj_a, all_events[1].seq, 10)?;
        assert!(empty.is_empty());

        let entries = store.read_all_entries(proj_a)?;
        let derived = derive_board_events_since(proj_a.clone(), &entries, BoardRowId::ZERO, 10)?;
        assert_eq!(all_events, derived);
    }

    {
        let tx2 = conn_2.transaction()?;
        assert_eq!(
            tx2.execute(
                "DELETE FROM projects WHERE id = ?1;",
                params![proj_b.as_str()]
            )?,
            1
        );
        tx2.commit()?;
    }
    {
        let tx = conn_1.transaction()?;
        let beta_deleted = cache.sync_fold_in_tx(&tx, proj_b)?;
        assert!(beta_deleted.visible_tasks().is_empty());
        assert_eq!(beta_deleted.latest_row_id(), BoardRowId::ZERO);
    }
    Ok(())
}

fn assert_cache_rollback_and_race(
    cache: &super::BoardFoldCache,
    conn_1: &mut Connection,
    proj_a: &ProjectId,
    proj_b: &ProjectId,
    initial_beta: &std::sync::Arc<BoardFold>,
) -> Result<(), Box<dyn Error>> {
    use std::sync::Arc;

    use super::write::append_entry_in_tx;

    {
        let tx = conn_1.transaction()?;
        let rollback_entry = NewBoardEntry::new(
            proj_a.clone(),
            BoardEventActor::user(),
            110,
            task_creation_facts(
                TaskId::new(99),
                "Rolled Back",
                None,
                None,
                Some(TaskStatus::Recorded),
            ),
        )?;
        drop(append_entry_in_tx(&tx, &rollback_entry, None)?);
        tx.rollback()?;
    }
    {
        let tx = conn_1.transaction()?;
        let alpha_after_rollback = cache.sync_fold_in_tx(&tx, proj_a)?;
        assert_eq!(alpha_after_rollback.visible_tasks().len(), 1);
        assert!(alpha_after_rollback.visible_task(TaskId::new(99)).is_none());
    }

    {
        let tx = conn_1.transaction()?;
        let mut stale_working = cache.checkout_mutable_in_tx(&tx, proj_a)?;
        let t_race = TaskId::new(3);
        let race_entry = NewBoardEntry::new(
            proj_a.clone(),
            BoardEventActor::user(),
            120,
            task_creation_facts(t_race, "Race Task", None, None, Some(TaskStatus::Ready)),
        )?;
        if let BoardLedgerAppendResult::Appended(committed) =
            append_entry_in_tx(&tx, &race_entry, Some(stale_working.fold().latest_row_id()))?
        {
            stale_working.apply_entry(&committed)?;
        }
        tx.rollback()?;
        cache.invalidate_project(proj_a);
        cache.record_committed(proj_a, stale_working);

        let tx_verify = conn_1.transaction()?;
        let alpha_after_race = cache.sync_fold_in_tx(&tx_verify, proj_a)?;
        assert_eq!(alpha_after_race.visible_tasks().len(), 1);
        assert!(alpha_after_race.visible_task(t_race).is_none());
        let beta_after_race = cache.sync_fold_in_tx(&tx_verify, proj_b)?;
        assert!(Arc::ptr_eq(initial_beta, &beta_after_race));
    }
    Ok(())
}

#[test]
fn board_fold_cache_handles_external_writes_rollbacks_races_multi_project_and_events()
-> Result<(), Box<dyn Error>> {
    use std::sync::Arc;

    use super::BoardFoldCache;
    use super::write::append_entry_in_tx;

    let dir = TempStoreDir::new("fold-cache-direct")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_test_project(&store, "proj-cache-a")?;
    let proj_b = create_test_project(&store, "proj-cache-b")?;

    let mut conn_1 = Connection::open(store.path())?;
    configure_connection(&conn_1)?;
    let mut conn_2 = Connection::open(store.path())?;
    configure_connection(&conn_2)?;

    let cache = BoardFoldCache::new();

    {
        let tx = conn_1.transaction()?;
        let entry = NewBoardEntry::new(
            proj_a.clone(),
            BoardEventActor::user(),
            100,
            task_creation_facts(TaskId::new(1), "Alpha", None, None, Some(TaskStatus::Ready)),
        )?;
        drop(append_entry_in_tx(&tx, &entry, None)?);
        let entry_b = NewBoardEntry::new(
            proj_b.clone(),
            BoardEventActor::user(),
            105,
            task_creation_facts(
                TaskId::new(2),
                "Beta",
                None,
                None,
                Some(TaskStatus::InProgress),
            ),
        )?;
        drop(append_entry_in_tx(&tx, &entry_b, None)?);
        tx.commit()?;
    }

    let (initial_alpha, initial_beta) = {
        let tx = conn_1.transaction()?;
        let alpha_fold = cache.sync_fold_in_tx(&tx, &proj_a)?;
        let alpha_hit = cache.sync_fold_in_tx(&tx, &proj_a)?;
        assert!(Arc::ptr_eq(&alpha_fold, &alpha_hit));
        let beta_fold = cache.sync_fold_in_tx(&tx, &proj_b)?;
        let beta_hit = cache.sync_fold_in_tx(&tx, &proj_b)?;
        assert!(Arc::ptr_eq(&beta_fold, &beta_hit));
        (alpha_fold, beta_fold)
    };
    assert_eq!(initial_alpha.visible_tasks()[0].title, "Alpha");
    assert_eq!(initial_beta.visible_tasks()[0].title, "Beta");

    assert_cache_rollback_and_race(&cache, &mut conn_1, &proj_a, &proj_b, &initial_beta)?;
    assert_cache_external_writes_and_events(
        &store,
        &cache,
        &mut conn_1,
        &mut conn_2,
        &proj_a,
        &proj_b,
        &initial_alpha,
    )
}

fn seed_v64_legacy_task_db(db_path: &std::path::Path) -> Result<(), Box<dyn Error>> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v65: Vec<_> = migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(65))
        .collect();
    apply_migrations(&mut conn, &pre_v65, &build_permission_registry()?)?;
    conn.execute_batch(
        "INSERT INTO projects (id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at)
         VALUES ('proj-v65', 'V65 Project', '/tmp/proj-v65', 'local', NULL, 0, 100, 100);
         INSERT INTO board_entries (row_id, project_id, actor_kind, actor_label, actor_subject, actor_link_id, created_at)
         VALUES (1, 'proj-v65', 'user', 'User', NULL, NULL, 100);
         INSERT INTO board_entry_facts (entry_row_id, fact_index, fact_kind, entity_kind, entity_id)
         VALUES
           (1, 0, 'task_title', 'task', 1),
           (1, 1, 'task_stored_status', 'task', 1);
         INSERT INTO board_fact_task_title (entry_row_id, fact_index, task_id, title)
         VALUES (1, 0, 1, 'Pre-v65 legacy task');
         INSERT INTO board_fact_task_stored_status (entry_row_id, fact_index, task_id, status)
         VALUES (1, 1, 1, 'ready');
         INSERT INTO board_entity_sequences (entity_kind, last_id)
         VALUES ('task', 1)
         ON CONFLICT(entity_kind) DO UPDATE SET last_id = excluded.last_id;",
    )?;
    Ok(())
}

fn new_recorded_task(project_id: &ProjectId, title: &str) -> NewTask {
    NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: title.to_owned(),
        description: String::new(),
        status: Some(TaskStatus::Recorded),
        track: None,
        task_type: None,
    }
}

fn assert_v65_subagent_and_coding_creators(
    store: &SqliteStore,
    project_id: &ProjectId,
    pm_conv_id: ConversationId,
    coding_conv_id: ConversationId,
) -> Result<TaskId, Box<dyn Error>> {
    use beamshift_core::HarnessId;
    use beamshift_core::board::{TaskCreator, TaskCreatorConversation};
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::subagent::{NewSubagentRun, SubagentStore};

    let subagent = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: pm_conv_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: String::from("planner"),
        task_prompt: String::from("Plan tasks"),
        workspace_subdir: String::from("."),
        harness: HarnessId::parse("codex")?,
        model: String::from("gpt-5"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let subagent_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("planner"),
        subject: Some(McpSubject::Subagent(subagent.id).to_string()),
        link_id: None,
    };
    let subagent_task = store.create_task_as(
        &new_recorded_task(project_id, "Created by subagent"),
        &subagent_actor,
    )?;
    assert_eq!(
        subagent_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("planner")),
            conversation: Some(TaskCreatorConversation::manager(pm_conv_id)),
        })
    );

    let coding_actor = BoardEventActor {
        kind: AuthorKind::Agent,
        label: String::from("Coding Session"),
        subject: Some(McpSubject::CodingConversation(coding_conv_id).to_string()),
        link_id: None,
    };
    let coding_task = store.create_task_as(
        &new_recorded_task(project_id, "Created by coding chat"),
        &coding_actor,
    )?;
    assert_eq!(
        coding_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Coding Session")),
            conversation: Some(TaskCreatorConversation::coding(coding_conv_id)),
        })
    );
    Ok(subagent_task.id)
}

#[test]
fn migration_v65_upgrades_from_v64_preserves_legacy_tasks_and_records_task_creators()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::board::{TaskCreator, TaskCreatorConversation};
    use beamshift_core::ledger::{
        ConversationKind, TitleSource, TitleWriteGuard, TitleWriteOutcome,
    };
    use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};

    let dir = TempStoreDir::new("migration-v65-task-creator")?;
    seed_v64_legacy_task_db(&dir.path.join("state.db"))?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let project_id = ProjectId::new("proj-v65");
    let legacy = store
        .get_task(TaskId::new(1))?
        .ok_or("legacy pre-v65 task missing after migration")?;
    assert_eq!(legacy.title, "Pre-v65 legacy task");
    assert_eq!(legacy.created_by, None);

    let pm_conv = store.create_conversation(&project_id)?;
    assert!(matches!(
        store.append_title_block(
            pm_conv.id,
            Some(&project_id),
            "Roadmap planning",
            TitleSource::Manual,
            None,
            TitleWriteGuard::Unconditional,
        )?,
        TitleWriteOutcome::Written(_)
    ));
    let coding_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Coding, None)?;

    let pm_guard = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(pm_conv.id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    )
    .task_write_guard(false);
    let pm_task = store.create_task(
        &new_recorded_task(&project_id, "Created by PM"),
        Some(&pm_guard),
    )?;
    assert_eq!(
        pm_task.created_by,
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("Project Manager")),
            conversation: Some(TaskCreatorConversation::manager(pm_conv.id)),
        })
    );

    let subagent_task_id =
        assert_v65_subagent_and_coding_creators(&store, &project_id, pm_conv.id, coding_conv.id)?;

    let titles = store.resolve_project_conversation_titles(
        &project_id,
        &[
            (pm_conv.id, ConversationKind::Manager),
            (coding_conv.id, ConversationKind::Coding),
            (ConversationId::new(999_999), ConversationKind::Manager),
        ],
    )?;
    assert_eq!(
        titles.get(&pm_conv.id),
        Some(&Some(String::from("Roadmap planning")))
    );
    assert_eq!(titles.get(&coding_conv.id), Some(&None));
    assert!(!titles.contains_key(&ConversationId::new(999_999)));

    let reopened = SqliteStore::open(&dir.path)?;
    assert_eq!(
        reopened.get_task(pm_task.id)?.and_then(|t| t.created_by),
        pm_task.created_by
    );
    assert_eq!(
        reopened
            .get_task(subagent_task_id)?
            .and_then(|t| t.created_by),
        Some(TaskCreator {
            author: BoardAuthor::from_stored(AuthorKind::Agent, String::from("planner")),
            conversation: Some(TaskCreatorConversation::manager(pm_conv.id)),
        })
    );
    Ok(())
}
