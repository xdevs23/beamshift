// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::Path;

use beamshift_core::goal::{
    Goal, GoalId, GoalStore, MAX_ENTRY_NUMBER_CHARS, MAX_TODO_TITLE_CHARS, TodoAttachment,
    validate_evidence,
};
use beamshift_core::idea::{Idea, IdeaLink, IdeaStore, MAX_IDEA_WORDS_CHARS, NewIdea, NewIdeaLink};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use serde_json::{Value, json};

use crate::ProjectScope;

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "list_goals",
            "description": "List open project goals sorted by priority (P0..P9 then unset), with dependencies, attached TODO entries, and done marks.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "attach_todo",
            "description": "Attach a TODO entry to an open goal using its heading form '#<number> - <title>'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "integer", "minimum": 1, "description": "Per-project goal number (e.g. 2 for G2)." },
                    "todo": { "type": "string", "description": "TODO entry as '#<number> - <title>'." }
                },
                "required": ["goal", "todo"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "detach_todo",
            "description": "Detach a TODO entry from an open goal.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "integer", "minimum": 1, "description": "Per-project goal number (e.g. 2 for G2)." },
                    "todo": { "type": "string", "description": "TODO entry number as '#<number>'." }
                },
                "required": ["goal", "todo"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "mark_goal_done",
            "description": "Mark an open goal done with concise one-line evidence (<= 80 characters).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "integer", "minimum": 1, "description": "Per-project goal number (e.g. 2 for G2)." },
                    "evidence": { "type": "string", "maxLength": 80, "description": "One-line verification evidence (<= 80 chars)." }
                },
                "required": ["goal", "evidence"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "unmark_goal_done",
            "description": "Remove the done mark from an open goal, cascading to any open goals that depend on it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": { "type": "integer", "minimum": 1, "description": "Per-project goal number (e.g. 2 for G2)." }
                },
                "required": ["goal"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "record_idea",
            "description": "Record exact verbatim words linked to a TODO entry, an open goal, or the whole project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entry": { "type": "string", "description": "TODO entry number like '#351.6'." },
                    "goal": { "type": "integer", "minimum": 1, "description": "Open per-project goal number (instead of entry)." },
                    "words": { "type": "string", "description": "Exact verbatim words to record." }
                },
                "required": ["words"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_ideas",
            "description": "Read recorded verbatim ideas for an entry, an open goal, or the project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entry": { "type": "string", "description": "TODO entry number like '#351.6'." },
                    "goal": { "type": "integer", "minimum": 1, "description": "Open per-project goal number (instead of entry)." }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "unlink_ideas",
            "description": "Relink ideas attached to a TODO entry (and its sub-entries) to the project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "entry": { "type": "string", "description": "TODO entry number like '#351.6'." }
                },
                "required": ["entry"],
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
    S: ProjectStore<Error = E> + GoalStore<Error = E> + IdeaStore<Error = E>,
{
    let project = resolve_project(store, scope)?;
    match name {
        "list_goals" => tool_list_goals(store, &project),
        "attach_todo" => tool_attach_todo(store, &project, args),
        "detach_todo" => tool_detach_todo(store, &project, args),
        "mark_goal_done" => tool_mark_goal_done(store, &project, args),
        "unmark_goal_done" => tool_unmark_goal_done(store, &project, args),
        "record_idea" => tool_record_idea(store, &project, args),
        "get_ideas" => tool_get_ideas(store, &project, args),
        "unlink_ideas" => tool_unlink_ideas(store, &project, args),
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

fn resolve_open_goal_by_number<S, E>(
    store: &S,
    project: &Project,
    goal_number: u32,
) -> Result<Goal, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goals = store
        .list_goals(&project.id)
        .map_err(|err| format!("Failed to list goals: {err}"))?;
    goals
        .into_iter()
        .find(|goal| goal.cleared_at.is_none() && goal.number.as_u32() == goal_number)
        .ok_or_else(|| format!("G{goal_number} is not an open goal in {}.", project.name))
}

fn tool_list_goals<S, E>(store: &S, project: &Project) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goals = store
        .list_goals(&project.id)
        .map_err(|err| format!("Failed to read goals: {err}"))?;
    let open: Vec<Goal> = goals
        .into_iter()
        .filter(|goal| goal.cleared_at.is_none())
        .collect();
    if open.is_empty() {
        return Ok(format!("No open goals for {}.", project.name));
    }

    let number_by_id: HashMap<GoalId, u32> = open
        .iter()
        .map(|goal| (goal.id, goal.number.as_u32()))
        .collect();

    let mut out = String::new();
    let _hdr = writeln!(out, "Open goals for {} ({}):", project.name, open.len());
    for goal in &open {
        let mut line = format!("- G{}", goal.number.as_u32());
        if let Some(prio) = goal.priority {
            let _p = write!(line, " [{prio}]");
        }
        if let Some(dep_id) = goal.depends_on_id
            && let Some(dep_num) = number_by_id.get(&dep_id)
        {
            let _d = write!(line, " [after G{dep_num}]");
        }
        if let Some(ev) = goal.done_evidence.as_deref() {
            let _e = write!(line, " [done: {ev}]");
        }
        let _t = write!(line, ": {}", goal.text);
        let _nl = writeln!(out, "{line}");
        for todo in &goal.todos {
            let _td = writeln!(out, "    * {} - {}", todo.entry_number, todo.title);
        }
    }
    Ok(out.trim_end().to_owned())
}

