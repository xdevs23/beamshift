// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    AttachmentBlockDto, CommentBlockRecord, CreateTaskCommentRequest, TaskCommentRecord,
    is_safe_inline_image,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::board::{BoardAuthor, BoardStore, TaskId};
use beamshift_core::board_comment::{
    CommentBlock, MAX_COMMENT_BODY_CHARS, NewTaskComment, TaskComment, TaskCommentId,
    TaskCommentRejection,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::server_draft::{
    ClearServerDraftOutcome, DraftKey, DraftScopeKind, ServerDraftStore,
};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::{error, warn};

use crate::auth::AuthenticatedSession;
use crate::board_api::{BoardApiError, author_kind_to_wire, require_board_entity_project};
use crate::board_attachments::{
    BoardAttachmentMaterializeError, BoardAttachmentResolveError, BoardAttachmentStore,
};
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_comment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskCommentRequest>,
) -> Result<(StatusCode, Json<TaskCommentRecord>), BoardApiError> {
    let task_id = TaskId::new(task_id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(task_id),
        || {
            BoardApiError::not_found(
                "task_not_found",
                format!("Task #{} not found.", task_id.as_i64()),
            )
        },
    )
    .await?;
    let actor_link_id = Some(session.session.link_id);
    let parent_comment_id = payload.parent_comment_id;
    let draft_revision = payload.draft_revision;
    if draft_revision.is_some_and(|rev| rev < 0) {
        return Err(BoardApiError::bad_request(
            "invalid_draft_revision",
            "Draft revision must be non-negative.",
        ));
    }
    let store = Arc::clone(&context.store);
    let board_attachments = Arc::clone(&context.board_attachments);
    let pid_for_draft = project_id.clone();
    let (created, cleared_draft) = task::spawn_blocking(move || {
        let created = commit_create_task_comment(
            &store,
            &board_attachments,
            task_id,
            payload,
            actor_link_id,
        )?;
        let target_id = match parent_comment_id {
            Some(parent_id) => format!("task:{}:reply:{parent_id}", task_id.as_i64()),
            None => format!("task:{}", task_id.as_i64()),
        };
        let key = DraftKey::new(
            pid_for_draft.clone(),
            DraftScopeKind::BoardComment,
            target_id,
        );
        let cleared_draft = match store.clear_draft(&key, draft_revision, actor_link_id) {
            Ok(ClearServerDraftOutcome::Cleared(_)) => true,
            Ok(ClearServerDraftOutcome::AlreadyEmpty(_) | ClearServerDraftOutcome::Conflict(_)) => {
                false
            }
            Err(err) => {
                warn!(
                    %err,
                    project_id = pid_for_draft.as_str(),
                    task_id = task_id.as_i64(),
                    "failed to clear board comment draft after posting comment"
                );
                false
            }
        };
        Ok::<_, BoardApiError>((created, cleared_draft))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    if cleared_draft {
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::BoardDrafts,
            project_id,
        ));
    }

    Ok((StatusCode::CREATED, Json(task_comment_to_record(created))))
}

fn commit_create_task_comment(
    store: &SqliteStore,
    board_attachments: &BoardAttachmentStore,
    task_id: TaskId,
    payload: CreateTaskCommentRequest,
    actor_link_id: Option<AccessLinkId>,
) -> Result<TaskComment, BoardApiError> {
    let body_text = payload
        .body
        .as_deref()
        .filter(|text| !text.trim().is_empty());
    if let Some(text) = body_text
        && text.chars().count() > MAX_COMMENT_BODY_CHARS
    {
        return Err(rejected_comment(TaskCommentRejection::BodyTooLong));
    }
    if body_text.is_none() && payload.attachment_ids.is_empty() {
        return Err(rejected_comment(TaskCommentRejection::BodyBlank));
    }

    let Some(task) = store
        .get_task(task_id)
        .map_err(|err| BoardApiError::from_store(&err))?
    else {
        return Err(BoardApiError::not_found(
            "task_not_found",
            format!("Task #{} not found.", task_id.as_i64()),
        ));
    };

    let claimed = board_attachments
        .claim_batch(&task.project_id, &payload.attachment_ids)
        .map_err(from_attachment_resolve)?;
    let materialized = claimed
        .materialize()
        .map_err(|err| from_attachment_materialize(&err))?;

    let input = NewTaskComment::from_parts(
        payload.parent_comment_id.map(TaskCommentId::new),
        BoardAuthor::user(),
        payload.body,
        materialized.attachments(),
    )
    .map_err(rejected_comment)?
    .with_actor_link(actor_link_id);

    match store.create_task_comment(task_id, &input, None) {
        Ok(created) => {
            materialized.commit();
            Ok(created)
        }
        Err(err) => {
            materialized.rollback();
            Err(BoardApiError::from_store(&err))
        }
    }
}

