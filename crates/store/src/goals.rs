// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use beamshift_core::goal::{
    AttachedTodo, Goal, GoalId, GoalNumber, GoalStore, GoalTextEdit, NewGoal, Priority,
    TodoAttachment,
};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::{SqliteStore, StoreError, unix_millis_now};

impl GoalStore for SqliteStore {
    type Error = StoreError;

    fn list_goals(&self, project_id: &ProjectId) -> Result<Vec<Goal>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut goals = query_project_goals(connection, &project_id)?;
            let mut todos_by_goal = query_project_todos(connection, &project_id)?;
            for goal in &mut goals {
                if let Some(mut list) = todos_by_goal.remove(&goal.id) {
                    list.sort_by(|left, right| {
                        compare_entry_numbers(&left.entry_number, &right.entry_number)
                    });
                    goal.todos = list;
                }
            }
            Ok(goals)
        })
    }

    fn create_goal(&self, input: &NewGoal) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |tx| {
            ensure_project_exists(tx, &input.project_id)?;

            if let Some(dep_id) = input.depends_on_id {
                let _dep = load_open_dependency_in_project(tx, &input.project_id, dep_id)?;
            }

            let next_num: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(number), 0) + 1 FROM goals WHERE project_id = ?1;",
                    params![input.project_id.as_str()],
                    |row| row.get(0),
                )
                .map_err(|source| StoreError::Query {
                    operation: "next goal number",
                    source,
                })?;

            let priority_i64 = input.priority.map(|p| i64::from(p.as_u8()));
            let dep_i64 = input.depends_on_id.map(GoalId::as_i64);

            let _inserted = tx
                .execute(
                    "INSERT INTO goals (
                        project_id, number, text, priority, depends_on_id,
                        done_evidence, done_at, cleared_at, created_at, updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, ?6, ?6);",
                    params![
                        input.project_id.as_str(),
                        next_num,
                        input.text.as_str(),
                        priority_i64,
                        dep_i64,
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert goal",
                    source,
                })?;

            let id = GoalId::new(tx.last_insert_rowid());
            load_goal_with_todos(tx, id)
        })
    }

    fn edit_goal_text(&self, input: &GoalTextEdit) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, input.id)?;
            if current.text == input.text {
                return load_goal_with_todos(tx, input.id);
            }
            if let Some(expected) = input.edited_from.as_deref()
                && expected != current.text
            {
                return Err(StoreError::TextChangedElsewhere {
                    number: current.number.as_u32(),
                    current_text: current.text,
                });
            }

            let _updated = tx
                .execute(
                    "UPDATE goals
                     SET text = ?2, done_evidence = NULL, done_at = NULL, updated_at = ?3
                     WHERE id = ?1;",
                    params![input.id.as_i64(), input.text.as_str(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "edit goal text",
                    source,
                })?;

            if current.done_at.is_some() {
                cascade_unmark_waiting_goals(tx, &current.project_id, now)?;
            }

            load_goal_with_todos(tx, input.id)
        })
    }

    fn set_priority(&self, id: GoalId, priority: Option<Priority>) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let _current = load_open_goal_row(tx, id)?;
            let priority_i64 = priority.map(|p| i64::from(p.as_u8()));
            let _updated = tx
                .execute(
                    "UPDATE goals SET priority = ?2, updated_at = ?3 WHERE id = ?1;",
                    params![id.as_i64(), priority_i64, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "set goal priority",
                    source,
                })?;
            load_goal_with_todos(tx, id)
        })
    }

    fn set_dependency(
        &self,
        id: GoalId,
        depends_on_id: Option<GoalId>,
    ) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, id)?;
            if let Some(dep_id) = depends_on_id {
                let dep = load_open_dependency_in_project(tx, &current.project_id, dep_id)?;
                if closes_loop_in_tx(tx, &current.project_id, id, dep_id)? {
                    return Err(StoreError::DependencyCycle {
                        goal_number: current.number.as_u32(),
                        dep_number: dep.number.as_u32(),
                    });
                }
            }

            let _updated = tx
                .execute(
                    "UPDATE goals SET depends_on_id = ?2, updated_at = ?3 WHERE id = ?1;",
                    params![id.as_i64(), depends_on_id.map(GoalId::as_i64), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "set goal dependency",
                    source,
                })?;

            cascade_unmark_waiting_goals(tx, &current.project_id, now)?;
            load_goal_with_todos(tx, id)
        })
    }

    fn mark_done(&self, id: GoalId, evidence: &str) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        let evidence = evidence.to_owned();
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, id)?;
            if let Some(dep_id) = current.depends_on_id
                && let Some(dep) = query_goal_row(tx, dep_id)?
                && dep.cleared_at.is_none()
                && dep.done_at.is_none()
            {
                return Err(StoreError::DependencyNotDone {
                    goal_number: current.number.as_u32(),
                    dep_number: dep.number.as_u32(),
                });
            }

            let _updated = tx
                .execute(
                    "UPDATE goals
                     SET done_evidence = ?2, done_at = ?3, updated_at = ?3
                     WHERE id = ?1;",
                    params![id.as_i64(), evidence, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "mark goal done",
                    source,
                })?;

            load_goal_with_todos(tx, id)
        })
    }

    fn unmark_done(&self, id: GoalId) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, id)?;
            if current.done_at.is_none() {
                return Err(StoreError::NotMarkedDone {
                    number: current.number.as_u32(),
                });
            }

            let _updated = tx
                .execute(
                    "UPDATE goals
                     SET done_evidence = NULL, done_at = NULL, updated_at = ?2
                     WHERE id = ?1;",
                    params![id.as_i64(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "unmark goal done",
                    source,
                })?;

            cascade_unmark_waiting_goals(tx, &current.project_id, now)?;
            load_goal_with_todos(tx, id)
        })
    }

    fn clear_goal(&self, id: GoalId) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, id)?;
            let _updated = tx
                .execute(
                    "UPDATE goals SET cleared_at = ?2, updated_at = ?2 WHERE id = ?1;",
                    params![id.as_i64(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "clear goal",
                    source,
                })?;
            let former_label = format!("G{}", current.number.as_u32());
            let _relinked = tx
                .execute(
                    "UPDATE ideas
                     SET link_kind = 'project',
                         goal_id = NULL,
                         was_for_kind = 'goal',
                         was_for_label = ?2
                     WHERE goal_id = ?1 AND link_kind = 'goal';",
                    params![id.as_i64(), former_label],
                )
                .map_err(|source| StoreError::Query {
                    operation: "auto-relink ideas on goal clear",
                    source,
                })?;
            load_goal_with_todos(tx, id)
        })
    }

    fn attach_todo(&self, id: GoalId, attachment: &TodoAttachment) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        let attachment = attachment.clone();
        self.transact(move |tx| {
            let _current = load_open_goal_row(tx, id)?;
            let _upserted = tx
                .execute(
                    "INSERT INTO goal_todos (goal_id, entry_number, title, attached_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(goal_id, entry_number)
                     DO UPDATE SET title = excluded.title, attached_at = excluded.attached_at;",
                    params![
                        id.as_i64(),
                        attachment.entry_number.as_str(),
                        attachment.title.as_str(),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "attach goal todo",
                    source,
                })?;
            let _touched = tx
                .execute(
                    "UPDATE goals SET updated_at = ?2 WHERE id = ?1;",
                    params![id.as_i64(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "touch goal after attach",
                    source,
                })?;
            load_goal_with_todos(tx, id)
        })
    }

    fn detach_todo(&self, id: GoalId, entry_number: &str) -> Result<Goal, Self::Error> {
        let now = unix_millis_now()?;
        let entry_number = entry_number.to_owned();
        self.transact(move |tx| {
            let current = load_open_goal_row(tx, id)?;
            let deleted = tx
                .execute(
                    "DELETE FROM goal_todos WHERE goal_id = ?1 AND entry_number = ?2;",
                    params![id.as_i64(), entry_number],
                )
                .map_err(|source| StoreError::Query {
                    operation: "detach goal todo",
                    source,
                })?;
            if deleted == 0 {
                return Err(StoreError::TodoNotAttached {
                    number: current.number.as_u32(),
                    entry_number: entry_number.clone(),
                });
            }
            let _touched = tx
                .execute(
                    "UPDATE goals SET updated_at = ?2 WHERE id = ?1;",
                    params![id.as_i64(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "touch goal after detach",
                    source,
                })?;
            load_goal_with_todos(tx, id)
        })
    }
}

