// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_harness::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    ImportedSessionVmRule, MAX_DISCOVERY_SCAN_BYTES, MAX_IMPORT_THINKING_CHARS,
    MAX_IMPORT_TOOL_INPUT_CHARS, MAX_IMPORT_TOOL_OUTPUT_CHARS, MAX_PREVIEW_TURN_CHARS,
    MAX_TRANSCRIPT_TAIL_BYTES, TerminalSessionDiscoveryEnv, TerminalSessionError,
    TerminalSessionImportBlock, TerminalSessionOrigin, TerminalSessionPreviewRole,
    TerminalSessionPreviewTurn, TerminalSessionStore, TerminalSessionTranscript,
    agentic_vm_project_state_dir, bound_import_tool_meta, bound_tool_input_str,
    canonical_project_targets, copy_confined_file, deduplicate_and_sort_sessions,
    derive_title_from_prompt, file_modified_ms, is_valid_session_id, keep_recent_import_blocks,
    keep_recent_turns, parse_effort_token, parse_json_timestamp_ms, path_matches_targets,
    read_bounded_head_and_tail_lines, resolve_confined_dir, resolve_confined_regular_file,
    sanitize_preview_text, serialize_bounded_tool_input,
};
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;
use walkdir::WalkDir;

use crate::CODEX_DESCRIPTOR;

const MAX_SESSION_WALK_DEPTH: usize = 6;

pub(crate) struct CodexTerminalSessionStore;

pub(crate) static CODEX_TERMINAL_SESSION_STORE: CodexTerminalSessionStore =
    CodexTerminalSessionStore;

impl TerminalSessionStore for CodexTerminalSessionStore {
    fn discover_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<DiscoveredTerminalSession> {
        discover_codex_terminal_sessions(project_paths, env)
    }

    fn find_session(
        &self,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        find_codex_terminal_session(project_paths, session_id, env)
    }

    fn read_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        read_codex_terminal_transcript(session)
    }

    fn prepare_imported_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        prepare_codex_imported_fork(session, conversation_session_dir)
    }

    fn imported_vm_mount(
        &self,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        codex_imported_session_vm_mount(request)
    }

    fn allowed_source_roots(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        codex_store_roots(&canonical_project_targets(project_paths), env)
            .into_iter()
            .map(|(root, _)| root)
            .collect()
    }
}

fn effective_codex_home(env: &TerminalSessionDiscoveryEnv) -> Option<PathBuf> {
    env.var_path("CODEX_HOME")
        .or_else(|| env.home_dir.as_ref().map(|home| home.join(".codex")))
}

fn codex_store_roots(
    targets: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<(PathBuf, TerminalSessionOrigin)> {
    let mut roots: Vec<(PathBuf, TerminalSessionOrigin)> = Vec::new();
    let mut seen_roots = HashSet::new();

    if let Some(state_home) = env.effective_xdg_state_home() {
        for target in targets {
            if let Some(state_dir) = agentic_vm_project_state_dir(&state_home, "codex", target)
                && seen_roots.insert(state_dir.clone())
            {
                roots.push((state_dir, TerminalSessionOrigin::AgenticVmProjectState));
            }
        }
    }
    if let Some(codex_home) = effective_codex_home(env)
        && seen_roots.insert(codex_home.clone())
    {
        roots.push((codex_home, TerminalSessionOrigin::HostStore));
    }
    roots
}

#[derive(Deserialize)]
struct CodexRolloutLine {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default)]
    payload: Option<Value>,
}

#[derive(Deserialize)]
struct CodexSessionMetaPayload {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default)]
    git: Option<CodexGitMeta>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

#[derive(Deserialize)]
struct CodexGitMeta {
    #[serde(default)]
    branch: Option<String>,
}

#[derive(Deserialize)]
struct CodexTurnContextPayload {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

#[derive(Deserialize)]
struct CodexResponseItemPayload {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    summary: Option<Value>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<Value>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    action: Option<Value>,
    #[serde(default)]
    command: Option<Value>,
    #[serde(default)]
    output: Option<Value>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    is_error: Option<bool>,
}

#[derive(Deserialize)]
struct CodexTextItem {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct CodexToolOutputEnvelope {
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    metadata: Option<CodexToolOutputMetadata>,
}

#[derive(Deserialize)]
struct CodexToolOutputMetadata {
    #[serde(default)]
    exit_code: Option<i64>,
}

#[derive(Deserialize)]
struct CodexEventMsgPayload {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Default)]
struct ParsedCodexRollout {
    session_id: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffortLevel>,
    last_timestamp_ms: Option<i64>,
    response_turns: Vec<TerminalSessionPreviewTurn>,
    event_turns: Vec<TerminalSessionPreviewTurn>,
    response_blocks: Vec<TerminalSessionImportBlock>,
    event_blocks: Vec<TerminalSessionImportBlock>,
    truncated: bool,
}

impl ParsedCodexRollout {
    fn into_turns_and_blocks(
        self,
    ) -> (
        Vec<TerminalSessionPreviewTurn>,
        Vec<TerminalSessionImportBlock>,
        bool,
    ) {
        let has_event_user = self
            .event_turns
            .iter()
            .any(|turn| turn.role == TerminalSessionPreviewRole::User);
        if has_event_user {
            (self.event_turns, self.event_blocks, self.truncated)
        } else if !self.response_turns.is_empty() || !self.response_blocks.is_empty() {
            (self.response_turns, self.response_blocks, self.truncated)
        } else {
            (self.event_turns, self.event_blocks, self.truncated)
        }
    }
}

#[must_use]
pub(crate) fn discover_codex_terminal_sessions(
    project_paths: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<DiscoveredTerminalSession> {
    let Ok(harness_id) = CODEX_DESCRIPTOR.harness_id() else {
        return Vec::new();
    };
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return Vec::new();
    }

    let mut sessions = Vec::new();
    for (root, origin) in codex_store_roots(&targets, env) {
        sessions.extend(scan_codex_root(&harness_id, &root, origin, &targets, None));
    }
    deduplicate_and_sort_sessions(sessions)
}

#[must_use]
pub(crate) fn find_codex_terminal_session(
    project_paths: &[PathBuf],
    session_id: &str,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let harness_id = CODEX_DESCRIPTOR.harness_id().ok()?;
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return None;
    }

