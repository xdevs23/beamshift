// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;
use std::str::FromStr;

use beamshift_core::goal::GoalId;
use beamshift_core::idea::{
    FormerLinkKind, Idea, IdeaId, IdeaLink, IdeaStore, NewIdea, NewIdeaLink,
};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::goals::compare_entry_numbers;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl IdeaStore for SqliteStore {
    type Error = StoreError;

    fn list_ideas(&self, project_id: &ProjectId) -> Result<Vec<Idea>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT i.id, i.project_id, i.link_kind, i.entry_number, i.goal_id,
                            i.was_for_kind, i.was_for_label, i.words, i.recorded_at,
                            g.number, g.text
                     FROM ideas i
                     LEFT JOIN goals g ON g.id = i.goal_id
                     WHERE i.project_id = ?1;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_ideas",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], extract_raw_idea)
                .map_err(|source| StoreError::Query {
                    operation: "list_ideas",
                    source,
                })?;

            let mut ideas = Vec::new();
            for raw_res in rows {
                let raw = raw_res.map_err(|source| StoreError::Query {
                    operation: "read idea row",
                    source,
                })?;
                ideas.push(parse_raw_idea(raw)?);
            }
            ideas.sort_by(compare_ideas);
            Ok(ideas)
        })
    }

    fn create_idea(&self, input: &NewIdea) -> Result<Idea, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |tx| {
            ensure_project_exists(tx, &input.project_id)?;
            let (link_kind, entry_number, goal_id) = match &input.link {
                NewIdeaLink::Entry { entry_number } => ("entry", Some(entry_number.as_str()), None),
                NewIdeaLink::Goal { goal_id } => {
                    verify_open_goal_in_project(tx, &input.project_id, *goal_id)?;
                    ("goal", None, Some(goal_id.as_i64()))
                }
                NewIdeaLink::Project => ("project", None, None),
            };

            let _inserted = tx
                .execute(
                    "INSERT INTO ideas (
                        project_id, link_kind, entry_number, goal_id,
                        was_for_kind, was_for_label, words, recorded_at
                    ) VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, ?6);",
                    params![
                        input.project_id.as_str(),
                        link_kind,
                        entry_number,
                        goal_id,
                        input.words.as_str(),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert idea",
                    source,
                })?;

            let id = IdeaId::new(tx.last_insert_rowid());
            load_idea_by_id(tx, id)
        })
    }

    fn relink_idea_to_project(&self, id: IdeaId) -> Result<Idea, Self::Error> {
        self.transact(move |tx| {
            let current = load_idea_by_id(tx, id)?;
            let (was_kind, was_label) = match &current.link {
                IdeaLink::Project { .. } => return Ok(current),
                IdeaLink::Entry { entry_number } => {
                    (FormerLinkKind::Entry.as_str(), entry_number.clone())
                }
                IdeaLink::Goal {
                    goal_id,
                    goal_number,
                    ..
                } => {
                    let label = goal_number.map_or_else(
                        || format!("goal {}", goal_id.as_i64()),
                        |num| format!("G{num}"),
                    );
                    (FormerLinkKind::Goal.as_str(), label)
                }
            };

            let _updated = tx
                .execute(
                    "UPDATE ideas
                     SET link_kind = 'project',
                         entry_number = NULL,
                         goal_id = NULL,
                         was_for_kind = ?2,
                         was_for_label = ?3
                     WHERE id = ?1;",
                    params![id.as_i64(), was_kind, was_label],
                )
                .map_err(|source| StoreError::Query {
                    operation: "relink idea to project",
                    source,
                })?;

            load_idea_by_id(tx, id)
        })
    }

    fn unlink_entry_ideas(
        &self,
        project_id: &ProjectId,
        entry_number: &str,
    ) -> Result<usize, Self::Error> {
        let (project_id, entry_number) = (project_id.clone(), entry_number.to_owned());
        self.transact(move |tx| {
            ensure_project_exists(tx, &project_id)?;
            let prefix = format!("{entry_number}.");
            let mut stmt = tx
                .prepare(
                    "SELECT id, entry_number
                     FROM ideas
                     WHERE project_id = ?1 AND link_kind = 'entry' AND entry_number IS NOT NULL;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare unlink_entry_ideas scan",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], |row| {
                    let id: i64 = row.get(0)?;
                    let entry: String = row.get(1)?;
                    Ok((id, entry))
                })
                .map_err(|source| StoreError::Query {
                    operation: "scan entry ideas for unlink",
                    source,
                })?;

            let mut matches = Vec::new();
            for item in rows {
                let (id, entry) = item.map_err(|source| StoreError::Query {
                    operation: "read entry idea for unlink",
                    source,
                })?;
                if entry == entry_number || entry.starts_with(&prefix) {
                    matches.push((id, entry));
                }
            }
            drop(stmt);

            for (id, entry) in &matches {
                let _updated = tx
                    .execute(
                        "UPDATE ideas
                         SET link_kind = 'project',
                             entry_number = NULL,
                             goal_id = NULL,
                             was_for_kind = 'entry',
                             was_for_label = ?2
                         WHERE id = ?1;",
                        params![id, entry.as_str()],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "relink entry idea to project",
                        source,
                    })?;
            }

            Ok(matches.len())
        })
    }

    fn delete_idea(&self, id: IdeaId) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let deleted = tx
                .execute("DELETE FROM ideas WHERE id = ?1;", params![id.as_i64()])
                .map_err(|source| StoreError::Query {
                    operation: "delete idea",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }
}