pub(crate) fn ensure_project_exists(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check project exists",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }
    Ok(())
}

fn load_open_goal_row(tx: &Transaction<'_>, id: GoalId) -> Result<Goal, StoreError> {
    let goal = query_goal_row(tx, id)?.ok_or(StoreError::GoalNotFound { id: id.as_i64() })?;
    if goal.cleared_at.is_some() {
        return Err(StoreError::GoalNotOpen {
            number: goal.number.as_u32(),
        });
    }
    Ok(goal)
}

fn load_open_dependency_in_project(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    dep_id: GoalId,
) -> Result<Goal, StoreError> {
    let Some(dep) = query_goal_row(tx, dep_id)? else {
        return Err(StoreError::DependencyNotFound {
            id: dep_id.as_i64(),
        });
    };
    if &dep.project_id != project_id {
        return Err(StoreError::DependencyNotFound {
            id: dep_id.as_i64(),
        });
    }
    if dep.cleared_at.is_some() {
        return Err(StoreError::DependencyNotOpen {
            number: dep.number.as_u32(),
        });
    }
    Ok(dep)
}

fn closes_loop_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    goal_id: GoalId,
    candidate_id: GoalId,
) -> Result<bool, StoreError> {
    let open_goals = query_open_dependency_graph(tx, project_id)?;
    let mut visited = HashSet::new();
    let mut current = Some(candidate_id);
    while let Some(node) = current {
        if node == goal_id {
            return Ok(true);
        }
        if !visited.insert(node) {
            break;
        }
        current = open_goals.get(&node).and_then(|(dep, _)| *dep);
    }
    Ok(false)
}