    let mut matches = Vec::new();
    for (root, origin) in codex_store_roots(&targets, env) {
        matches.extend(scan_codex_root(
            &harness_id,
            &root,
            origin,
            &targets,
            Some(session_id),
        ));
    }
    deduplicate_and_sort_sessions(matches).into_iter().next()
}

fn scan_codex_root(
    harness: &HarnessId,
    root: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
    target_session_id: Option<&str>,
) -> Vec<DiscoveredTerminalSession> {
    let Some(safe_root) = resolve_confined_dir(root, root) else {
        return Vec::new();
    };
    let sessions_dir = safe_root.join("sessions");
    let Some(safe_sessions_dir) = resolve_confined_dir(&safe_root, &sessions_dir) else {
        return Vec::new();
    };

    let mut matching_name_files = Vec::new();
    let mut other_files = Vec::new();

    for entry in WalkDir::new(&safe_sessions_dir)
        .follow_links(false)
        .max_depth(MAX_SESSION_WALK_DEPTH)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(needle) = target_session_id
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(needle))
        {
            matching_name_files.push(path.to_path_buf());
        } else {
            other_files.push(path.to_path_buf());
        }
    }

    let mut out = Vec::new();
    for path in matching_name_files {
        if let Some(session) = parse_codex_rollout_candidate(
            harness,
            &safe_root,
            &safe_sessions_dir,
            origin,
            targets,
            &path,
        ) && target_session_id.is_none_or(|wanted| session.session_id == wanted)
        {
            out.push(session);
        }
    }
    if target_session_id.is_some() && !out.is_empty() {
        return out;
    }
    for path in other_files {
        if let Some(session) = parse_codex_rollout_candidate(
            harness,
            &safe_root,
            &safe_sessions_dir,
            origin,
            targets,
            &path,
        ) && target_session_id.is_none_or(|wanted| session.session_id == wanted)
        {
            out.push(session);
            if target_session_id.is_some() {
                break;
            }
        }
    }
    out
}

fn parse_codex_rollout_candidate(
    harness: &HarnessId,
    safe_root: &Path,
    safe_sessions_dir: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
    path: &Path,
) -> Option<DiscoveredTerminalSession> {
    let safe_file = resolve_confined_regular_file(safe_sessions_dir, path)?;
    let parsed = match parse_codex_rollout_file(&safe_file) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(path = %safe_file.display(), error = %err, "failed to parse Codex rollout during scan");
            return None;
        }
    };
    if origin == TerminalSessionOrigin::HostStore {
        let matches = parsed
            .cwd
            .as_deref()
            .is_some_and(|cwd| path_matches_targets(cwd, targets));
        if !matches {
            return None;
        }
    }
    let session_id = parsed
        .session_id
        .as_deref()
        .filter(|id| is_valid_session_id(id))
        .map(str::to_owned)?;
    let cwd = parsed.cwd.clone();
    let git_branch = parsed.git_branch.clone();
    let model = parsed.model.clone();
    let reasoning_effort = parsed.reasoning_effort;
    let updated_at_ms = parsed
        .last_timestamp_ms
        .or_else(|| file_modified_ms(&safe_file));
    let (turns, _, _) = parsed.into_turns_and_blocks();
    if turns.is_empty() {
        return None;
    }
    let title = turns
        .iter()
        .find(|turn| turn.role == TerminalSessionPreviewRole::User)
        .and_then(|turn| derive_title_from_prompt(&turn.text));
    let turn_count = u32::try_from(turns.len()).unwrap_or(u32::MAX);
    Some(DiscoveredTerminalSession {
        harness: harness.clone(),
        session_id,
        title,
        model,
        reasoning_effort,
        git_branch,
        cwd,
        updated_at_ms,
        turn_count,
        source_root: safe_root.to_path_buf(),
        source_file: Some(safe_file),
        origin,
    })
}