fn ensure_project_exists(tx: &Transaction<'_>, project_id: &ProjectId) -> Result<(), StoreError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check project exists for idea",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }
    Ok(())
}

fn verify_open_goal_in_project(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    goal_id: GoalId,
) -> Result<(), StoreError> {
    let found: Option<(String, i64, Option<i64>)> = tx
        .query_row(
            "SELECT project_id, number, cleared_at FROM goals WHERE id = ?1;",
            params![goal_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check goal for idea",
            source,
        })?;

    let Some((owner_project, raw_number, cleared_at)) = found else {
        return Err(StoreError::GoalNotFound {
            id: goal_id.as_i64(),
        });
    };
    if owner_project != project_id.as_str() {
        return Err(StoreError::GoalNotFound {
            id: goal_id.as_i64(),
        });
    }
    if cleared_at.is_some() {
        let number = u32::try_from(raw_number).unwrap_or(0);
        return Err(StoreError::GoalNotOpen { number });
    }
    Ok(())
}

fn load_idea_by_id(connection: &Connection, id: IdeaId) -> Result<Idea, StoreError> {
    let raw = connection
        .query_row(
            "SELECT i.id, i.project_id, i.link_kind, i.entry_number, i.goal_id,
                    i.was_for_kind, i.was_for_label, i.words, i.recorded_at,
                    g.number, g.text
             FROM ideas i
             LEFT JOIN goals g ON g.id = i.goal_id
             WHERE i.id = ?1;",
            params![id.as_i64()],
            extract_raw_idea,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "load idea by id",
            source,
        })?
        .ok_or(StoreError::IdeaNotFound { id: id.as_i64() })?;
    parse_raw_idea(raw)
}

struct RawIdeaRow {
    id: i64,
    project_id: String,
    link_kind: String,
    entry_number: Option<String>,
    goal_id: Option<i64>,
    was_for_kind: Option<String>,
    was_for_label: Option<String>,
    words: String,
    recorded_at: i64,
    goal_number: Option<i64>,
    goal_text: Option<String>,
}

fn extract_raw_idea(row: &Row<'_>) -> rusqlite::Result<RawIdeaRow> {
    Ok(RawIdeaRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        link_kind: row.get(2)?,
        entry_number: row.get(3)?,
        goal_id: row.get(4)?,
        was_for_kind: row.get(5)?,
        was_for_label: row.get(6)?,
        words: row.get(7)?,
        recorded_at: row.get(8)?,
        goal_number: row.get(9)?,
        goal_text: row.get(10)?,
    })
}

fn parse_raw_idea(raw: RawIdeaRow) -> Result<Idea, StoreError> {
    let link = match raw.link_kind.as_str() {
        "entry" => {
            let entry_number =
                raw.entry_number
                    .ok_or_else(|| StoreError::InvalidStoredIdeaLink {
                        raw: String::from("entry without entry_number"),
                    })?;
            IdeaLink::Entry { entry_number }
        }
        "goal" => {
            let goal_id = raw
                .goal_id
                .ok_or_else(|| StoreError::InvalidStoredIdeaLink {
                    raw: String::from("goal without goal_id"),
                })?;
            let goal_number = raw.goal_number.and_then(|val| u32::try_from(val).ok());
            IdeaLink::Goal {
                goal_id: GoalId::new(goal_id),
                goal_number,
                goal_text: raw.goal_text,
            }
        }
        "project" => {
            let was_for_kind = raw
                .was_for_kind
                .as_deref()
                .and_then(|kind| FormerLinkKind::from_str(kind).ok());
            IdeaLink::Project {
                was_for_kind,
                was_for_label: raw.was_for_label,
            }
        }
        other => {
            return Err(StoreError::InvalidStoredIdeaLink {
                raw: other.to_owned(),
            });
        }
    };

    Ok(Idea {
        id: IdeaId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        link,
        words: raw.words,
        recorded_at: raw.recorded_at,
    })
}

fn compare_ideas(left: &Idea, right: &Idea) -> Ordering {
    link_rank(&left.link)
        .cmp(&link_rank(&right.link))
        .then_with(|| compare_same_link(&left.link, &right.link))
        .then_with(|| left.recorded_at.cmp(&right.recorded_at))
        .then_with(|| left.id.cmp(&right.id))
}

const fn link_rank(link: &IdeaLink) -> u8 {
    match link {
        IdeaLink::Entry { .. } => 0,
        IdeaLink::Goal { .. } => 1,
        IdeaLink::Project { .. } => 2,
    }
}

fn compare_same_link(left: &IdeaLink, right: &IdeaLink) -> Ordering {
    match (left, right) {
        (IdeaLink::Entry { entry_number: a }, IdeaLink::Entry { entry_number: b }) => {
            compare_entry_numbers(a, b)
        }
        (
            IdeaLink::Goal {
                goal_number: a_num,
                goal_id: a_id,
                ..
            },
            IdeaLink::Goal {
                goal_number: b_num,
                goal_id: b_id,
                ..
            },
        ) => a_num.cmp(b_num).then_with(|| a_id.cmp(b_id)),
        _ => Ordering::Equal,
    }
}