fn cascade_unmark_waiting_goals(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    now: i64,
) -> Result<(), StoreError> {
    let mut open_goals = query_open_dependency_graph(tx, project_id)?;
    let mut to_unmark = Vec::new();

    loop {
        let mut round = Vec::new();
        for (&goal_id, &(dep_opt, is_done)) in &open_goals {
            if !is_done {
                continue;
            }
            if let Some(dep_id) = dep_opt
                && let Some(&(_, dep_done)) = open_goals.get(&dep_id)
                && !dep_done
            {
                round.push(goal_id);
            }
        }
        if round.is_empty() {
            break;
        }
        for goal_id in round {
            if let Some(entry) = open_goals.get_mut(&goal_id) {
                entry.1 = false;
            }
            to_unmark.push(goal_id);
        }
    }

    for goal_id in to_unmark {
        let _updated = tx
            .execute(
                "UPDATE goals
                 SET done_evidence = NULL, done_at = NULL, updated_at = ?2
                 WHERE id = ?1;",
                params![goal_id.as_i64(), now],
            )
            .map_err(|source| StoreError::Query {
                operation: "cascade unmark goal",
                source,
            })?;
    }
    Ok(())
}

fn query_open_dependency_graph(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<HashMap<GoalId, (Option<GoalId>, bool)>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, depends_on_id, done_at IS NOT NULL
             FROM goals
             WHERE project_id = ?1 AND cleared_at IS NULL;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare open dependency graph",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], |row| {
            let id: i64 = row.get(0)?;
            let dep: Option<i64> = row.get(1)?;
            let done: bool = row.get(2)?;
            Ok((GoalId::new(id), (dep.map(GoalId::new), done)))
        })
        .map_err(|source| StoreError::Query {
            operation: "query open dependency graph",
            source,
        })?;

    let mut graph = HashMap::new();
    for item in rows {
        let (id, val) = item.map_err(|source| StoreError::Query {
            operation: "read dependency graph row",
            source,
        })?;
        let _prev = graph.insert(id, val);
    }
    Ok(graph)
}

fn load_goal_with_todos(connection: &Connection, id: GoalId) -> Result<Goal, StoreError> {
    let mut goal =
        query_goal_row(connection, id)?.ok_or(StoreError::GoalNotFound { id: id.as_i64() })?;
    let mut todos = query_goal_todos(connection, id)?;
    todos.sort_by(|left, right| compare_entry_numbers(&left.entry_number, &right.entry_number));
    goal.todos = todos;
    Ok(goal)
}

fn query_goal_row(connection: &Connection, id: GoalId) -> Result<Option<Goal>, StoreError> {
    let row_opt = connection
        .query_row(
            "SELECT id, project_id, number, text, priority, depends_on_id,
                    done_evidence, done_at, cleared_at, created_at, updated_at
             FROM goals
             WHERE id = ?1;",
            params![id.as_i64()],
            extract_raw_goal_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "query goal by id",
            source,
        })?;
    row_opt.map(parse_raw_goal_row).transpose()
}