fn parse_codex_rollout_file(path: &Path) -> Result<ParsedCodexRollout, std::io::Error> {
    let (lines, truncated) = read_bounded_head_and_tail_lines(
        path,
        MAX_DISCOVERY_SCAN_BYTES / 8,
        MAX_TRANSCRIPT_TAIL_BYTES,
    )?;
    let mut parsed = ParsedCodexRollout {
        truncated,
        ..ParsedCodexRollout::default()
    };
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<CodexRolloutLine>(trimmed) else {
            continue;
        };
        let line_ts = entry.timestamp.as_ref().and_then(parse_json_timestamp_ms);
        if let Some(ts_ms) = line_ts {
            parsed.last_timestamp_ms = Some(
                parsed
                    .last_timestamp_ms
                    .map_or(ts_ms, |prev| prev.max(ts_ms)),
            );
        }
        let Some(payload) = entry.payload else {
            continue;
        };
        match entry.kind.as_deref() {
            Some("session_meta") => apply_session_meta(&mut parsed, payload),
            Some("turn_context") => apply_turn_context(&mut parsed, payload),
            Some("response_item") => apply_response_item(&mut parsed, payload, line_ts),
            Some("event_msg") => apply_event_msg(&mut parsed, payload, line_ts),
            _ => {}
        }
    }
    Ok(parsed)
}

fn apply_session_meta(parsed: &mut ParsedCodexRollout, payload: Value) {
    let Ok(meta) = serde_json::from_value::<CodexSessionMetaPayload>(payload) else {
        return;
    };
    if let Some(id) = meta
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| is_valid_session_id(id))
    {
        parsed.session_id = Some(id.to_owned());
    }
    if let Some(cwd) = meta.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        parsed.cwd = Some(cwd.to_owned());
    }
    if let Some(branch) = meta
        .git
        .and_then(|git| git.branch)
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && *branch != "HEAD")
    {
        parsed.git_branch = Some(branch.to_owned());
    }
    if let Some(model) = meta
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        && parsed.model.is_none()
    {
        parsed.model = Some(model.to_owned());
    }
    if parsed.reasoning_effort.is_none()
        && let Some(effort) = meta
            .effort
            .as_deref()
            .or(meta.reasoning_effort.as_deref())
            .and_then(parse_effort_token)
    {
        parsed.reasoning_effort = Some(effort);
    }
    if let Some(ts_ms) = meta.timestamp.as_ref().and_then(parse_json_timestamp_ms) {
        parsed.last_timestamp_ms = Some(
            parsed
                .last_timestamp_ms
                .map_or(ts_ms, |prev| prev.max(ts_ms)),
        );
    }
}

fn apply_turn_context(parsed: &mut ParsedCodexRollout, payload: Value) {
    let Ok(ctx) = serde_json::from_value::<CodexTurnContextPayload>(payload) else {
        return;
    };
    if let Some(cwd) = ctx.cwd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        parsed.cwd = Some(cwd.to_owned());
    }
    if let Some(model) = ctx
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        parsed.model = Some(model.to_owned());
    }
    if let Some(effort) = ctx
        .effort
        .as_deref()
        .or(ctx.reasoning_effort.as_deref())
        .and_then(parse_effort_token)
    {
        parsed.reasoning_effort = Some(effort);
    }
}

fn is_injected_codex_context(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context")
        || trimmed.starts_with("<INSTRUCTIONS")
        || trimmed.starts_with("<AGENTS")
        || trimmed.starts_with("<user_instructions")
        || trimmed.starts_with("<permissions instructions")
        || trimmed.starts_with("# AGENTS.md instructions")
}

fn apply_response_item(parsed: &mut ParsedCodexRollout, payload: Value, ts: Option<i64>) {
    let Ok(item) = serde_json::from_value::<CodexResponseItemPayload>(payload) else {
        return;
    };
    match item.kind.as_deref() {
        Some("message") => apply_codex_response_message(parsed, &item, ts),
        Some("reasoning") => apply_codex_reasoning(parsed, &item),
        Some("function_call" | "custom_tool_call") => apply_codex_tool_call(parsed, &item),
        Some("local_shell_call") => apply_codex_local_shell_call(parsed, &item),
        Some("function_call_output" | "custom_tool_call_output") => {
            apply_codex_tool_output(parsed, &item);
        }
        _ => {}
    }
}

fn apply_codex_response_message(
    parsed: &mut ParsedCodexRollout,
    item: &CodexResponseItemPayload,
    ts: Option<i64>,
) {
    let role = match item.role.as_deref() {
        Some("user") => TerminalSessionPreviewRole::User,
        Some("assistant") => TerminalSessionPreviewRole::Assistant,
        _ => return,
    };
    let Some(content) = item.content.as_ref() else {
        return;
    };
    let text = extract_codex_content(content);
    if role == TerminalSessionPreviewRole::User && is_injected_codex_context(&text) {
        return;
    }
    let clean = sanitize_preview_text(&text, MAX_PREVIEW_TURN_CHARS);
    if clean.is_empty() {
        return;
    }
    let block = match role {
        TerminalSessionPreviewRole::User => TerminalSessionImportBlock::UserText {
            content: clean.clone(),
        },
        TerminalSessionPreviewRole::Assistant => TerminalSessionImportBlock::AssistantText {
            content: clean.clone(),
        },
    };
    parsed.response_blocks.push(block);
    parsed.response_turns.push(TerminalSessionPreviewTurn {
        role,
        text: clean,
        timestamp_ms: ts,
    });
}

