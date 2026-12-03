// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use beamshift_core::board::{
    BoardStore, FieldPatch, MAX_DESCRIPTION_CHARS, MAX_TITLE_CHARS, MilestoneId, MilestonePatch,
    NewMilestone, NewTask, Task, TaskId, TaskPatch, TaskStatus,
};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use serde_json::{Value, json};

use crate::ProjectScope;

pub fn tool_definitions() -> Vec<Value> {
    let mut tools = milestone_tool_definitions();
    tools.extend(task_tool_definitions());
    tools
}

fn milestone_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "get_board",
            "description": "Read all milestones (M<id>), tasks (#<id>), and nested sub-tasks (#<parent>.<rank>) for the current project.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "create_milestone",
            "description": "Create a milestone in the current project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Milestone title." },
                    "description": { "type": "string", "description": "Optional Markdown description." }
                },
                "required": ["title"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "update_milestone",
            "description": "Update a milestone's title or Markdown description.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "milestone_id": { "type": "integer", "minimum": 1, "description": "Milestone SQLite id (e.g. 2 for M2)." },
                    "title": { "type": "string", "description": "Updated milestone title." },
                    "description": { "type": "string", "description": "Updated Markdown description." }
                },
                "required": ["milestone_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "delete_milestone",
            "description": "Delete a milestone (its tasks move to Unassigned).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "milestone_id": { "type": "integer", "minimum": 1, "description": "Milestone SQLite id (e.g. 2 for M2)." }
                },
                "required": ["milestone_id"],
                "additionalProperties": false
            }
        }),
    ]
}

fn task_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "create_task",
            "description": "Create a task or nested sub-task in the current project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "Task title." },
                    "description": { "type": "string", "description": "Optional Markdown description." },
                    "status": {
                        "type": "string",
                        "enum": ["recorded", "ready", "in_progress", "done"],
                        "description": "Initial status (defaults to 'recorded')."
                    },
                    "milestone_id": { "type": ["integer", "null"], "minimum": 1, "description": "Optional milestone id." },
                    "parent_task_id": { "type": ["integer", "null"], "minimum": 1, "description": "Optional parent task id to create a nested sub-task." }
                },
                "required": ["title"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "update_task",
            "description": "Update a task's title, Markdown description, status, milestone assignment, or nesting (pass null to unassign or un-nest).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "integer", "minimum": 1, "description": "Task SQLite id (e.g. 10 for #10, 21 for #10.3)." },
                    "title": { "type": "string", "description": "Updated task title." },
                    "description": { "type": "string", "description": "Updated Markdown description." },
                    "status": {
                        "type": "string",
                        "enum": ["recorded", "ready", "in_progress", "done"],
                        "description": "Updated task status."
                    },
                    "milestone_id": { "type": ["integer", "null"], "minimum": 1, "description": "New milestone id, or null to unassign." },
                    "parent_task_id": { "type": ["integer", "null"], "minimum": 1, "description": "New parent task id to nest under, or null to un-nest." }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "delete_task",
            "description": "Delete a task (and any sub-tasks nested under it).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task_id": { "type": "integer", "minimum": 1, "description": "Task SQLite id." }
                },
                "required": ["task_id"],
                "additionalProperties": false
            }
        }),
    ]
}

pub fn dispatch_tool<S, E>(
    store: &S,
    scope: &ProjectScope,
    name: &str,
    args: &Value,
) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: ProjectStore<Error = E> + BoardStore<Error = E>,
{
    let project = resolve_project(store, scope)?;
    match name {
        "get_board" => tool_get_board(store, &project),
        "create_milestone" => tool_create_milestone(store, &project, args),
        "update_milestone" => tool_update_milestone(store, &project, args),
        "delete_milestone" => tool_delete_milestone(store, &project, args),
        "create_task" => tool_create_task(store, &project, args),
        "update_task" => tool_update_task(store, &project, args),
        "delete_task" => tool_delete_task(store, &project, args),
        unknown => Err(format!("Unknown MCP tool: {unknown}")),
    }
}

