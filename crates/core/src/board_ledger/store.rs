// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::RwLock;

use crate::board::{MilestoneDependencyId, MilestoneId, TaskId, TaskRelationId};
use crate::board_comment::TaskCommentId;
use crate::board_draft::DraftId;
use crate::board_evidence::TaskEvidenceId;
use crate::board_request::TaskRequestId;
use crate::project::ProjectId;
use crate::task_snippet::TaskSnippetId;

use super::entry::{BoardEntityKind, BoardEntry, BoardRowId, NewBoardEntry};
use super::error::{
    BoardLedgerCommitError, BoardLedgerLoadError, BoardLedgerMigrationError,
    InMemoryBoardLedgerError,
};
use super::fold::BoardFold;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerAppendResult {
    Appended(BoardEntry),
    Conflict { current_latest_row_id: BoardRowId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerPlannedWrite<T> {
    NoOp(T),
    Append { entry: NewBoardEntry, output: T },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardLedgerCommit<T> {
    pub entry: Option<BoardEntry>,
    pub fold: BoardFold,
    pub output: T,
}

pub trait BoardEntityIdAllocator: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn allocate_entity_id(&self, kind: BoardEntityKind) -> Result<i64, Self::Error>;

    fn allocate_task_id(&self) -> Result<TaskId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::Task)
            .map(TaskId::new)
    }

    fn allocate_milestone_id(&self) -> Result<MilestoneId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::Milestone)
            .map(MilestoneId::new)
    }

    fn allocate_task_relation_id(&self) -> Result<TaskRelationId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::TaskRelation)
            .map(TaskRelationId::new)
    }

    fn allocate_milestone_dependency_id(&self) -> Result<MilestoneDependencyId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::MilestoneDependency)
            .map(MilestoneDependencyId::new)
    }

    fn allocate_task_snippet_id(&self) -> Result<TaskSnippetId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::TaskSnippet)
            .map(TaskSnippetId::new)
    }

    fn allocate_task_comment_id(&self) -> Result<TaskCommentId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::TaskComment)
            .map(TaskCommentId::new)
    }

    fn allocate_draft_id(&self) -> Result<DraftId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::Draft)
            .map(DraftId::new)
    }

    fn allocate_task_evidence_id(&self) -> Result<TaskEvidenceId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::TaskEvidence)
            .map(TaskEvidenceId::new)
    }

    fn allocate_task_request_id(&self) -> Result<TaskRequestId, Self::Error> {
        self.allocate_entity_id(BoardEntityKind::TaskRequest)
            .map(TaskRequestId::new)
    }
}

pub trait BoardLedgerStore: BoardEntityIdAllocator + Send + Sync {
    fn list_project_ids(&self) -> Result<Vec<ProjectId>, Self::Error>;

    fn latest_row_id(&self, project_id: &ProjectId) -> Result<BoardRowId, Self::Error>;

    fn read_entries(
        &self,
        project_id: &ProjectId,
        after_row_id: BoardRowId,
        limit: Option<usize>,
    ) -> Result<Vec<BoardEntry>, Self::Error>;

    fn append_entry(
        &self,
        entry: &NewBoardEntry,
        expected_latest_row_id: Option<BoardRowId>,
    ) -> Result<BoardLedgerAppendResult, Self::Error>;

    fn read_all_entries(&self, project_id: &ProjectId) -> Result<Vec<BoardEntry>, Self::Error> {
        self.read_entries(project_id, BoardRowId::ZERO, None)
    }

    fn find_entity_project(
        &self,
        kind: BoardEntityKind,
        entity_id: i64,
    ) -> Result<Option<ProjectId>, Self::Error> {
        for project_id in self.list_project_ids()? {
            let entries = self.read_all_entries(&project_id)?;
            for entry in entries {
                if entry
                    .facts
                    .iter()
                    .any(|fact| fact.entity_ref() == (kind, entity_id))
                {
                    return Ok(Some(project_id));
                }
            }
        }
        Ok(None)
    }

    fn fold_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<BoardFold, BoardLedgerLoadError<Self::Error>> {
        let mut fold = BoardFold::new(project_id.clone());
        self.sync_fold(&mut fold).map(|_| fold)
    }

    fn sync_fold(&self, fold: &mut BoardFold) -> Result<usize, BoardLedgerLoadError<Self::Error>> {
        let entries = self
            .read_entries(fold.project_id(), fold.latest_row_id(), None)
            .map_err(BoardLedgerLoadError::Store)?;
        let count = entries.len();
        for entry in &entries {
            fold.apply_entry(entry)
                .map_err(BoardLedgerLoadError::Fold)?;
        }
        Ok(count)
    }

