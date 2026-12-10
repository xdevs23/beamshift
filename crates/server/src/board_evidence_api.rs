// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{CreateTaskEvidenceRequest, TaskEvidenceKindWire, TaskEvidenceRecord};
use beamshift_core::board::{BoardAuthor, BoardStore, TaskId};
use beamshift_core::board_evidence::{
    NewTaskEvidence, TaskEvidence, TaskEvidenceId, TaskEvidenceKind, TaskEvidenceRejection,
};
use tokio::task;

use crate::board_api::{BoardApiError, author_kind_to_wire};
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_evidence(
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskEvidenceRequest>,
) -> Result<(StatusCode, Json<TaskEvidenceRecord>), BoardApiError> {
    let kind = wire_to_evidence_kind(payload.kind)?;
    let input = NewTaskEvidence::new(
        kind,
        &payload.title,
        payload.summary,
        &payload.reference,
        BoardAuthor::user(),
    )
    .map_err(rejected_evidence)?;
    let task_id = TaskId::new(task_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_task_evidence(task_id, &input, None))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_evidence_to_record(created))))
}

pub async fn delete_task_evidence(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let evidence_id = TaskEvidenceId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_task_evidence(evidence_id))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "evidence_not_found",
            "Evidence not found.",
        ))
    }
}

pub(crate) fn task_evidence_to_record(evidence: TaskEvidence) -> TaskEvidenceRecord {
    TaskEvidenceRecord {
        id: evidence.id.as_i64(),
        task_id: evidence.task_id.as_i64(),
        kind: evidence_kind_to_wire(evidence.kind),
        title: evidence.title,
        summary: evidence.summary,
        reference: evidence.reference,
        author_kind: author_kind_to_wire(evidence.author.kind()),
        author_label: evidence.author.label().to_owned(),
        created_at: evidence.created_at,
        updated_at: evidence.updated_at,
    }
}

fn wire_to_evidence_kind(wire: TaskEvidenceKindWire) -> Result<TaskEvidenceKind, BoardApiError> {
    match wire {
        TaskEvidenceKindWire::Command => Ok(TaskEvidenceKind::Command),
        TaskEvidenceKindWire::File => Ok(TaskEvidenceKind::File),
        TaskEvidenceKindWire::Link => Ok(TaskEvidenceKind::Link),
        TaskEvidenceKindWire::Note => Ok(TaskEvidenceKind::Note),
        TaskEvidenceKindWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_evidence_kind",
            "Evidence kind must be one of: command, file, link, note.",
        )),
    }
}

const fn evidence_kind_to_wire(kind: TaskEvidenceKind) -> TaskEvidenceKindWire {
    match kind {
        TaskEvidenceKind::Command => TaskEvidenceKindWire::Command,
        TaskEvidenceKind::File => TaskEvidenceKindWire::File,
        TaskEvidenceKind::Link => TaskEvidenceKindWire::Link,
        TaskEvidenceKind::Note => TaskEvidenceKindWire::Note,
    }
}

fn rejected_evidence(rejection: TaskEvidenceRejection) -> BoardApiError {
    let code = match rejection {
        TaskEvidenceRejection::TitleBlank => "empty_evidence_title",
        TaskEvidenceRejection::TitleTooLong => "evidence_title_too_long",
        TaskEvidenceRejection::SummaryTooLong => "evidence_summary_too_long",
        TaskEvidenceRejection::ReferenceTooLong => "evidence_reference_too_long",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}