fn resolve_project<S, E>(store: &S, scope: &ProjectScope) -> Result<Project, String>
where
    E: Error + Send + Sync + 'static,
    S: ProjectStore<Error = E>,
{
    if let Some(pid) = non_empty(scope.project_id.as_deref()) {
        return store
            .get_project(&ProjectId::new(pid))
            .map_err(|err| format!("Failed to read project: {err}"))?
            .ok_or_else(|| format!("Project '{pid}' was not found."));
    }

    if let Some(path) = non_empty(scope.path.as_deref()) {
        return find_project_by_path(store, path);
    }

    if let Some(header) = non_empty(scope.header.as_deref()) {
        if let Some(found) = store
            .get_project(&ProjectId::new(header))
            .map_err(|err| format!("Failed to read project: {err}"))?
        {
            return Ok(found);
        }
        return find_project_by_path(store, header);
    }

    Err(String::from(
        "Missing project scope: pass ?project=<id>, ?path=<dir>, or X-Beamshift-Project.",
    ))
}

fn find_project_by_path<S, E>(store: &S, raw_path: &str) -> Result<Project, String>
where
    E: Error + Send + Sync + 'static,
    S: ProjectStore<Error = E>,
{
    let projects = store
        .list_projects()
        .map_err(|err| format!("Failed to list projects: {err}"))?;
    let canonical = fs::canonicalize(raw_path).ok();
    let probe = canonical.as_deref().unwrap_or_else(|| Path::new(raw_path));

    let best = projects
        .into_iter()
        .filter(|project| probe.starts_with(Path::new(&project.root_path)))
        .max_by_key(|project| project.root_path.len());

    best.ok_or_else(|| format!("No Beamshift project matches path '{raw_path}'."))
}

fn tool_get_board<S, E>(store: &S, project: &Project) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let board = store
        .load_board(&project.id)
        .map_err(|err| format!("Failed to load board: {err}"))?;

    if board.milestones.is_empty() && board.tasks.is_empty() {
        return Ok(format!("Board is empty for {}.", project.name));
    }

    let mut top_level: Vec<&Task> = Vec::new();
    let mut children_by_parent: HashMap<TaskId, Vec<&Task>> = HashMap::new();
    for task in &board.tasks {
        if let Some(parent_id) = task.parent_task_id {
            children_by_parent.entry(parent_id).or_default().push(task);
        } else {
            top_level.push(task);
        }
    }

    let mut out = String::new();
    let _hdr = writeln!(out, "Board for {}:", project.name);

    for milestone in &board.milestones {
        let _m = writeln!(
            out,
            "\n{} — {}",
            milestone.id.display_key(),
            milestone.title
        );
        if !milestone.description.is_empty() {
            let _d = writeln!(out, "  {}", milestone.description);
        }
        let lane_tasks: Vec<&Task> = top_level
            .iter()
            .copied()
            .filter(|task| task.milestone_id == Some(milestone.id))
            .collect();
        if lane_tasks.is_empty() {
            let _empty = writeln!(out, "  (no tasks)");
        } else {
            write_task_list(&mut out, &lane_tasks, &children_by_parent);
        }
    }

    let unassigned: Vec<&Task> = top_level
        .iter()
        .copied()
        .filter(|task| task.milestone_id.is_none())
        .collect();
    if !unassigned.is_empty() {
        let _u = writeln!(out, "\nUnassigned:");
        write_task_list(&mut out, &unassigned, &children_by_parent);
    }

    Ok(out.trim_end().to_owned())
}