    fn commit_with_fold<T, E, F>(
        &self,
        project_id: &ProjectId,
        max_attempts: usize,
        mut build: F,
    ) -> Result<BoardLedgerCommit<T>, BoardLedgerCommitError<Self::Error, E>>
    where
        Self: Sized,
        F: FnMut(&BoardFold, &Self) -> Result<BoardLedgerPlannedWrite<T>, E>,
    {
        let mut fold = self.fold_project(project_id).map_err(|err| match err {
            BoardLedgerLoadError::Store(source) => BoardLedgerCommitError::Store(source),
            BoardLedgerLoadError::Fold(source) => BoardLedgerCommitError::Fold(source),
        })?;
        let attempts_limit = max_attempts.max(1);
        for _ in 0..attempts_limit {
            match build(&fold, self).map_err(BoardLedgerCommitError::Rule)? {
                BoardLedgerPlannedWrite::NoOp(output) => {
                    return Ok(BoardLedgerCommit {
                        entry: None,
                        fold,
                        output,
                    });
                }
                BoardLedgerPlannedWrite::Append { entry, output } => {
                    match self
                        .append_entry(&entry, Some(fold.latest_row_id()))
                        .map_err(BoardLedgerCommitError::Store)?
                    {
                        BoardLedgerAppendResult::Appended(committed) => {
                            fold.apply_entry(&committed)
                                .map_err(BoardLedgerCommitError::Fold)?;
                            return Ok(BoardLedgerCommit {
                                entry: Some(committed),
                                fold,
                                output,
                            });
                        }
                        BoardLedgerAppendResult::Conflict { .. } => {
                            self.sync_fold(&mut fold)
                                .map(|_| ())
                                .map_err(|err| match err {
                                    BoardLedgerLoadError::Store(source) => {
                                        BoardLedgerCommitError::Store(source)
                                    }
                                    BoardLedgerLoadError::Fold(source) => {
                                        BoardLedgerCommitError::Fold(source)
                                    }
                                })?;
                        }
                    }
                }
            }
        }
        Err(BoardLedgerCommitError::RetryLimitExceeded {
            attempts: attempts_limit,
        })
    }
}

pub fn copy_project_ledger<Src, Dst>(
    source: &Src,
    destination: &Dst,
    project_id: &ProjectId,
    batch_size: usize,
) -> Result<usize, BoardLedgerMigrationError<Src::Error, Dst::Error>>
where
    Src: BoardLedgerStore,
    Dst: BoardLedgerStore,
{
    let page_size = batch_size.max(1);
    let mut cursor = BoardRowId::ZERO;
    let mut copied = 0usize;
    loop {
        let batch = source
            .read_entries(project_id, cursor, Some(page_size))
            .map_err(BoardLedgerMigrationError::ReadSource)?;
        if batch.is_empty() {
            return Ok(copied);
        }
        for entry in &batch {
            let new_entry = NewBoardEntry::from_entry(entry)
                .map_err(BoardLedgerMigrationError::InvalidEntry)?;
            let outcome = destination
                .append_entry(&new_entry, None)
                .map_err(BoardLedgerMigrationError::WriteDestination)?;
            if let BoardLedgerAppendResult::Appended(_) = outcome {
                copied = copied.saturating_add(1);
            }
            cursor = entry.row_id;
        }
    }
}

pub fn copy_all_project_ledgers<Src, Dst>(
    source: &Src,
    destination: &Dst,
    batch_size: usize,
) -> Result<usize, BoardLedgerMigrationError<Src::Error, Dst::Error>>
where
    Src: BoardLedgerStore,
    Dst: BoardLedgerStore,
{
    let projects = source
        .list_project_ids()
        .map_err(BoardLedgerMigrationError::ReadSource)?;
    let mut total = 0usize;
    for project_id in &projects {
        let count = copy_project_ledger(source, destination, project_id, batch_size)?;
        total = total.saturating_add(count);
    }
    Ok(total)
}

#[derive(Debug, Default)]
struct InMemoryLedgerState {
    last_row_id: BoardRowId,
    entity_counters: BTreeMap<BoardEntityKind, i64>,
    entity_projects: BTreeMap<(BoardEntityKind, i64), ProjectId>,
    entries_by_project: BTreeMap<ProjectId, Vec<BoardEntry>>,
}