fn tool_attach_todo<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goal_num = read_positive_goal_number(args, "goal")?;
    let raw_todo = read_required_str(args, "todo")?;
    let (entry_number, title) = parse_todo_heading(raw_todo)?;
    let goal = resolve_open_goal_by_number(store, project, goal_num)?;

    let _updated = store
        .attach_todo(
            goal.id,
            &TodoAttachment {
                entry_number: entry_number.clone(),
                title: title.clone(),
            },
        )
        .map_err(|err| err.to_string())?;
    Ok(format!("Attached {entry_number} - {title} to G{goal_num}."))
}

fn tool_detach_todo<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goal_num = read_positive_goal_number(args, "goal")?;
    let raw_todo = read_required_str(args, "todo")?;
    let entry_number = normalize_entry_number(raw_todo)?;
    let goal = resolve_open_goal_by_number(store, project, goal_num)?;

    let _updated = store
        .detach_todo(goal.id, &entry_number)
        .map_err(|err| err.to_string())?;
    Ok(format!("Detached {entry_number} from G{goal_num}."))
}

fn tool_mark_goal_done<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goal_num = read_positive_goal_number(args, "goal")?;
    let raw_ev = read_required_str(args, "evidence")?;
    let evidence = validate_evidence(raw_ev).map_err(|err| err.to_string())?;
    let goal = resolve_open_goal_by_number(store, project, goal_num)?;

    let _updated = store
        .mark_done(goal.id, &evidence)
        .map_err(|err| err.to_string())?;
    Ok(format!("Marked G{goal_num} done with evidence: {evidence}"))
}

fn tool_unmark_goal_done<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E>,
{
    let goal_num = read_positive_goal_number(args, "goal")?;
    let goal = resolve_open_goal_by_number(store, project, goal_num)?;

    let _updated = store.unmark_done(goal.id).map_err(|err| err.to_string())?;
    Ok(format!("Removed done mark from G{goal_num}."))
}

fn tool_record_idea<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E> + IdeaStore<Error = E>,
{
    let words = read_required_str(args, "words")?.trim().to_owned();
    if words.is_empty() {
        return Err(String::from("Idea words cannot be blank."));
    }
    if words.chars().count() > MAX_IDEA_WORDS_CHARS {
        return Err(format!(
            "Idea words must be at most {MAX_IDEA_WORDS_CHARS} characters."
        ));
    }

    let entry_opt = args.get("entry").filter(|val| !val.is_null());
    let goal_opt = args.get("goal").filter(|val| !val.is_null());
    if entry_opt.is_some() && goal_opt.is_some() {
        return Err(String::from("Pass either 'entry' or 'goal', not both."));
    }

    let (link, label) = if let Some(entry_val) = entry_opt {
        let raw = entry_val
            .as_str()
            .ok_or_else(|| String::from("'entry' must be a string like '#351.6'."))?;
        let normalized = normalize_entry_number(raw)?;
        (
            NewIdeaLink::Entry {
                entry_number: normalized.clone(),
            },
            normalized,
        )
    } else if goal_opt.is_some() {
        let goal_num = read_positive_goal_number(args, "goal")?;
        let goal = resolve_open_goal_by_number(store, project, goal_num)?;
        (
            NewIdeaLink::Goal { goal_id: goal.id },
            format!("G{goal_num}"),
        )
    } else {
        (NewIdeaLink::Project, String::from("project"))
    };

    let _created = store
        .create_idea(&NewIdea {
            project_id: project.id.clone(),
            link,
            words,
        })
        .map_err(|err| err.to_string())?;
    Ok(format!("Recorded verbatim idea for {label}."))
}