fn apply_codex_reasoning(parsed: &mut ParsedCodexRollout, item: &CodexResponseItemPayload) {
    let mut parts = Vec::new();
    if let Some(summary) = item.summary.as_ref() {
        let text = extract_codex_reasoning_text(summary);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    if let Some(content) = item.content.as_ref() {
        let text = extract_codex_reasoning_text(content);
        if !text.is_empty() && !parts.iter().any(|existing| existing == &text) {
            parts.push(text);
        }
    }
    let clean = sanitize_preview_text(&parts.join("\n"), MAX_IMPORT_THINKING_CHARS);
    if clean.is_empty() {
        return;
    }
    let block = TerminalSessionImportBlock::Thinking { content: clean };
    parsed.response_blocks.push(block.clone());
    parsed.event_blocks.push(block);
}

fn apply_codex_tool_call(parsed: &mut ParsedCodexRollout, item: &CodexResponseItemPayload) {
    let Some(call_id) = item
        .call_id
        .as_deref()
        .or(item.id.as_deref())
        .and_then(bound_import_tool_meta)
    else {
        return;
    };
    let Some(name) = item.name.as_deref().and_then(bound_import_tool_meta) else {
        return;
    };
    let input = match item.arguments.as_ref().or(item.input.as_ref()) {
        Some(Value::String(raw)) => bound_tool_input_str(raw, MAX_IMPORT_TOOL_INPUT_CHARS),
        Some(other) => serialize_bounded_tool_input(other, MAX_IMPORT_TOOL_INPUT_CHARS),
        None => String::from("{}"),
    };
    let block = TerminalSessionImportBlock::ToolCall {
        call_id,
        name,
        input,
    };
    parsed.response_blocks.push(block.clone());
    parsed.event_blocks.push(block);
}

fn format_codex_command_value(value: &Value) -> Value {
    if let Value::Array(parts) = value {
        let joined: Vec<&str> = parts
            .iter()
            .filter_map(Value::as_str)
            .filter(|part| !part.is_empty())
            .collect();
        if !joined.is_empty() {
            return Value::String(joined.join(" "));
        }
    }
    value.clone()
}

fn apply_codex_local_shell_call(parsed: &mut ParsedCodexRollout, item: &CodexResponseItemPayload) {
    let Some(call_id) = item
        .call_id
        .as_deref()
        .or(item.id.as_deref())
        .and_then(bound_import_tool_meta)
    else {
        return;
    };
    let name = item
        .name
        .as_deref()
        .and_then(bound_import_tool_meta)
        .unwrap_or_else(|| String::from("local_shell"));
    let input = if let Some(action) = item.action.as_ref() {
        let normalized = match action {
            Value::Object(map) => {
                let mut cloned = map.clone();
                if let Some(cmd_val) = cloned.get("command").cloned() {
                    drop(cloned.insert(
                        String::from("command"),
                        format_codex_command_value(&cmd_val),
                    ));
                }
                Value::Object(cloned)
            }
            other => other.clone(),
        };
        serialize_bounded_tool_input(&normalized, MAX_IMPORT_TOOL_INPUT_CHARS)
    } else if let Some(cmd_val) = item.command.as_ref() {
        let mut obj = serde_json::Map::new();
        drop(obj.insert(String::from("command"), format_codex_command_value(cmd_val)));
        serialize_bounded_tool_input(&Value::Object(obj), MAX_IMPORT_TOOL_INPUT_CHARS)
    } else {
        match item.arguments.as_ref().or(item.input.as_ref()) {
            Some(Value::String(raw)) => bound_tool_input_str(raw, MAX_IMPORT_TOOL_INPUT_CHARS),
            Some(other) => serialize_bounded_tool_input(other, MAX_IMPORT_TOOL_INPUT_CHARS),
            None => String::from("{}"),
        }
    };
    let block = TerminalSessionImportBlock::ToolCall {
        call_id,
        name,
        input,
    };
    parsed.response_blocks.push(block.clone());
    parsed.event_blocks.push(block);
}

fn apply_codex_tool_output(parsed: &mut ParsedCodexRollout, item: &CodexResponseItemPayload) {
    let Some(call_id) = item.call_id.as_deref().and_then(bound_import_tool_meta) else {
        return;
    };
    let (raw_output, envelope_error) = extract_codex_tool_output(item.output.as_ref());
    let status_error = item.status.as_deref().is_some_and(|status| {
        status.eq_ignore_ascii_case("error") || status.eq_ignore_ascii_case("failed")
    });
    let text_error = has_nonzero_exit_code_header(&raw_output);
    let is_error = item.is_error == Some(true) || status_error || envelope_error || text_error;
    let sanitized = sanitize_preview_text(&raw_output, MAX_IMPORT_TOOL_OUTPUT_CHARS);

    let block = if is_error {
        let message = if sanitized.is_empty() {
            String::from("Tool execution failed")
        } else {
            sanitized
        };
        TerminalSessionImportBlock::ToolError { call_id, message }
    } else {
        TerminalSessionImportBlock::ToolResult {
            call_id,
            content: sanitized,
        }
    };
    parsed.response_blocks.push(block.clone());
    parsed.event_blocks.push(block);
}

fn extract_codex_reasoning_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(text) = item.as_str() {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                    continue;
                }
                let Ok(parsed_item) = serde_json::from_value::<CodexTextItem>(item.clone()) else {
                    continue;
                };
                if let Some(text) = parsed_item.text.as_deref() {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

fn extract_codex_tool_output(value: Option<&Value>) -> (String, bool) {
    let Some(val) = value else {
        return (String::new(), false);
    };
    match val {
        Value::String(raw) => {
            if let Ok(envelope) = serde_json::from_str::<CodexToolOutputEnvelope>(raw)
                && (envelope.output.is_some() || envelope.metadata.is_some())
            {
                let is_err = envelope
                    .metadata
                    .and_then(|meta| meta.exit_code)
                    .is_some_and(|code| code != 0);
                return (envelope.output.unwrap_or_default(), is_err);
            }
            (raw.clone(), false)
        }
        Value::Array(_) => (extract_codex_reasoning_text(val), false),
        other => (serde_json::to_string(other).unwrap_or_default(), false),
    }
}

fn has_nonzero_exit_code_header(text: &str) -> bool {
    let Some(first_line) = text.lines().next().map(str::trim) else {
        return false;
    };
    let rest = first_line
        .strip_prefix("Exit code:")
        .or_else(|| first_line.strip_prefix("Process exited with code "));
    let Some(code_str) = rest.map(str::trim) else {
        return false;
    };
    let digits = code_str
        .split(|ch: char| !ch.is_ascii_digit() && ch != '-')
        .next()
        .unwrap_or("");
    digits.parse::<i64>().is_ok_and(|code| code != 0)
}

fn apply_event_msg(parsed: &mut ParsedCodexRollout, payload: Value, ts: Option<i64>) {
    let Ok(event) = serde_json::from_value::<CodexEventMsgPayload>(payload) else {
        return;
    };
    let role = match event.kind.as_deref() {
        Some("user_message") => TerminalSessionPreviewRole::User,
        Some("agent_message") => TerminalSessionPreviewRole::Assistant,
        _ => return,
    };
    let Some(raw_text) = event.message.as_deref().or(event.text.as_deref()) else {
        return;
    };
    if role == TerminalSessionPreviewRole::User && is_injected_codex_context(raw_text) {
        return;
    }
    let clean = sanitize_preview_text(raw_text, MAX_PREVIEW_TURN_CHARS);
    if clean.is_empty() {
        return;
    }
    let block = match role {
        TerminalSessionPreviewRole::User => TerminalSessionImportBlock::UserText {
            content: clean.clone(),
        },
        TerminalSessionPreviewRole::Assistant => TerminalSessionImportBlock::AssistantText {
            content: clean.clone(),
        },
    };
    parsed.event_blocks.push(block);
    parsed.event_turns.push(TerminalSessionPreviewTurn {
        role,
        text: clean,
        timestamp_ms: ts,
    });
}

fn extract_codex_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let Ok(parsed_item) = serde_json::from_value::<CodexTextItem>(item.clone()) else {
                    continue;
                };
                if let Some(kind) = parsed_item.kind.as_deref()
                    && !matches!(kind, "input_text" | "output_text" | "text")
                {
                    continue;
                }
                if let Some(text) = parsed_item.text.as_deref() {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

pub(crate) fn read_codex_terminal_transcript(
    session: &DiscoveredTerminalSession,
) -> Result<TerminalSessionTranscript, TerminalSessionError> {
    let Some(source_file) = session.source_file.as_deref() else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let sessions_root = session.source_root.join("sessions");
    let Some(safe_file) = resolve_confined_regular_file(&sessions_root, source_file) else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let parsed =
        parse_codex_rollout_file(&safe_file).map_err(|source| TerminalSessionError::Io {
            context: "read Codex rollout transcript",
            source,
        })?;
    let parsed_model = parsed.model.clone();
    let parsed_effort = parsed.reasoning_effort;
    let (raw_turns, raw_blocks, base_truncated) = parsed.into_turns_and_blocks();
    let (turns, turns_truncated) = keep_recent_turns(raw_turns, base_truncated);
    let (blocks, blocks_truncated) = keep_recent_import_blocks(raw_blocks, base_truncated);
    let mut enriched = session.clone();
    if enriched.model.is_none() {
        enriched.model = parsed_model;
    }
    if enriched.reasoning_effort.is_none() {
        enriched.reasoning_effort = parsed_effort;
    }
    Ok(TerminalSessionTranscript {
        session: enriched,
        turns,
        blocks,
        truncated: turns_truncated || blocks_truncated,
    })
}

pub(crate) fn prepare_codex_imported_fork(
    session: &DiscoveredTerminalSession,
    conversation_session_dir: &Path,
) -> Result<PathBuf, TerminalSessionError> {
    if !is_valid_session_id(&session.session_id) {
        return Err(TerminalSessionError::InvalidSessionId);
    }
    let Some(source_file) = session.source_file.as_deref() else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let sessions_src_root = session.source_root.join("sessions");
    let safe_src =
        resolve_confined_regular_file(&sessions_src_root, source_file).ok_or_else(|| {
            TerminalSessionError::MissingSourceFile {
                session_id: session.session_id.clone(),
            }
        })?;
    let canon_sessions_root =
        fs::canonicalize(&sessions_src_root).map_err(|source| TerminalSessionError::Io {
            context: "canonicalize Codex sessions root",
            source,
        })?;
    let rel_path = safe_src
        .strip_prefix(&canon_sessions_root)
        .map_err(|_| TerminalSessionError::InvalidRelativePath)?;
    let target_root = conversation_session_dir.join("codex-import");
    let dst_sessions_root = target_root.join("sessions");
    copy_confined_file(&canon_sessions_root, rel_path, &dst_sessions_root, rel_path)?;
    Ok(target_root)
}

fn find_codex_rollout_rel_for_session(
    safe_sessions_dir: &Path,
    session_id: &str,
) -> Option<(PathBuf, PathBuf)> {
    let mut matching_name = Vec::new();
    let mut fallback = Vec::new();
    for entry in WalkDir::new(safe_sessions_dir)
        .follow_links(false)
        .max_depth(MAX_SESSION_WALK_DEPTH)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(session_id))
        {
            matching_name.push(path.to_path_buf());
        } else {
            fallback.push(path.to_path_buf());
        }
    }
    let canon_root = fs::canonicalize(safe_sessions_dir).ok()?;
    for path in matching_name.into_iter().chain(fallback) {
        let Some(safe_file) = resolve_confined_regular_file(safe_sessions_dir, &path) else {
            continue;
        };
        let Ok(parsed) = parse_codex_rollout_file(&safe_file) else {
            continue;
        };
        if parsed.session_id.as_deref() == Some(session_id) {
            let rel = safe_file.strip_prefix(&canon_root).ok()?.to_path_buf();
            return Some((rel, safe_file));
        }
    }
    None
}

fn paths_match_canonical(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[must_use]
pub(crate) fn codex_imported_session_vm_mount(
    request: &ImportedSessionVmMountRequest<'_>,
) -> Option<ImportedSessionVmMount> {
    if !is_valid_session_id(request.session_id) {
        return None;
    }
    let safe_root = resolve_confined_dir(request.source_root, request.source_root)?;
    let safe_sessions_dir = resolve_confined_dir(&safe_root, &safe_root.join("sessions"))?;

    let vm_codex_state_dir = request
        .env
        .effective_xdg_state_home()
        .and_then(|state_home| {
            let effective_project = fs::canonicalize(request.coding_project_dir)
                .unwrap_or_else(|_| request.coding_project_dir.to_path_buf());
            agentic_vm_project_state_dir(&state_home, "codex", &effective_project)
        });

    let is_host_store = effective_codex_home(request.env)
        .is_some_and(|host_home| paths_match_canonical(&safe_root, &host_home));

    if is_host_store {
        let codex_vm_ns = vm_codex_state_dir?;
        let (rel_rollout, safe_rollout) =
            find_codex_rollout_rel_for_session(&safe_sessions_dir, request.session_id)?;
        return Some(ImportedSessionVmMount::RwRules(vec![
            ImportedSessionVmRule {
                namespace_dst: codex_vm_ns.join("sessions").join(rel_rollout),
                host_src: safe_rollout,
            },
        ]));
    }

    if vm_codex_state_dir
        .as_deref()
        .is_some_and(|state_dir| paths_match_canonical(&safe_root, state_dir))
    {
        return None;
    }

    Some(ImportedSessionVmMount::RwShare {
        host_src: safe_sessions_dir,
        guest_dst: PathBuf::from("/root/.codex/sessions"),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::ReasoningEffortLevel;
    use beamshift_harness::{
        ImportedSessionVmMount, ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv,
        TerminalSessionImportBlock, TerminalSessionOrigin, TerminalSessionPreviewRole,
        agentic_vm_project_state_dir,
    };
    use uuid::Uuid;

    use super::{
        codex_imported_session_vm_mount, discover_codex_terminal_sessions,
        find_codex_terminal_session, prepare_codex_imported_fork, read_codex_terminal_transcript,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    fn seed_codex_fixture(
        root: &std::path::Path,
    ) -> Result<(PathBuf, PathBuf, PathBuf, TerminalSessionDiscoveryEnv), Box<dyn std::error::Error>>
    {
        let state_home = root.join("state");
        let codex_home = root.join("codex-home");
        let project = root.join("workspace/demo");
        let other = root.join("workspace/other");
        let vm_workspace = root.join("vm-ws/conv-1");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&other)?;
        fs::create_dir_all(&vm_workspace)?;

        let vm_state =
            agentic_vm_project_state_dir(&state_home, "codex", &project).ok_or("state dir")?;
        let vm_day_dir = vm_state.join("sessions/2026/12/21");
        fs::create_dir_all(&vm_day_dir)?;
        fs::write(
            vm_day_dir.join("rollout-2026-12-21T09-00-00-thread-vm-1.jsonl"),
            format!(
                concat!(
                    "not json\n",
                    "{{\"timestamp\":\"2026-12-21T09:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-vm-1\",\"cwd\":\"{}\",\"model_provider\":\"openai\",\"git\":{{\"branch\":\"feat/codex\"}}}}}}\n",
                    "{{\"timestamp\":\"2026-12-21T09:00:01Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"<environment_context><cwd>/demo</cwd></environment_context>\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-21T09:00:02Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Audit SQLite WAL checkpoints\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-21T09:00:05Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Passive checkpoints stayed under 4ms.\"}}]}}}}\n"
                ),
                project.display()
            ),
        )?;

        let host_day_dir = codex_home.join("sessions/2026/12/20");
        fs::create_dir_all(&host_day_dir)?;
        fs::write(
            host_day_dir.join("rollout-thread-host-match.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"2026-12-20T12:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-host-match\",\"cwd\":\"{}\",\"model_provider\":\"openai\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-20T12:00:30Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"<INSTRUCTIONS>Boilerplate</INSTRUCTIONS>\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-20T12:01:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Host matching prompt\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-20T12:02:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"Host reply\"}}}}\n"
                ),
                project.display()
            ),
        )?;
        fs::write(
            host_day_dir.join("rollout-other.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"2026-12-20T13:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-host-other\",\"cwd\":\"{}\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-20T13:01:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Other project prompt\"}}}}\n"
                ),
                other.display()
            ),
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            None,
            Some(state_home.clone()),
            BTreeMap::from([(
                String::from("CODEX_HOME"),
                codex_home.to_string_lossy().into_owned(),
            )]),
        );
        Ok((state_home, project, vm_workspace, env))
    }

    #[test]
    fn skips_injected_context_avoids_model_provider_fallback_and_emits_surgical_mounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-codex-import-test")?;
        let (state_home, project, vm_workspace, env) = seed_codex_fixture(&root.path)?;

        let sessions = discover_codex_terminal_sessions(std::slice::from_ref(&project), &env);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "thread-vm-1");
        assert_eq!(
            sessions[0].origin,
            TerminalSessionOrigin::AgenticVmProjectState
        );
        assert_eq!(sessions[0].git_branch.as_deref(), Some("feat/codex"));
        assert_eq!(sessions[0].model, None);
        assert_eq!(
            sessions[0].title.as_deref(),
            Some("Audit SQLite WAL checkpoints")
        );
        assert_eq!(sessions[1].session_id, "thread-host-match");
        assert_eq!(sessions[1].origin, TerminalSessionOrigin::HostStore);
        assert_eq!(sessions[1].title.as_deref(), Some("Host matching prompt"));
        assert_eq!(sessions[1].model, None);

        let direct =
            find_codex_terminal_session(std::slice::from_ref(&project), "thread-host-match", &env)
                .ok_or("direct find failed")?;
        let host_mount = codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "thread-host-match",
            source_root: &direct.source_root,
            coding_project_dir: &vm_workspace,
            env: &env,
        })
        .ok_or("expected surgical host rule")?;
        let ImportedSessionVmMount::RwRules(rules) = host_mount else {
            return Err("HostStore Codex resume MUST emit single-file RwRules, not RwShare".into());
        };
        assert_eq!(rules.len(), 1);
        let expected_ns =
            agentic_vm_project_state_dir(&state_home, "codex", &fs::canonicalize(&vm_workspace)?)
                .ok_or("ns")?
                .join("sessions/2026/12/20/rollout-thread-host-match.jsonl");
        assert_eq!(rules[0].namespace_dst, expected_ns);
        assert!(rules[0].host_src.is_file());

        let vm_mount = codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "thread-vm-1",
            source_root: &sessions[0].source_root,
            coding_project_dir: &vm_workspace,
            env: &env,
        })
        .ok_or("expected project state share")?;
        assert!(matches!(vm_mount, ImportedSessionVmMount::RwShare { .. }));

        let tx = read_codex_terminal_transcript(&sessions[0])?;
        assert_eq!(tx.turns.len(), 2);
        assert_eq!(tx.turns[0].role, TerminalSessionPreviewRole::User);
        assert_eq!(tx.turns[0].text, "Audit SQLite WAL checkpoints");
        assert_eq!(tx.turns[1].role, TerminalSessionPreviewRole::Assistant);

        let fork_dir = root.path.join("conv-44");
        let forked_root = prepare_codex_imported_fork(&sessions[0], &fork_dir)?;
        assert_eq!(forked_root, fork_dir.join("codex-import"));
        assert!(
            forked_root
                .join("sessions/2026/12/21/rollout-2026-12-21T09-00-00-thread-vm-1.jsonl")
                .is_file()
        );
        Ok(())
    }

    #[test]
    fn skips_redundant_codex_rw_share_when_source_root_matches_launch_cwd_state_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-codex-dedup-test")?;
        let (state_home, project, other_workspace, env) = seed_codex_fixture(&root.path)?;

        let sessions = discover_codex_terminal_sessions(std::slice::from_ref(&project), &env);
        let vm_session = sessions
            .iter()
            .find(|session| session.session_id == "thread-vm-1")
            .ok_or("missing agentic-vm session")?;
        let host_session = sessions
            .iter()
            .find(|session| session.session_id == "thread-host-match")
            .ok_or("missing host session")?;

        assert_eq!(
            codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
                session_id: "thread-vm-1",
                source_root: &vm_session.source_root,
                coding_project_dir: &project,
                env: &env,
            }),
            None
        );

        let other_ws_mount = codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "thread-vm-1",
            source_root: &vm_session.source_root,
            coding_project_dir: &other_workspace,
            env: &env,
        })
        .ok_or("expected RwShare when launch cwd differs from source state dir")?;
        assert!(matches!(
            other_ws_mount,
            ImportedSessionVmMount::RwShare { .. }
        ));

        let host_mount = codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "thread-host-match",
            source_root: &host_session.source_root,
            coding_project_dir: &project,
            env: &env,
        })
        .ok_or("expected surgical host rule for project launch cwd")?;
        let ImportedSessionVmMount::RwRules(rules) = host_mount else {
            return Err("expected RwRules for host store".into());
        };
        let expected_ns =
            agentic_vm_project_state_dir(&state_home, "codex", &fs::canonicalize(&project)?)
                .ok_or("project codex state dir")?
                .join("sessions/2026/12/20/rollout-thread-host-match.jsonl");
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].namespace_dst, expected_ns);

        let fork_dir = root.path.join("conv-45");
        let forked_root = prepare_codex_imported_fork(vm_session, &fork_dir)?;
        let fork_mount = codex_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "thread-vm-1",
            source_root: &forked_root,
            coding_project_dir: &project,
            env: &env,
        })
        .ok_or("expected RwShare for forked codex state dir")?;
        assert!(matches!(fork_mount, ImportedSessionVmMount::RwShare { .. }));
        Ok(())
    }

    #[test]
    fn parses_codex_turn_context_effort_reasoning_and_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-codex-rich-blocks-test")?;
        let codex_home = root.path.join("codex-home");
        let project = root.path.join("workspace/demo");
        fs::create_dir_all(&project)?;
        let day_dir = codex_home.join("sessions/2026/12/22");
        fs::create_dir_all(&day_dir)?;
        fs::write(
            day_dir.join("rollout-rich.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"2026-12-22T09:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-rich\",\"cwd\":\"{}\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:01Z\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-5.3-codex\",\"effort\":\"xhigh\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:02Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Check git log\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:03Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"reasoning\",\"summary\":[{{\"type\":\"summary_text\",\"text\":\"Inspecting repository history\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:04Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"shell_command\",\"arguments\":\"{{\\\"command\\\":\\\"git log -1\\\"}}\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:05Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"call_1\",\"output\":\"commit abc123\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:06Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call\",\"call_id\":\"call_2\",\"name\":\"apply_patch\",\"input\":\"*** Begin Patch\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:07Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call_output\",\"call_id\":\"call_2\",\"output\":\"{{\\\"output\\\":\\\"patch failed\\\",\\\"metadata\\\":{{\\\"exit_code\\\":1}}}}\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:08Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Checked history and saw patch error.\"}}]}}}}\n"
                ),
                project.display()
            ),
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            None,
            None,
            BTreeMap::from([(
                String::from("CODEX_HOME"),
                codex_home.to_string_lossy().into_owned(),
            )]),
        );
        let session =
            find_codex_terminal_session(std::slice::from_ref(&project), "thread-rich", &env)
                .ok_or("missing codex rich session")?;
        assert_eq!(session.model.as_deref(), Some("gpt-5.3-codex"));
        assert_eq!(session.reasoning_effort, Some(ReasoningEffortLevel::XHigh));

        let tx = read_codex_terminal_transcript(&session)?;
        assert_eq!(tx.turns.len(), 2);
        assert_eq!(
            tx.blocks,
            vec![
                TerminalSessionImportBlock::UserText {
                    content: String::from("Check git log"),
                },
                TerminalSessionImportBlock::Thinking {
                    content: String::from("Inspecting repository history"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("call_1"),
                    name: String::from("shell_command"),
                    input: String::from("{\"command\":\"git log -1\"}"),
                },
                TerminalSessionImportBlock::ToolResult {
                    call_id: String::from("call_1"),
                    content: String::from("commit abc123"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("call_2"),
                    name: String::from("apply_patch"),
                    input: String::from("*** Begin Patch"),
                },
                TerminalSessionImportBlock::ToolError {
                    call_id: String::from("call_2"),
                    message: String::from("patch failed"),
                },
                TerminalSessionImportBlock::AssistantText {
                    content: String::from("Checked history and saw patch error."),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn parses_codex_local_shell_call_and_pairs_with_function_call_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-codex-local-shell-test")?;
        let codex_home = root.path.join("codex-home");
        let project = root.path.join("workspace/demo");
        fs::create_dir_all(&project)?;
        let day_dir = codex_home.join("sessions/2026/12/22");
        fs::create_dir_all(&day_dir)?;
        fs::write(
            day_dir.join("rollout-local-shell.jsonl"),
            format!(
                concat!(
                    "{{\"timestamp\":\"2026-12-22T09:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"thread-lsh\",\"cwd\":\"{}\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:01Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"Check status\"}}]}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:02Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"local_shell_call\",\"call_id\":\"call_lsh_1\",\"action\":{{\"type\":\"exec\",\"command\":[\"git\",\"status\",\"--short\"],\"working_directory\":\"/repo\"}}}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:03Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"function_call_output\",\"call_id\":\"call_lsh_1\",\"output\":\"M Cargo.toml\"}}}}\n",
                    "{{\"timestamp\":\"2026-12-22T09:00:04Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Cargo.toml is modified.\"}}]}}}}\n"
                ),
                project.display()
            ),
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            None,
            None,
            BTreeMap::from([(
                String::from("CODEX_HOME"),
                codex_home.to_string_lossy().into_owned(),
            )]),
        );
        let session =
            find_codex_terminal_session(std::slice::from_ref(&project), "thread-lsh", &env)
                .ok_or("missing codex local_shell session")?;
        let tx = read_codex_terminal_transcript(&session)?;

        assert_eq!(tx.blocks.len(), 4);
        let TerminalSessionImportBlock::ToolCall {
            call_id,
            name,
            input,
        } = &tx.blocks[1]
        else {
            return Err("expected ToolCall block for local_shell_call".into());
        };
        assert_eq!(call_id, "call_lsh_1");
        assert_eq!(name, "local_shell");
        let parsed_input: serde_json::Value = serde_json::from_str(input)?;
        assert_eq!(
            parsed_input
                .get("command")
                .and_then(serde_json::Value::as_str),
            Some("git status --short")
        );
        assert_eq!(
            parsed_input
                .get("working_directory")
                .and_then(serde_json::Value::as_str),
            Some("/repo")
        );
        assert_eq!(
            tx.blocks[2],
            TerminalSessionImportBlock::ToolResult {
                call_id: String::from("call_lsh_1"),
                content: String::from("M Cargo.toml"),
            }
        );
        Ok(())
    }
}