pub async fn delete_task_comment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let comment_id = TaskCommentId::new(id);
    let owner_project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_comment_project_id(comment_id),
        || BoardApiError::not_found("comment_not_found", "Comment not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let pid_for_delete = owner_project_id.clone();
    let (deleted, deleted_drafts) = task::spawn_blocking(move || {
        let reply_targets =
            collect_comment_subtree_draft_targets(&store, &pid_for_delete, comment_id);
        let deleted = store
            .delete_task_comment_as(comment_id, &actor)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let deleted_drafts = if deleted && !reply_targets.is_empty() {
            match store.delete_drafts_matching(
                Some(&pid_for_delete),
                DraftScopeKind::BoardComment,
                &reply_targets,
                &[],
            ) {
                Ok(count) => count > 0,
                Err(err) => {
                    warn!(
                        %err,
                        project_id = pid_for_delete.as_str(),
                        comment_id = comment_id.as_i64(),
                        "failed to clean up board comment drafts after deleting comment"
                    );
                    false
                }
            }
        } else {
            false
        };
        Ok::<_, BoardApiError>((deleted, deleted_drafts))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    if !deleted {
        return Err(BoardApiError::not_found(
            "comment_not_found",
            "Comment not found.",
        ));
    }

    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        owner_project_id.clone(),
    ));
    if deleted_drafts {
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::BoardDrafts,
            owner_project_id,
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn collect_comment_subtree_draft_targets(
    store: &SqliteStore,
    project_id: &beamshift_core::project::ProjectId,
    root_comment_id: TaskCommentId,
) -> Vec<String> {
    let Ok(board) = store.load_board(project_id) else {
        return Vec::new();
    };
    let mut targets = Vec::new();
    let mut stack = vec![root_comment_id];
    let mut visited = std::collections::HashSet::from([root_comment_id]);
    while let Some(current_id) = stack.pop() {
        if let Some(comment) = board.comments.iter().find(|item| item.id == current_id) {
            targets.push(format!(
                "task:{}:reply:{}",
                comment.task_id.as_i64(),
                comment.id.as_i64()
            ));
        }
        for child in &board.comments {
            if child.parent_comment_id == Some(current_id) && visited.insert(child.id) {
                stack.push(child.id);
            }
        }
    }
    targets
}

pub(crate) fn task_comment_to_record(comment: TaskComment) -> TaskCommentRecord {
    let blocks = comment
        .blocks
        .into_iter()
        .map(|block| match block {
            CommentBlock::Text { content } => CommentBlockRecord::Text { content },
            CommentBlock::Attachment {
                attachment_id,
                attachment,
            } => {
                let is_image = is_safe_inline_image(&attachment.media_type);
                CommentBlockRecord::Attachment {
                    id: attachment_id.into_inner(),
                    attachment: AttachmentBlockDto {
                        storage_name: attachment.storage_name,
                        display_name: attachment.display_name,
                        media_type: attachment.media_type,
                        size_bytes: attachment.size_bytes,
                        is_image,
                    },
                }
            }
        })
        .collect();
    TaskCommentRecord {
        id: comment.id.as_i64(),
        task_id: comment.task_id.as_i64(),
        parent_comment_id: comment.parent_comment_id.map(TaskCommentId::as_i64),
        author_kind: author_kind_to_wire(comment.author.kind()),
        author_label: comment.author.label().to_owned(),
        actor_link_id: comment.actor_link_id.map(AccessLinkId::as_i64),
        actor_link_label: comment.actor_link_label,
        blocks,
        created_at: comment.created_at,
        updated_at: comment.updated_at,
    }
}

fn rejected_comment(rejection: TaskCommentRejection) -> BoardApiError {
    let code = match rejection {
        TaskCommentRejection::BodyBlank => "empty_comment_body",
        TaskCommentRejection::BodyTooLong => "comment_body_too_long",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}

fn from_attachment_resolve(err: BoardAttachmentResolveError) -> BoardApiError {
    match err {
        BoardAttachmentResolveError::InvalidProjectId
        | BoardAttachmentResolveError::InvalidAttachmentId { .. }
        | BoardAttachmentResolveError::DuplicateAttachmentId { .. } => {
            BoardApiError::bad_request("invalid_attachment_id", err.to_string())
        }
        BoardAttachmentResolveError::AttachmentNotFound { .. } => {
            BoardApiError::bad_request("attachment_not_found", err.to_string())
        }
        other => {
            error!(%other, "failed to resolve board comment attachment");
            BoardApiError::internal("Failed to resolve uploaded attachment.")
        }
    }
}

fn from_attachment_materialize(err: &BoardAttachmentMaterializeError) -> BoardApiError {
    error!(%err, "failed to materialize board comment attachment");
    BoardApiError::internal("Failed to store uploaded attachment.")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use axum::body::Body;
    use beamshift_contracts::CreateTaskCommentRequest;
    use beamshift_core::board::{BoardStore, NewTask, TaskStatus, TaskTrack};
    use beamshift_core::board_comment::CommentBlock;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::board_attachments::{BoardAttachmentStore, open_project_attachments_dir_under};

    use super::commit_create_task_comment;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-board-comments-api-{label}-{}",
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    struct CleanupFixture {
        temp: TempDirGuard,
        store: SqliteStore,
        board_attachments: BoardAttachmentStore,
        project_id: ProjectId,
        parent_task: beamshift_core::board::TaskId,
        sub_task: beamshift_core::board::TaskId,
        second_task: beamshift_core::board::TaskId,
    }

    impl CleanupFixture {
        fn open() -> Result<Self, String> {
            let temp = TempDirGuard::new("disk-cleanup").map_err(|err| err.to_string())?;
            let store = SqliteStore::open(&temp.path).map_err(|err| err.to_string())?;
            let board_attachments = BoardAttachmentStore::open_under_data_dir(&temp.path)
                .map_err(|err| err.to_string())?;
            let project_id = ProjectId::new(Uuid::new_v4().to_string());
            drop(
                store
                    .create_project(&NewProject {
                        id: project_id.clone(),
                        name: String::from("Cleanup"),
                        root_path: temp.path.join("repo").to_string_lossy().into_owned(),
                        source_kind: ProjectSourceKind::Local,
                        remote_url: None,
                    })
                    .map_err(|err| err.to_string())?,
            );
            let parent_task = store
                .create_task(
                    &NewTask {
                        project_id: project_id.clone(),
                        parent_task_id: None,
                        milestone_id: None,
                        title: String::from("Parent"),
                        description: String::new(),
                        status: Some(TaskStatus::InProgress),
                        track: Some(TaskTrack::Manual),
                        task_type: None,
                    },
                    None,
                )
                .map_err(|err| err.to_string())?
                .id;
            let sub_task = store
                .create_task(
                    &NewTask {
                        project_id: project_id.clone(),
                        parent_task_id: Some(parent_task),
                        milestone_id: None,
                        title: String::from("Subtask"),
                        description: String::new(),
                        status: None,
                        track: None,
                        task_type: None,
                    },
                    None,
                )
                .map_err(|err| err.to_string())?
                .id;
            let second_task = store
                .create_task(
                    &NewTask {
                        project_id: project_id.clone(),
                        parent_task_id: None,
                        milestone_id: None,
                        title: String::from("Second"),
                        description: String::new(),
                        status: Some(TaskStatus::Ready),
                        track: Some(TaskTrack::Manual),
                        task_type: None,
                    },
                    None,
                )
                .map_err(|err| err.to_string())?
                .id;
            Ok(Self {
                temp,
                store,
                board_attachments,
                project_id,
                parent_task,
                sub_task,
                second_task,
            })
        }

        async fn post_attachment_comment(
            &self,
            task_id: beamshift_core::board::TaskId,
            parent_comment_id: Option<i64>,
            name: &str,
            bytes: &[u8],
        ) -> Result<(beamshift_core::board_comment::TaskCommentId, PathBuf), String> {
            let file_name = AttachmentFileName::sanitized_from_client_name(name);
            let staged = self
                .board_attachments
                .store(&self.project_id, &file_name, Body::from(bytes.to_vec()))
                .await
                .map_err(|err| err.to_string())?;
            let comment = commit_create_task_comment(
                &self.store,
                &self.board_attachments,
                task_id,
                CreateTaskCommentRequest {
                    parent_comment_id,
                    body: None,
                    attachment_ids: vec![staged.id],
                    draft_revision: None,
                },
                None,
            )
            .map_err(|_| String::from("comment creation failed"))?;
            let att_dir = open_project_attachments_dir_under(&self.temp.path, &self.project_id)
                .map_err(|err| err.to_string())?;
            let file_path = match &comment.blocks[0] {
                CommentBlock::Attachment { attachment, .. } => {
                    att_dir.as_path().join(&attachment.storage_name)
                }
                CommentBlock::Text { .. } => {
                    return Err(String::from("expected attachment block"));
                }
            };
            Ok((comment.id, file_path))
        }

        fn attach_managed_draft(
            &self,
            task_id: beamshift_core::board::TaskId,
            bytes: &[u8],
        ) -> Result<(beamshift_core::board_draft::DraftId, PathBuf), String> {
            let draft_name = crate::draft_storage::ManagedDraftName::generate("html")
                .map_err(|err| err.to_string())?;
            let mut reader = bytes;
            let mut draft_guard = crate::draft_storage::stream_reader_to_managed_draft(
                &self.temp.path,
                &self.project_id,
                &draft_name,
                &mut reader,
            )
            .map_err(|_| String::from("draft copy failed"))?;
            draft_guard.disarm();
            let draft_file = self
                .temp
                .path
                .join("drafts")
                .join(self.project_id.as_str())
                .join(draft_name.as_str());
            let draft_input = beamshift_core::board_draft::NewBoardDraft::new(
                beamshift_core::board_draft::DraftKind::Design,
                "Mockup",
                "mock.html",
                "PM",
            )
            .and_then(|draft| draft.with_stored_file(draft_name.as_str()))
            .map_err(|err| err.to_string())?;
            let draft = self
                .store
                .create_board_draft(
                    beamshift_core::board_draft::DraftTarget::Task(task_id),
                    &draft_input,
                    &beamshift_core::board_event::BoardEventActor::user(),
                )
                .map_err(|err| err.to_string())?;
            Ok((draft.id, draft_file))
        }
    }

    #[tokio::test]
    async fn preserves_disk_files_on_comment_and_task_delete_and_cleans_on_project_delete()
    -> Result<(), String> {
        let fx = CleanupFixture::open()?;

        let (root_id, root_file) = fx
            .post_attachment_comment(fx.parent_task, None, "root.png", b"\x89PNG\r\n\x1a\nroot")
            .await?;
        let (_, reply_file) = fx
            .post_attachment_comment(
                fx.parent_task,
                Some(root_id.as_i64()),
                "reply.png",
                b"\x89PNG\r\n\x1a\nreply",
            )
            .await?;
        assert!(root_file.exists());
        assert!(reply_file.exists());

        assert!(
            fx.store
                .delete_task_comment(root_id)
                .map_err(|err| err.to_string())?
        );
        assert!(root_file.exists());
        assert!(reply_file.exists());

        let (_, parent_file) = fx
            .post_attachment_comment(fx.parent_task, None, "parent.png", b"\x89PNG\r\n\x1a\np")
            .await?;
        let (_, sub_file) = fx
            .post_attachment_comment(fx.sub_task, None, "sub.png", b"\x89PNG\r\n\x1a\ns")
            .await?;
        assert!(parent_file.exists());
        assert!(sub_file.exists());

        assert!(
            fx.store
                .delete_task(fx.parent_task)
                .map_err(|err| err.to_string())?
        );
        assert!(parent_file.exists());
        assert!(sub_file.exists());

        let (draft_id, draft_file) =
            fx.attach_managed_draft(fx.second_task, b"<html>draft</html>")?;
        assert!(draft_file.exists());
        assert!(
            fx.store
                .delete_board_draft(draft_id)
                .map_err(|err| err.to_string())?
                .is_some()
        );
        assert!(draft_file.exists());

        let (_, proj_file) = fx
            .post_attachment_comment(fx.second_task, None, "proj.png", b"\x89PNG\r\n\x1a\nproj")
            .await?;
        assert!(proj_file.exists());
        let att_dir = open_project_attachments_dir_under(&fx.temp.path, &fx.project_id)
            .map_err(|err| err.to_string())?;

        assert!(
            fx.store
                .delete_task(fx.second_task)
                .map_err(|err| err.to_string())?
        );
        assert!(draft_file.exists());
        assert!(proj_file.exists());

        assert!(
            fx.store
                .delete_project(&fx.project_id)
                .map_err(|err| err.to_string())?
        );
        fx.board_attachments.delete_project(&fx.project_id).await;
        crate::draft_storage::remove_project_drafts_dir(&fx.temp.path, &fx.project_id);
        assert!(!proj_file.exists());
        assert!(!draft_file.exists());
        assert!(!att_dir.as_path().exists());
        Ok(())
    }

    #[tokio::test]
    async fn allows_whitespace_only_body_with_attachment_identically_to_core() -> Result<(), String>
    {
        let fx = CleanupFixture::open()?;
        let staged = fx
            .board_attachments
            .store(
                &fx.project_id,
                &AttachmentFileName::sanitized_from_client_name("shot.png"),
                Body::from(b"\x89PNG\r\n\x1a\nimg".to_vec()),
            )
            .await
            .map_err(|err| err.to_string())?;
        let comment = commit_create_task_comment(
            &fx.store,
            &fx.board_attachments,
            fx.parent_task,
            CreateTaskCommentRequest {
                parent_comment_id: None,
                body: Some(" ".repeat(beamshift_core::board_comment::MAX_COMMENT_BODY_CHARS + 10)),
                attachment_ids: vec![staged.id],
                draft_revision: None,
            },
            None,
        )
        .map_err(|_| String::from("expected whitespace-only body with attachment to succeed"))?;
        assert_eq!(comment.blocks.len(), 1);
        assert!(matches!(comment.blocks[0], CommentBlock::Attachment { .. }));
        Ok(())
    }
}