fn query_project_goals(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<Vec<Goal>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, project_id, number, text, priority, depends_on_id,
                    done_evidence, done_at, cleared_at, created_at, updated_at
             FROM goals
             WHERE project_id = ?1
             ORDER BY (cleared_at IS NOT NULL) ASC, (priority IS NULL) ASC, priority ASC, number ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_goals",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], extract_raw_goal_row)
        .map_err(|source| StoreError::Query {
            operation: "list_goals",
            source,
        })?;

    let mut goals = Vec::new();
    for raw_res in rows {
        let raw = raw_res.map_err(|source| StoreError::Query {
            operation: "read goal row",
            source,
        })?;
        goals.push(parse_raw_goal_row(raw)?);
    }
    Ok(goals)
}

fn query_project_todos(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<HashMap<GoalId, Vec<AttachedTodo>>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT t.goal_id, t.entry_number, t.title, t.attached_at
             FROM goal_todos t
             INNER JOIN goals g ON g.id = t.goal_id
             WHERE g.project_id = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list goal todos",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], |row| {
            let goal_id: i64 = row.get(0)?;
            let entry_number: String = row.get(1)?;
            let title: String = row.get(2)?;
            let attached_at: i64 = row.get(3)?;
            Ok((
                GoalId::new(goal_id),
                AttachedTodo {
                    entry_number,
                    title,
                    attached_at,
                },
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list goal todos",
            source,
        })?;

    let mut map: HashMap<GoalId, Vec<AttachedTodo>> = HashMap::new();
    for row_res in rows {
        let (goal_id, todo) = row_res.map_err(|source| StoreError::Query {
            operation: "read goal todo row",
            source,
        })?;
        map.entry(goal_id).or_default().push(todo);
    }
    Ok(map)
}

fn query_goal_todos(
    connection: &Connection,
    goal_id: GoalId,
) -> Result<Vec<AttachedTodo>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT entry_number, title, attached_at
             FROM goal_todos
             WHERE goal_id = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare goal todos",
            source,
        })?;
    let rows = stmt
        .query_map(params![goal_id.as_i64()], |row| {
            Ok(AttachedTodo {
                entry_number: row.get(0)?,
                title: row.get(1)?,
                attached_at: row.get(2)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "query goal todos",
            source,
        })?;

    let mut list = Vec::new();
    for row_res in rows {
        list.push(row_res.map_err(|source| StoreError::Query {
            operation: "read goal todo",
            source,
        })?);
    }
    Ok(list)
}

struct RawGoalRow {
    id: i64,
    project_id: String,
    number: i64,
    text: String,
    priority: Option<i64>,
    depends_on_id: Option<i64>,
    done_evidence: Option<String>,
    done_at: Option<i64>,
    cleared_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

fn extract_raw_goal_row(row: &Row<'_>) -> rusqlite::Result<RawGoalRow> {
    Ok(RawGoalRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        number: row.get(2)?,
        text: row.get(3)?,
        priority: row.get(4)?,
        depends_on_id: row.get(5)?,
        done_evidence: row.get(6)?,
        done_at: row.get(7)?,
        cleared_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn parse_raw_goal_row(raw: RawGoalRow) -> Result<Goal, StoreError> {
    let number_u32 = u32::try_from(raw.number)
        .ok()
        .and_then(GoalNumber::new)
        .ok_or(StoreError::InvalidStoredGoalNumber { raw: raw.number })?;
    let priority = match raw.priority {
        Some(value) => {
            let parsed = u8::try_from(value)
                .ok()
                .and_then(Priority::new)
                .ok_or(StoreError::InvalidStoredPriority { raw: value })?;
            Some(parsed)
        }
        None => None,
    };

    Ok(Goal {
        id: GoalId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        number: number_u32,
        text: raw.text,
        priority,
        depends_on_id: raw.depends_on_id.map(GoalId::new),
        done_evidence: raw.done_evidence,
        done_at: raw.done_at,
        cleared_at: raw.cleared_at,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        todos: Vec::new(),
    })
}

pub(crate) fn compare_entry_numbers(left: &str, right: &str) -> Ordering {
    let left_parts = parse_entry_parts(left);
    let right_parts = parse_entry_parts(right);
    match (left_parts, right_parts) {
        (Some(a), Some(b)) => a.cmp(&b).then_with(|| left.cmp(right)),
        _ => left.cmp(right),
    }
}

fn parse_entry_parts(raw: &str) -> Option<Vec<u32>> {
    let trimmed = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .split('.')
        .map(|part| part.parse::<u32>().ok())
        .collect()
}