#[derive(Debug, Default)]
pub struct InMemoryBoardLedgerStore {
    state: RwLock<InMemoryLedgerState>,
}

impl InMemoryBoardLedgerStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl BoardEntityIdAllocator for InMemoryBoardLedgerStore {
    type Error = InMemoryBoardLedgerError;

    fn allocate_entity_id(&self, kind: BoardEntityKind) -> Result<i64, Self::Error> {
        let mut guard = self
            .state
            .write()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        let counter = guard.entity_counters.entry(kind).or_insert(0);
        let next = counter
            .checked_add(1)
            .ok_or(InMemoryBoardLedgerError::EntityIdOverflow { kind })?;
        *counter = next;
        Ok(next)
    }
}

impl BoardLedgerStore for InMemoryBoardLedgerStore {
    fn list_project_ids(&self) -> Result<Vec<ProjectId>, Self::Error> {
        let guard = self
            .state
            .read()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        Ok(guard.entries_by_project.keys().cloned().collect())
    }

    fn latest_row_id(&self, project_id: &ProjectId) -> Result<BoardRowId, Self::Error> {
        let guard = self
            .state
            .read()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        Ok(guard
            .entries_by_project
            .get(project_id)
            .and_then(|entries| entries.last())
            .map_or(BoardRowId::ZERO, |entry| entry.row_id))
    }

    fn read_entries(
        &self,
        project_id: &ProjectId,
        after_row_id: BoardRowId,
        limit: Option<usize>,
    ) -> Result<Vec<BoardEntry>, Self::Error> {
        let guard = self
            .state
            .read()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        let Some(entries) = guard.entries_by_project.get(project_id) else {
            return Ok(Vec::new());
        };
        let iter = entries
            .iter()
            .filter(|entry| entry.row_id > after_row_id)
            .cloned();
        match limit {
            Some(max_items) => Ok(iter.take(max_items).collect()),
            None => Ok(iter.collect()),
        }
    }

    fn find_entity_project(
        &self,
        kind: BoardEntityKind,
        entity_id: i64,
    ) -> Result<Option<ProjectId>, Self::Error> {
        let guard = self
            .state
            .read()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        Ok(guard.entity_projects.get(&(kind, entity_id)).cloned())
    }

    fn append_entry(
        &self,
        entry: &NewBoardEntry,
        expected_latest_row_id: Option<BoardRowId>,
    ) -> Result<BoardLedgerAppendResult, Self::Error> {
        if entry.facts.is_empty() {
            return Err(InMemoryBoardLedgerError::EmptyFacts);
        }
        let mut guard = self
            .state
            .write()
            .map_err(|_| InMemoryBoardLedgerError::LockPoisoned)?;
        let current_latest = guard
            .entries_by_project
            .get(&entry.project_id)
            .and_then(|entries| entries.last())
            .map_or(BoardRowId::ZERO, |item| item.row_id);
        if let Some(expected) = expected_latest_row_id
            && current_latest != expected
        {
            return Ok(BoardLedgerAppendResult::Conflict {
                current_latest_row_id: current_latest,
            });
        }

        for fact in &entry.facts {
            let (kind, entity_id) = fact.entity_ref();
            if let Some(existing_project) = guard.entity_projects.get(&(kind, entity_id))
                && existing_project != &entry.project_id
            {
                return Err(InMemoryBoardLedgerError::EntityProjectConflict {
                    kind,
                    entity_id,
                    existing: existing_project.clone(),
                    incoming: entry.project_id.clone(),
                });
            }
        }

        let next_row_id = guard
            .last_row_id
            .checked_next()
            .ok_or(InMemoryBoardLedgerError::RowIdOverflow)?;
        guard.last_row_id = next_row_id;

        for fact in &entry.facts {
            let (kind, entity_id) = fact.entity_ref();
            let counter = guard.entity_counters.entry(kind).or_insert(0);
            if entity_id > *counter {
                *counter = entity_id;
            }
            guard
                .entity_projects
                .extend([((kind, entity_id), entry.project_id.clone())]);
        }

        let committed = BoardEntry {
            row_id: next_row_id,
            project_id: entry.project_id.clone(),
            actor: entry.actor.clone(),
            created_at: entry.created_at,
            facts: entry.facts.clone(),
        };
        guard
            .entries_by_project
            .entry(entry.project_id.clone())
            .or_default()
            .push(committed.clone());
        Ok(BoardLedgerAppendResult::Appended(committed))
    }
}