fn write_task_list(
    out: &mut String,
    tasks: &[&Task],
    children_by_parent: &HashMap<TaskId, Vec<&Task>>,
) {
    for task in tasks {
        let _t = writeln!(
            out,
            "  - {} [{}] {}",
            task.id.display_key(),
            task.status.as_str(),
            task.title
        );
        if let Some(children) = children_by_parent.get(&task.id) {
            for (idx, child) in children.iter().enumerate() {
                let key = TaskId::subtask_key(task.id, idx + 1);
                let _c = writeln!(
                    out,
                    "      * {key} (id {}) [{}] {}",
                    child.id.as_i64(),
                    child.status.as_str(),
                    child.title
                );
            }
        }
    }
}

fn tool_create_milestone<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let title = validate_title(read_required_str(args, "title")?)?;
    let description = match args.get("description") {
        None | Some(Value::Null) => String::new(),
        Some(val) => validate_description(
            val.as_str()
                .ok_or_else(|| String::from("'description' must be a string."))?,
        )?,
    };

    let created = store
        .create_milestone(&NewMilestone {
            project_id: project.id.clone(),
            title,
            description,
        })
        .map_err(|err| err.to_string())?;

    Ok(format!(
        "Created milestone {} — {}.",
        created.id.display_key(),
        created.title
    ))
}

fn tool_update_milestone<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let id = MilestoneId::new(read_positive_i64(args, "milestone_id")?);
    ensure_milestone_belongs_to_project(store, project, id)?;

    let title = match args.get("title") {
        None | Some(Value::Null) => None,
        Some(val) => Some(validate_title(
            val.as_str()
                .ok_or_else(|| String::from("'title' must be a string."))?,
        )?),
    };
    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(val) => {
            Some(validate_description(val.as_str().ok_or_else(|| {
                String::from("'description' must be a string.")
            })?)?)
        }
    };

    let updated = store
        .update_milestone(id, &MilestonePatch { title, description })
        .map_err(|err| err.to_string())?;

    Ok(format!(
        "Updated milestone {} — {}.",
        updated.id.display_key(),
        updated.title
    ))
}

fn tool_delete_milestone<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let id = MilestoneId::new(read_positive_i64(args, "milestone_id")?);
    ensure_milestone_belongs_to_project(store, project, id)?;

    let _deleted = store.delete_milestone(id).map_err(|err| err.to_string())?;
    Ok(format!("Deleted milestone {}.", id.display_key()))
}

fn tool_create_task<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let title = validate_title(read_required_str(args, "title")?)?;
    let description = match args.get("description") {
        None | Some(Value::Null) => String::new(),
        Some(val) => validate_description(
            val.as_str()
                .ok_or_else(|| String::from("'description' must be a string."))?,
        )?,
    };
    let status = match args.get("status") {
        None | Some(Value::Null) => TaskStatus::Recorded,
        Some(val) => parse_status(
            val.as_str()
                .ok_or_else(|| String::from("'status' must be a string."))?,
        )?,
    };
    let milestone_id = match read_field_patch_id(args, "milestone_id")? {
        FieldPatch::Set(id) => Some(MilestoneId::new(id)),
        FieldPatch::Unchanged | FieldPatch::Clear => None,
    };
    let parent_task_id = match read_field_patch_id(args, "parent_task_id")? {
        FieldPatch::Set(id) => Some(TaskId::new(id)),
        FieldPatch::Unchanged | FieldPatch::Clear => None,
    };

    let created = store
        .create_task(&NewTask {
            project_id: project.id.clone(),
            parent_task_id,
            milestone_id,
            title,
            description,
            status,
        })
        .map_err(|err| err.to_string())?;

    let key = format_task_key(store, &created)?;
    Ok(format!(
        "Created task {key} (id {}) [{}] — {}.",
        created.id.as_i64(),
        created.status.as_str(),
        created.title
    ))
}