fn tool_get_ideas<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: GoalStore<Error = E> + IdeaStore<Error = E>,
{
    let entry_opt = args.get("entry").filter(|val| !val.is_null());
    let goal_opt = args.get("goal").filter(|val| !val.is_null());
    if entry_opt.is_some() && goal_opt.is_some() {
        return Err(String::from("Pass either 'entry' or 'goal', not both."));
    }

    let all_ideas = store
        .list_ideas(&project.id)
        .map_err(|err| format!("Failed to read ideas: {err}"))?;

    let (scope_label, filtered): (String, Vec<Idea>) = if let Some(entry_val) = entry_opt {
        let raw = entry_val
            .as_str()
            .ok_or_else(|| String::from("'entry' must be a string like '#351.6'."))?;
        let entry = normalize_entry_number(raw)?;
        let open_goals = store
            .list_goals(&project.id)
            .map_err(|err| format!("Failed to read goals: {err}"))?;
        let matching_goal_ids: HashSet<GoalId> = open_goals
            .into_iter()
            .filter(|goal| {
                goal.cleared_at.is_none()
                    && goal
                        .todos
                        .iter()
                        .any(|todo| is_entry_at_or_under(&entry, &todo.entry_number))
            })
            .map(|goal| goal.id)
            .collect();
        let kept = all_ideas
            .into_iter()
            .filter(|idea| match &idea.link {
                IdeaLink::Entry { entry_number } => is_entry_at_or_under(&entry, entry_number),
                IdeaLink::Goal { goal_id, .. } => matching_goal_ids.contains(goal_id),
                IdeaLink::Project { .. } => true,
            })
            .collect();
        (entry, kept)
    } else if goal_opt.is_some() {
        let goal_num = read_positive_goal_number(args, "goal")?;
        let goal = resolve_open_goal_by_number(store, project, goal_num)?;
        let kept = all_ideas
            .into_iter()
            .filter(|idea| match &idea.link {
                IdeaLink::Goal { goal_id, .. } => *goal_id == goal.id,
                IdeaLink::Project { .. } => true,
                IdeaLink::Entry { .. } => false,
            })
            .collect();
        (format!("G{goal_num}"), kept)
    } else {
        (project.name.clone(), all_ideas)
    };

    if filtered.is_empty() {
        return Ok(format!("No recorded ideas for {scope_label}."));
    }

    let mut out = String::new();
    let _hdr = writeln!(out, "Ideas for {scope_label} ({}):", filtered.len());
    for idea in &filtered {
        let badge = format_idea_link(&idea.link);
        let _row = writeln!(out, "- [{badge}] {}", idea.words);
    }
    Ok(out.trim_end().to_owned())
}

fn tool_unlink_ideas<S, E>(store: &S, project: &Project, args: &Value) -> Result<String, String>
where
    E: Error + Send + Sync + 'static,
    S: IdeaStore<Error = E>,
{
    let raw_entry = read_required_str(args, "entry")?;
    let entry = normalize_entry_number(raw_entry)?;
    let count = store
        .unlink_entry_ideas(&project.id, &entry)
        .map_err(|err| err.to_string())?;
    Ok(format!("Relinked {count} idea(s) from {entry} to project."))
}

fn format_idea_link(link: &IdeaLink) -> String {
    match link {
        IdeaLink::Entry { entry_number } => entry_number.clone(),
        IdeaLink::Goal {
            goal_id,
            goal_number,
            ..
        } => goal_number.map_or_else(|| format!("goal {}", goal_id.as_i64()), |n| format!("G{n}")),
        IdeaLink::Project {
            was_for_label: Some(label),
            ..
        } => format!("Project (was {label})"),
        IdeaLink::Project {
            was_for_label: None,
            ..
        } => String::from("Project"),
    }
}

fn read_required_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing required string argument '{field}'."))
}

fn read_positive_goal_number(args: &Value, field: &str) -> Result<u32, String> {
    let raw = args
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("'{field}' must be a positive integer goal number (e.g. 1)."))?;
    let num = u32::try_from(raw)
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| format!("'{field}' must be a positive integer goal number."))?;
    Ok(num)
}

fn parse_todo_heading(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    let Some((raw_num, raw_title)) = trimmed.split_once(" - ") else {
        return Err(String::from(
            "Give the TODO entry as '#<number> - <title>'.",
        ));
    };
    let entry_number = normalize_entry_number(raw_num)?;
    let title = raw_title.trim();
    if title.is_empty() {
        return Err(String::from("TODO entry title cannot be empty."));
    }
    if title.chars().count() > MAX_TODO_TITLE_CHARS {
        return Err(format!(
            "TODO entry title must be at most {MAX_TODO_TITLE_CHARS} characters."
        ));
    }
    Ok((entry_number, title.to_owned()))
}

fn normalize_entry_number(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let valid = !digits.is_empty()
        && digits.len() <= MAX_ENTRY_NUMBER_CHARS
        && digits
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if !valid {
        return Err(String::from(
            "Entry number must look like '#351' or '#351.6'.",
        ));
    }
    Ok(format!("#{digits}"))
}

fn is_entry_at_or_under(entry: &str, ancestor: &str) -> bool {
    entry == ancestor
        || entry
            .strip_prefix(ancestor)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}