fn tool_update_task<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let id = TaskId::new(read_positive_i64(args, "task_id")?);
    ensure_task_belongs_to_project(store, project, id)?;

    let title = match args.get("title") {
        None | Some(Value::Null) => None,
        Some(val) => Some(validate_title(
            val.as_str()
                .ok_or_else(|| String::from("'title' must be a string."))?,
        )?),
    };
    let description = match args.get("description") {
        None | Some(Value::Null) => None,
        Some(val) => {
            Some(validate_description(val.as_str().ok_or_else(|| {
                String::from("'description' must be a string.")
            })?)?)
        }
    };
    let status = match args.get("status") {
        None | Some(Value::Null) => None,
        Some(val) => {
            Some(parse_status(val.as_str().ok_or_else(|| {
                String::from("'status' must be a string.")
            })?)?)
        }
    };
    let milestone_id = read_field_patch_id(args, "milestone_id")?.map(MilestoneId::new);
    let parent_task_id = read_field_patch_id(args, "parent_task_id")?.map(TaskId::new);

    let updated = store
        .update_task(
            id,
            &TaskPatch {
                title,
                description,
                status,
                milestone_id,
                parent_task_id,
            },
        )
        .map_err(|err| err.to_string())?;

    let key = format_task_key(store, &updated)?;
    Ok(format!(
        "Updated task {key} (id {}) [{}] — {}.",
        updated.id.as_i64(),
        updated.status.as_str(),
        updated.title
    ))
}

fn tool_delete_task<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let id = TaskId::new(read_positive_i64(args, "task_id")?);
    ensure_task_belongs_to_project(store, project, id)?;

    let _deleted = store.delete_task(id).map_err(|err| err.to_string())?;
    Ok(format!("Deleted task #{}.", id.as_i64()))
}

fn ensure_milestone_belongs_to_project<S, E>(
    store: &S,
    project: &Project,
    id: MilestoneId,
) -> Result<(), String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let board = store
        .load_board(&project.id)
        .map_err(|err| format!("Failed to load board: {err}"))?;
    if board.milestones.iter().any(|milestone| milestone.id == id) {
        Ok(())
    } else {
        Err(format!(
            "Milestone {} was not found in {}.",
            id.display_key(),
            project.name
        ))
    }
}

fn ensure_task_belongs_to_project<S, E>(
    store: &S,
    project: &Project,
    id: TaskId,
) -> Result<(), String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    let board = store
        .load_board(&project.id)
        .map_err(|err| format!("Failed to load board: {err}"))?;
    if board.tasks.iter().any(|task| task.id == id) {
        Ok(())
    } else {
        Err(format!(
            "Task #{} was not found in {}.",
            id.as_i64(),
            project.name
        ))
    }
}

fn format_task_key<S, E>(store: &S, task: &Task) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: BoardStore<Error = E>,
{
    if let Some(parent_id) = task.parent_task_id
        && let Some(rank) = store
            .subtask_rank(parent_id, task.id)
            .map_err(|err| err.to_string())?
    {
        return Ok(TaskId::subtask_key(parent_id, rank));
    }
    Ok(task.id.display_key())
}

fn validate_title(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(String::from("Title cannot be empty."));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(format!(
            "Title must be at most {MAX_TITLE_CHARS} characters."
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_description(raw: &str) -> Result<String, String> {
    if raw.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "Description must be at most {MAX_DESCRIPTION_CHARS} characters."
        ));
    }
    Ok(raw.to_owned())
}

fn parse_status(raw: &str) -> Result<TaskStatus, String> {
    TaskStatus::from_str(raw)
        .map_err(|_| String::from("Status must be one of: recorded, ready, in_progress, done."))
}

fn read_required_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing required string argument '{field}'."))
}

fn read_positive_i64(args: &Value, field: &str) -> Result<i64, String> {
    args.get(field)
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("'{field}' must be a positive integer."))
}

fn read_field_patch_id(args: &Value, field: &str) -> Result<FieldPatch<i64>, String> {
    let Some(raw) = args.get(field) else {
        return Ok(FieldPatch::Unchanged);
    };
    if raw.is_null() {
        return Ok(FieldPatch::Clear);
    }
    raw.as_i64()
        .filter(|value| *value > 0)
        .map(FieldPatch::Set)
        .ok_or_else(|| format!("'{field}' must be a positive integer or null."))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}
