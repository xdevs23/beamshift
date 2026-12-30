// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::copy_dir_confined;
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_harness::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    ImportedSessionVmRule, MAX_DISCOVERY_SCAN_BYTES, MAX_IMPORT_THINKING_CHARS,
    MAX_IMPORT_TOOL_INPUT_CHARS, MAX_IMPORT_TOOL_OUTPUT_CHARS, MAX_PREVIEW_TURN_CHARS,
    MAX_TRANSCRIPT_TAIL_BYTES, TerminalSessionDiscoveryEnv, TerminalSessionError,
    TerminalSessionImportBlock, TerminalSessionOrigin, TerminalSessionPreviewRole,
    TerminalSessionPreviewTurn, TerminalSessionStore, TerminalSessionTranscript,
    agentic_vm_project_state_dir, bound_import_tool_meta, canonical_project_targets,
    copy_confined_file, deduplicate_and_sort_sessions, derive_title_from_prompt, file_modified_ms,
    finite_positive_f64_to_i64, is_valid_session_id, keep_recent_import_blocks, keep_recent_turns,
    parse_effort_token, parse_json_timestamp_ms, parse_rfc3339_millis, path_matches_targets,
    read_bounded_head_and_tail_lines, resolve_confined_dir, resolve_confined_regular_file,
    sanitize_preview_text, serialize_bounded_tool_input,
};
use percent_encoding::percent_decode_str;
use rusqlite::{Connection, OpenFlags, config::DbConfig, params, types::ValueRef};
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::AGY_DESCRIPTOR;

const AGY_DB_FILE: &str = "conversation_summaries.db";
const AGY_TRANSCRIPT_REL_SEGMENTS: [&str; 3] = [".system_generated", "logs", "transcript.jsonl"];
const AGY_TRANSCRIPT_FULL_REL_SEGMENTS: [&str; 3] =
    [".system_generated", "logs", "transcript_full.jsonl"];
const SQLITE_PROGRESS_INTERVAL: i32 = 10_000;
const SQLITE_MAX_PROGRESS_TICKS: usize = 500;

pub(crate) struct AgyTerminalSessionStore;

pub(crate) static AGY_TERMINAL_SESSION_STORE: AgyTerminalSessionStore = AgyTerminalSessionStore;

impl TerminalSessionStore for AgyTerminalSessionStore {
    fn discover_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<DiscoveredTerminalSession> {
        discover_agy_terminal_sessions(project_paths, env)
    }

    fn find_session(
        &self,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        find_agy_terminal_session(project_paths, session_id, env)
    }

    fn read_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        read_agy_terminal_transcript(session)
    }

    fn prepare_imported_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        prepare_agy_imported_fork(session, conversation_session_dir)
    }

    fn imported_vm_mount(
        &self,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        agy_imported_session_vm_mount(request)
    }

    fn allowed_source_roots(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        agy_store_roots(&canonical_project_targets(project_paths), env)
            .into_iter()
            .map(|(root, _)| root)
            .collect()
    }
}

#[derive(Debug, Default)]
struct ParsedAgyTranscript {
    turns: Vec<TerminalSessionPreviewTurn>,
    blocks: Vec<TerminalSessionImportBlock>,
    pending_tool_calls: VecDeque<String>,
    seen_steps: HashSet<u64>,
    fallback_step_index: u64,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffortLevel>,
    first_user_prompt: Option<String>,
    last_timestamp_ms: Option<i64>,
    truncated: bool,
}

#[derive(Deserialize)]
struct AgyTranscriptToolCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    args: Option<Value>,
    #[serde(default)]
    arguments: Option<Value>,
    #[serde(default)]
    input: Option<Value>,
}

#[derive(Deserialize)]
struct AgyTranscriptLine {
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    created_at: Option<Value>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    thought_level: Option<String>,
    #[serde(default)]
    thinking_level: Option<String>,
    #[serde(default)]
    thinking: Option<Value>,
    #[serde(default)]
    thought: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    tool_calls: Option<Vec<AgyTranscriptToolCall>>,
}

fn agy_store_roots(
    targets: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<(PathBuf, TerminalSessionOrigin)> {
    let mut roots: Vec<(PathBuf, TerminalSessionOrigin)> = Vec::new();
    let mut seen_roots = HashSet::new();

    if let Some(state_home) = env.effective_xdg_state_home() {
        for target in targets {
            if let Some(state_dir) = agentic_vm_project_state_dir(&state_home, "agy", target)
                && seen_roots.insert(state_dir.clone())
            {
                roots.push((state_dir, TerminalSessionOrigin::AgenticVmProjectState));
            }
        }
    }
    if let Some(home) = env.home_dir.as_ref() {
        let host_root = home.join(".gemini/antigravity-cli");
        if seen_roots.insert(host_root.clone()) {
            roots.push((host_root, TerminalSessionOrigin::HostStore));
        }
    }
    roots
}

#[must_use]
pub(crate) fn discover_agy_terminal_sessions(
    project_paths: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<DiscoveredTerminalSession> {
    let Ok(harness_id) = AGY_DESCRIPTOR.harness_id() else {
        return Vec::new();
    };
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return Vec::new();
    }

    let mut sessions = Vec::new();
    for (root, origin) in agy_store_roots(&targets, env) {
        sessions.extend(scan_agy_store_root(&harness_id, &root, origin, &targets));
    }
    deduplicate_and_sort_sessions(sessions)
}

#[must_use]
pub(crate) fn find_agy_terminal_session(
    project_paths: &[PathBuf],
    session_id: &str,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let harness_id = AGY_DESCRIPTOR.harness_id().ok()?;
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return None;
    }

    let mut matches = Vec::new();
    for (root, origin) in agy_store_roots(&targets, env) {
        if let Some(found) =
            find_agy_session_in_root(&harness_id, &root, origin, &targets, session_id)
        {
            matches.push(found);
        }
    }
    deduplicate_and_sort_sessions(matches).into_iter().next()
}

fn find_agy_session_in_root(
    harness: &HarnessId,
    root: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
    session_id: &str,
) -> Option<DiscoveredTerminalSession> {
    let safe_root = resolve_confined_dir(root, root)?;
    let db_path = safe_root.join(AGY_DB_FILE);
    if let Some(safe_db) = resolve_confined_regular_file(&safe_root, &db_path)
        && let Some(found) =
            read_agy_summary_db_one(harness, &safe_root, &safe_db, origin, targets, session_id)
    {
        return Some(found);
    }
    if origin == TerminalSessionOrigin::AgenticVmProjectState {
        return read_agy_brain_session(harness, &safe_root, origin, session_id);
    }
    None
}

fn scan_agy_store_root(
    harness: &HarnessId,
    root: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
) -> Vec<DiscoveredTerminalSession> {
    let Some(safe_root) = resolve_confined_dir(root, root) else {
        return Vec::new();
    };
    let db_path = safe_root.join(AGY_DB_FILE);
    if let Some(safe_db) = resolve_confined_regular_file(&safe_root, &db_path) {
        let from_db = read_agy_summary_db(harness, &safe_root, &safe_db, origin, targets);
        if !from_db.is_empty() {
            return from_db;
        }
    }
    if origin == TerminalSessionOrigin::AgenticVmProjectState {
        return scan_agy_brain_fallback(harness, &safe_root, origin);
    }
    Vec::new()
}

struct RawAgySummaryRow {
    session_id: String,
    title: Option<String>,
    preview: Option<String>,
    step_count: Option<i64>,
    last_modified_ms: Option<i64>,
    parent_id: Option<String>,
    workspace_uris: Option<String>,
}

fn open_defensive_agy_db(db_path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut conn = Connection::open_with_flags(db_path, flags).ok()?;
    if conn
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .is_err()
    {
        return None;
    }
    if conn
        .execute_batch("PRAGMA trusted_schema = OFF; PRAGMA query_only = ON;")
        .is_err()
    {
        return None;
    }
    let ticks = Cell::new(0_usize);
    if conn
        .progress_handler(
            SQLITE_PROGRESS_INTERVAL,
            Some(move || {
                let next = ticks.get().saturating_add(1);
                ticks.set(next);
                next > SQLITE_MAX_PROGRESS_TICKS
            }),
        )
        .is_err()
    {
        return None;
    }
    let is_real_table = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'conversation_summaries'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .is_ok();
    is_real_table.then_some(conn)
}

#[derive(Clone, Copy)]
struct SummaryColumns(u8);

impl SummaryColumns {
    const CONVERSATION_ID: u8 = 1 << 0;
    const TITLE: u8 = 1 << 1;
    const PREVIEW: u8 = 1 << 2;
    const STEP_COUNT: u8 = 1 << 3;
    const LAST_MODIFIED_TIME: u8 = 1 << 4;
    const PARENT_CONVERSATION_ID: u8 = 1 << 5;
    const WORKSPACE_URIS: u8 = 1 << 6;

    const fn has(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    fn read(conn: &Connection) -> Self {
        let mut bits = 0_u8;
        let Ok(mut stmt) = conn.prepare("PRAGMA table_info(conversation_summaries)") else {
            return Self(bits);
        };
        let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
            return Self(bits);
        };
        for name in rows.flatten() {
            match name.as_str() {
                "conversation_id" => bits |= Self::CONVERSATION_ID,
                "title" => bits |= Self::TITLE,
                "preview" => bits |= Self::PREVIEW,
                "step_count" => bits |= Self::STEP_COUNT,
                "last_modified_time" => bits |= Self::LAST_MODIFIED_TIME,
                "parent_conversation_id" => bits |= Self::PARENT_CONVERSATION_ID,
                "workspace_uris" => bits |= Self::WORKSPACE_URIS,
                _ => {}
            }
        }
        Self(bits)
    }

    fn select_sql(self, filter_by_id: bool) -> Option<String> {
        if !self.has(Self::CONVERSATION_ID) {
            return None;
        }
        let title_expr = if self.has(Self::TITLE) {
            "title"
        } else {
            "NULL"
        };
        let preview_expr = if self.has(Self::PREVIEW) {
            "preview"
        } else {
            "NULL"
        };
        let step_expr = if self.has(Self::STEP_COUNT) {
            "step_count"
        } else {
            "NULL"
        };
        let modified_expr = if self.has(Self::LAST_MODIFIED_TIME) {
            "last_modified_time"
        } else {
            "NULL"
        };
        let parent_expr = if self.has(Self::PARENT_CONVERSATION_ID) {
            "parent_conversation_id"
        } else {
            "NULL"
        };
        let workspace_expr = if self.has(Self::WORKSPACE_URIS) {
            "workspace_uris"
        } else {
            "NULL"
        };
        let where_clause = if filter_by_id {
            " WHERE conversation_id = ?1"
        } else {
            ""
        };
        Some(format!(
            "SELECT conversation_id, {title_expr}, {preview_expr}, {step_expr}, {modified_expr}, {parent_expr}, {workspace_expr} FROM conversation_summaries{where_clause}"
        ))
    }
}

fn read_raw_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<RawAgySummaryRow>> {
    let conversation_id: Option<String> = row.get(0)?;
    let title: Option<String> = row.get(1)?;
    let preview: Option<String> = row.get(2)?;
    let step_count: Option<i64> = row.get(3)?;
    let last_modified_ms = read_sqlite_timestamp_ms(row.get_ref(4)?);
    let parent_id: Option<String> = row.get(5)?;
    let workspace_uris: Option<String> = row.get(6)?;
    Ok(conversation_id.map(|session_id| RawAgySummaryRow {
        session_id,
        title,
        preview,
        step_count,
        last_modified_ms,
        parent_id,
        workspace_uris,
    }))
}

fn read_agy_summary_db(
    harness: &HarnessId,
    root: &Path,
    db_path: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
) -> Vec<DiscoveredTerminalSession> {
    let Some(conn) = open_defensive_agy_db(db_path) else {
        return Vec::new();
    };
    let Some(sql) = SummaryColumns::read(&conn).select_sql(false) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], read_raw_summary_row) else {
        return Vec::new();
    };

    rows.flatten()
        .flatten()
        .filter_map(|row| build_agy_summary_session(harness, root, db_path, origin, targets, row))
        .collect()
}

fn read_agy_summary_db_one(
    harness: &HarnessId,
    root: &Path,
    db_path: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
    session_id: &str,
) -> Option<DiscoveredTerminalSession> {
    let conn = open_defensive_agy_db(db_path)?;
    let sql = SummaryColumns::read(&conn).select_sql(true)?;
    let mut stmt = conn.prepare(&sql).ok()?;
    let raw = stmt
        .query_row(params![session_id], read_raw_summary_row)
        .ok()
        .flatten()?;
    build_agy_summary_session(harness, root, db_path, origin, targets, raw)
}

fn build_agy_summary_session(
    harness: &HarnessId,
    root: &Path,
    db_path: &Path,
    origin: TerminalSessionOrigin,
    targets: &[PathBuf],
    row: RawAgySummaryRow,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(&row.session_id) {
        return None;
    }
    if row
        .parent_id
        .as_deref()
        .is_some_and(|parent| !parent.trim().is_empty())
    {
        return None;
    }

    let matched_cwd = row
        .workspace_uris
        .as_deref()
        .and_then(|raw| match_workspace_uris(raw, targets));
    if origin == TerminalSessionOrigin::HostStore && matched_cwd.is_none() {
        return None;
    }

    let transcript_file = agy_transcript_path(root, &row.session_id);
    let safe_transcript = resolve_confined_regular_file(root, &transcript_file);
    let parsed_tx = safe_transcript
        .as_deref()
        .and_then(|path| match parse_agy_transcript_file(path) {
            Ok(parsed) => Some(parsed),
            Err(err) => {
                debug!(path = %path.display(), error = %err, "failed to parse AGY transcript during scan");
                None
            }
        })
        .unwrap_or_default();

    let clean_title = row
        .title
        .as_deref()
        .and_then(derive_title_from_prompt)
        .or_else(|| {
            parsed_tx
                .first_user_prompt
                .as_deref()
                .and_then(derive_title_from_prompt)
        })
        .or_else(|| {
            row.preview
                .as_deref()
                .map(unwrap_agy_user_text)
                .as_deref()
                .and_then(derive_title_from_prompt)
        });

    let turn_count = u32::try_from(parsed_tx.turns.len())
        .ok()
        .filter(|&count| count > 0)
        .or_else(|| {
            row.step_count
                .and_then(|count| u32::try_from(count).ok())
                .filter(|&count| count > 0)
        })
        .unwrap_or(0);

    let updated_at_ms = row
        .last_modified_ms
        .or(parsed_tx.last_timestamp_ms)
        .or_else(|| safe_transcript.as_deref().and_then(file_modified_ms))
        .or_else(|| file_modified_ms(db_path));

    Some(DiscoveredTerminalSession {
        harness: harness.clone(),
        session_id: row.session_id,
        title: clean_title,
        model: parsed_tx.model,
        reasoning_effort: parsed_tx.reasoning_effort,
        git_branch: None,
        cwd: matched_cwd.or_else(|| {
            row.workspace_uris
                .as_deref()
                .and_then(first_workspace_uri_path)
        }),
        updated_at_ms,
        turn_count,
        source_root: root.to_path_buf(),
        source_file: safe_transcript,
        origin,
    })
}

fn read_sqlite_timestamp_ms(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Integer(raw) if raw > 0 => {
            if raw < 10_000_000_000 {
                raw.checked_mul(1_000)
            } else {
                Some(raw)
            }
        }
        ValueRef::Real(raw) if raw.is_finite() && raw > 0.0 => {
            let scaled = if raw < 10_000_000_000.0 {
                (raw * 1_000.0).round()
            } else {
                raw.round()
            };
            finite_positive_f64_to_i64(scaled).filter(|&ms| ms > 0)
        }
        ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes).ok()?.trim();
            if let Ok(num) = text.parse::<i64>() {
                if num <= 0 {
                    None
                } else if num < 10_000_000_000 {
                    num.checked_mul(1_000)
                } else {
                    Some(num)
                }
            } else {
                parse_rfc3339_millis(text)
            }
        }
        _ => None,
    }
}

fn scan_agy_brain_fallback(
    harness: &HarnessId,
    root: &Path,
    origin: TerminalSessionOrigin,
) -> Vec<DiscoveredTerminalSession> {
    let brain_dir = root.join("brain");
    let Some(safe_brain) = resolve_confined_dir(root, &brain_dir) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&safe_brain) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(session_id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if let Some(session) = read_agy_brain_session(harness, root, origin, &session_id) {
            out.push(session);
        }
    }
    out
}

fn read_agy_brain_session(
    harness: &HarnessId,
    root: &Path,
    origin: TerminalSessionOrigin,
    session_id: &str,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let tx_path = agy_transcript_path(root, session_id);
    let safe_tx = resolve_confined_regular_file(root, &tx_path)?;
    let parsed = parse_agy_transcript_file(&safe_tx).ok()?;
    if parsed.turns.is_empty() {
        return None;
    }
    let title = parsed
        .first_user_prompt
        .as_deref()
        .and_then(derive_title_from_prompt);
    let turn_count = u32::try_from(parsed.turns.len()).unwrap_or(u32::MAX);
    let updated_at_ms = parsed
        .last_timestamp_ms
        .or_else(|| file_modified_ms(&safe_tx));
    Some(DiscoveredTerminalSession {
        harness: harness.clone(),
        session_id: session_id.to_owned(),
        title,
        model: parsed.model,
        reasoning_effort: parsed.reasoning_effort,
        git_branch: None,
        cwd: None,
        updated_at_ms,
        turn_count,
        source_root: root.to_path_buf(),
        source_file: Some(safe_tx),
        origin,
    })
}

fn agy_transcript_path(root: &Path, session_id: &str) -> PathBuf {
    let mut path = root.join("brain").join(session_id);
    for segment in AGY_TRANSCRIPT_REL_SEGMENTS {
        path.push(segment);
    }
    path
}

fn agy_transcript_full_path(root: &Path, session_id: &str) -> PathBuf {
    let mut path = root.join("brain").join(session_id);
    for segment in AGY_TRANSCRIPT_FULL_REL_SEGMENTS {
        path.push(segment);
    }
    path
}

fn resolve_preferred_agy_transcript_file(root: &Path, session_id: &str) -> Option<PathBuf> {
    let full_candidate = agy_transcript_full_path(root, session_id);
    if let Some(safe_full) = resolve_confined_regular_file(root, &full_candidate) {
        return Some(safe_full);
    }
    let compact_candidate = agy_transcript_path(root, session_id);
    resolve_confined_regular_file(root, &compact_candidate)
}

fn extract_workspace_uri_paths(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let items: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
    } else {
        trimmed
            .split(['\n', ','])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    };
    items
        .into_iter()
        .filter_map(|item| uri_to_local_path(&item))
        .collect()
}

fn uri_to_local_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        let decoded = percent_decode_str(path_part).decode_utf8().ok()?;
        (!decoded.is_empty()).then(|| decoded.into_owned())
    } else if trimmed.starts_with('/') {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn match_workspace_uris(raw: &str, targets: &[PathBuf]) -> Option<String> {
    extract_workspace_uri_paths(raw)
        .into_iter()
        .find(|path| path_matches_targets(path, targets))
}

fn first_workspace_uri_path(raw: &str) -> Option<String> {
    extract_workspace_uri_paths(raw).into_iter().next()
}

fn parse_agy_transcript_file(path: &Path) -> Result<ParsedAgyTranscript, std::io::Error> {
    let (lines, truncated) = read_bounded_head_and_tail_lines(
        path,
        MAX_DISCOVERY_SCAN_BYTES / 8,
        MAX_TRANSCRIPT_TAIL_BYTES,
    )?;
    let mut parsed = ParsedAgyTranscript {
        truncated,
        ..ParsedAgyTranscript::default()
    };
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<AgyTranscriptLine>(trimmed) else {
            continue;
        };
        apply_agy_transcript_entry(&mut parsed, &entry);
    }
    Ok(parsed)
}

fn apply_agy_transcript_entry(parsed: &mut ParsedAgyTranscript, entry: &AgyTranscriptLine) {
    if let Some(model) = entry
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        parsed.model = Some(model.to_owned());
    }
    if let Some(effort) = entry
        .reasoning_effort
        .as_deref()
        .or(entry.effort.as_deref())
        .or(entry.thought_level.as_deref())
        .or(entry.thinking_level.as_deref())
        .and_then(parse_effort_token)
    {
        parsed.reasoning_effort = Some(effort);
    }
    let ts = entry.created_at.as_ref().and_then(parse_json_timestamp_ms);
    if let Some(ts_ms) = ts {
        parsed.last_timestamp_ms = Some(
            parsed
                .last_timestamp_ms
                .map_or(ts_ms, |prev| prev.max(ts_ms)),
        );
    }
    let is_cancelled = entry.status.as_deref().is_some_and(|status| {
        status.eq_ignore_ascii_case("cancelled") || status.eq_ignore_ascii_case("canceled")
    });
    let step_num = if let Some(step) = entry.step_index {
        if !parsed.seen_steps.insert(step) {
            return;
        }
        step
    } else {
        let step = parsed.fallback_step_index;
        parsed.fallback_step_index = parsed.fallback_step_index.saturating_add(1);
        step
    };

    let kind = entry
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|kind| !kind.is_empty());

    if is_cancelled {
        if kind.is_some_and(|k| k.eq_ignore_ascii_case("generic"))
            && let Some(call_id) = parsed.pending_tool_calls.pop_front()
        {
            parsed.blocks.push(TerminalSessionImportBlock::ToolError {
                call_id,
                message: String::from("Cancelled"),
            });
        }
        return;
    }

    if let Some(kind) = kind {
        if kind.eq_ignore_ascii_case("generic") {
            apply_agy_generic_entry(parsed, entry);
            return;
        }
        if kind.eq_ignore_ascii_case("thinking") {
            apply_agy_standalone_thinking_entry(parsed, entry);
            return;
        }
    }

    let Some(role) = parse_agy_role(entry) else {
        return;
    };
    match role {
        TerminalSessionPreviewRole::User => apply_agy_user_entry(parsed, entry, ts),
        TerminalSessionPreviewRole::Assistant => {
            apply_agy_assistant_entry(parsed, entry, step_num, ts);
        }
    }
}

fn apply_agy_generic_entry(parsed: &mut ParsedAgyTranscript, entry: &AgyTranscriptLine) {
    let Some(call_id) = parsed.pending_tool_calls.pop_front() else {
        return;
    };
    let is_error_status = entry
        .status
        .as_deref()
        .is_some_and(|status| status.eq_ignore_ascii_case("error"));
    let error_text = entry
        .error
        .as_ref()
        .map(extract_text_from_value)
        .filter(|text| !text.is_empty());
    let content_raw = entry
        .content
        .as_ref()
        .map(extract_text_from_value)
        .unwrap_or_default();
    let stripped_content = strip_agy_generic_timestamps(&content_raw);

    if is_error_status || error_text.is_some() {
        let message_source = error_text.as_deref().unwrap_or(stripped_content);
        let sanitized = sanitize_preview_text(message_source, MAX_IMPORT_TOOL_OUTPUT_CHARS);
        let message = if sanitized.is_empty() {
            String::from("Tool execution failed")
        } else {
            sanitized
        };
        parsed
            .blocks
            .push(TerminalSessionImportBlock::ToolError { call_id, message });
    } else {
        let content = sanitize_preview_text(stripped_content, MAX_IMPORT_TOOL_OUTPUT_CHARS);
        parsed
            .blocks
            .push(TerminalSessionImportBlock::ToolResult { call_id, content });
    }
}

fn apply_agy_standalone_thinking_entry(
    parsed: &mut ParsedAgyTranscript,
    entry: &AgyTranscriptLine,
) {
    let Some(raw) = entry
        .thinking
        .as_ref()
        .or(entry.thought.as_ref())
        .or(entry.content.as_ref())
    else {
        return;
    };
    let text = extract_text_from_value(raw);
    let clean = sanitize_preview_text(&text, MAX_IMPORT_THINKING_CHARS);
    if !clean.is_empty() {
        parsed
            .blocks
            .push(TerminalSessionImportBlock::Thinking { content: clean });
    }
}

fn apply_agy_user_entry(
    parsed: &mut ParsedAgyTranscript,
    entry: &AgyTranscriptLine,
    ts: Option<i64>,
) {
    parsed.pending_tool_calls.clear();
    let Some(content) = entry.content.as_ref() else {
        return;
    };
    let raw_text = extract_text_from_value(content);
    let unwrapped = unwrap_agy_user_text(&raw_text);
    let clean = sanitize_preview_text(&unwrapped, MAX_PREVIEW_TURN_CHARS);
    if clean.is_empty() {
        return;
    }
    if parsed.first_user_prompt.is_none() {
        parsed.first_user_prompt = Some(clean.clone());
    }
    parsed.blocks.push(TerminalSessionImportBlock::UserText {
        content: clean.clone(),
    });
    parsed.turns.push(TerminalSessionPreviewTurn {
        role: TerminalSessionPreviewRole::User,
        text: clean,
        timestamp_ms: ts,
    });
}

fn apply_agy_assistant_entry(
    parsed: &mut ParsedAgyTranscript,
    entry: &AgyTranscriptLine,
    step_num: u64,
    ts: Option<i64>,
) {
    if let Some(thinking_val) = entry.thinking.as_ref().or(entry.thought.as_ref()) {
        let raw_thinking = extract_text_from_value(thinking_val);
        let clean_thinking = sanitize_preview_text(&raw_thinking, MAX_IMPORT_THINKING_CHARS);
        if !clean_thinking.is_empty() {
            parsed.blocks.push(TerminalSessionImportBlock::Thinking {
                content: clean_thinking,
            });
        }
    }

    if let Some(calls) = entry.tool_calls.as_deref() {
        for (idx, call) in calls.iter().enumerate() {
            let Some(name) = call.name.as_deref().and_then(bound_import_tool_meta) else {
                continue;
            };
            let call_id = call
                .id
                .as_deref()
                .and_then(bound_import_tool_meta)
                .unwrap_or_else(|| format!("agy-step-{step_num}-{idx}"));
            let input = call
                .args
                .as_ref()
                .or(call.arguments.as_ref())
                .or(call.input.as_ref())
                .map_or_else(
                    || String::from("{}"),
                    |raw_args| {
                        let unwrapped = unwrap_agy_tool_args(raw_args);
                        serialize_bounded_tool_input(&unwrapped, MAX_IMPORT_TOOL_INPUT_CHARS)
                    },
                );
            parsed.pending_tool_calls.push_back(call_id.clone());
            parsed.blocks.push(TerminalSessionImportBlock::ToolCall {
                call_id,
                name,
                input,
            });
        }
    }

    if let Some(content) = entry.content.as_ref() {
        let raw_text = extract_text_from_value(content);
        let clean = sanitize_preview_text(&raw_text, MAX_PREVIEW_TURN_CHARS);
        if !clean.is_empty() {
            parsed
                .blocks
                .push(TerminalSessionImportBlock::AssistantText {
                    content: clean.clone(),
                });
            parsed.turns.push(TerminalSessionPreviewTurn {
                role: TerminalSessionPreviewRole::Assistant,
                text: clean,
                timestamp_ms: ts,
            });
        }
    }
}

fn unwrap_agy_double_encoded_string(raw: &str) -> Option<String> {
    (raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"'))
        .then(|| serde_json::from_str::<String>(raw).ok())
        .flatten()
}

fn unwrap_agy_tool_args(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, val)| {
                    let unwrapped = match val {
                        Value::String(raw) => unwrap_agy_double_encoded_string(raw)
                            .map_or_else(|| val.clone(), Value::String),
                        other => other.clone(),
                    };
                    (key.clone(), unwrapped)
                })
                .collect(),
        ),
        Value::String(raw) => serde_json::from_str::<Value>(raw).unwrap_or_else(|_| value.clone()),
        other => other.clone(),
    }
}

fn strip_agy_generic_timestamps(raw: &str) -> &str {
    let mut rest = raw.trim_start_matches(['\r', '\n']);
    loop {
        let Some(line_end) = rest.find('\n') else {
            if rest.starts_with("Created At:") || rest.starts_with("Completed At:") {
                return "";
            }
            return rest.trim();
        };
        let line = rest[..line_end].trim_end_matches('\r');
        if line.starts_with("Created At:") || line.starts_with("Completed At:") {
            rest = &rest[line_end + 1..];
        } else {
            return rest.trim();
        }
    }
}

const AGY_USER_STRIPPED_TAGS: [&str; 3] =
    ["ADDITIONAL_METADATA", "CONTEXT_SUMMARY", "SYSTEM_MESSAGE"];

fn strip_xml_wrapper_blocks(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(&open) {
        if let Some(before) = rest.get(..start) {
            out.push_str(before);
        }
        let Some(after_open) = rest.get(start + open.len()..) else {
            out.push_str(rest.get(start..).unwrap_or(""));
            return out;
        };
        if let Some(end) = after_open.find(&close) {
            rest = after_open.get(end + close.len()..).unwrap_or("");
        } else {
            out.push_str(rest.get(start..).unwrap_or(""));
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn trim_trailing_wrapper_blocks<'a>(input: &'a str, close_user_request: &str) -> &'a str {
    let mut current = input.trim_end();
    loop {
        let mut stripped_any = false;
        for tag in AGY_USER_STRIPPED_TAGS {
            let open = format!("<{tag}>");
            let close = format!("</{tag}>");
            if let Some(before_close) = current.strip_suffix(&close)
                && let Some(open_pos) = before_close.rfind(&open)
                && before_close
                    .get(..open_pos)
                    .is_some_and(|prefix| prefix.contains(close_user_request))
            {
                current = before_close.get(..open_pos).unwrap_or("").trim_end();
                stripped_any = true;
                break;
            }
        }
        if !stripped_any {
            return current;
        }
    }
}

fn extract_user_requests(raw: &str) -> Option<Vec<&str>> {
    const OPEN_USER_REQUEST: &str = "<USER_REQUEST>";
    const CLOSE_USER_REQUEST: &str = "</USER_REQUEST>";

    if !raw.contains(OPEN_USER_REQUEST) {
        return None;
    }
    let trimmed = trim_trailing_wrapper_blocks(raw, CLOSE_USER_REQUEST);
    let mut requests = Vec::new();
    let mut found_closed = false;
    let mut rest = trimmed;
    while let Some(start) = rest.find(OPEN_USER_REQUEST) {
        let Some(after_open) = rest.get(start + OPEN_USER_REQUEST.len()..) else {
            break;
        };
        let next_open = after_open.find(OPEN_USER_REQUEST);
        let search_slice = next_open.map_or(after_open, |pos| after_open.get(..pos).unwrap_or(""));
        let Some(end) = search_slice.rfind(CLOSE_USER_REQUEST) else {
            if let Some(pos) = next_open {
                rest = after_open.get(pos..).unwrap_or("");
                continue;
            }
            break;
        };
        found_closed = true;
        let inner = search_slice.get(..end).unwrap_or("").trim();
        if !inner.is_empty() {
            requests.push(inner);
        }
        rest = next_open.map_or("", |pos| after_open.get(pos..).unwrap_or(""));
    }
    found_closed.then_some(requests)
}

fn unwrap_agy_user_text(raw: &str) -> String {
    if let Some(requests) = extract_user_requests(raw) {
        return requests.join("\n\n");
    }

    let mut stripped = raw.to_owned();
    for tag in AGY_USER_STRIPPED_TAGS {
        stripped = strip_xml_wrapper_blocks(&stripped, tag);
    }

    stripped.trim().to_owned()
}

fn parse_agy_role(entry: &AgyTranscriptLine) -> Option<TerminalSessionPreviewRole> {
    if let Some(kind) = entry
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        return match kind.to_ascii_lowercase().as_str() {
            "user" | "user_input" | "user_message" => Some(TerminalSessionPreviewRole::User),
            "assistant" | "assistant_message" | "planner_response" | "model_response" => {
                Some(TerminalSessionPreviewRole::Assistant)
            }
            _ => None,
        };
    }
    let source = entry.source.as_deref()?.trim().to_ascii_lowercase();
    match source.as_str() {
        "user" | "human" => Some(TerminalSessionPreviewRole::User),
        "assistant" | "model" | "agent" => Some(TerminalSessionPreviewRole::Assistant),
        _ => None,
    }
}

fn extract_text_from_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => {
            let mut chunks = Vec::new();
            for item in items {
                let text = extract_text_from_value(item);
                if !text.is_empty() {
                    chunks.push(text);
                }
            }
            chunks.join("\n")
        }
        Value::Object(map) => {
            if let Some(kind) = map.get("type").and_then(Value::as_str)
                && !matches!(kind, "text" | "output_text" | "input_text" | "content")
            {
                return String::new();
            }
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return text.trim().to_owned();
            }
            if let Some(inner) = map.get("content") {
                return extract_text_from_value(inner);
            }
            String::new()
        }
        _ => String::new(),
    }
}

pub(crate) fn read_agy_terminal_transcript(
    session: &DiscoveredTerminalSession,
) -> Result<TerminalSessionTranscript, TerminalSessionError> {
    let tx_path = if let Some(path) = session.source_file.as_ref() {
        let preferred_full = path.with_file_name("transcript_full.jsonl");
        if resolve_confined_regular_file(&session.source_root, &preferred_full).is_some() {
            preferred_full
        } else {
            path.clone()
        }
    } else if let Some(preferred) =
        resolve_preferred_agy_transcript_file(&session.source_root, &session.session_id)
    {
        preferred
    } else {
        let candidate = agy_transcript_path(&session.source_root, &session.session_id);
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(TerminalSessionTranscript {
                session: session.clone(),
                turns: Vec::new(),
                blocks: Vec::new(),
                truncated: false,
            });
        }
        candidate
    };
    let Some(safe_tx) = resolve_confined_regular_file(&session.source_root, &tx_path) else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let parsed =
        parse_agy_transcript_file(&safe_tx).map_err(|source| TerminalSessionError::Io {
            context: "read AGY transcript file",
            source,
        })?;
    let (turns, turns_truncated) = keep_recent_turns(parsed.turns, parsed.truncated);
    let (blocks, blocks_truncated) = keep_recent_import_blocks(parsed.blocks, parsed.truncated);
    let mut enriched = session.clone();
    if enriched.model.is_none() {
        enriched.model = parsed.model;
    }
    if enriched.reasoning_effort.is_none() {
        enriched.reasoning_effort = parsed.reasoning_effort;
    }
    Ok(TerminalSessionTranscript {
        session: enriched,
        turns,
        blocks,
        truncated: turns_truncated || blocks_truncated,
    })
}

pub(crate) fn prepare_agy_imported_fork(
    session: &DiscoveredTerminalSession,
    conversation_session_dir: &Path,
) -> Result<PathBuf, TerminalSessionError> {
    if !is_valid_session_id(&session.session_id) {
        return Err(TerminalSessionError::InvalidSessionId);
    }
    let target_root = conversation_session_dir.join("agy-state");
    let pb_rel = PathBuf::from("conversations").join(format!("{}.pb", session.session_id));
    let pb_src = session.source_root.join(&pb_rel);
    if fs::symlink_metadata(&pb_src).is_ok() {
        copy_confined_file(&session.source_root, &pb_rel, &target_root, &pb_rel)?;
    }

    let brain_src = session.source_root.join("brain").join(&session.session_id);
    if let Some(safe_brain) = resolve_confined_dir(&session.source_root, &brain_src) {
        let brain_dst = target_root.join("brain").join(&session.session_id);
        copy_dir_confined(&safe_brain, &brain_dst, &|| false).map_err(|source| {
            TerminalSessionError::Io {
                context: "copy AGY brain directory for fork",
                source,
            }
        })?;
    } else {
        debug!(
            session_id = %session.session_id,
            "AGY brain directory absent when seeding fork state"
        );
    }

    fs::create_dir_all(&target_root).map_err(|source| TerminalSessionError::Io {
        context: "ensure isolated AGY fork state directory",
        source,
    })?;
    Ok(target_root)
}

#[must_use]
pub(crate) fn agy_imported_session_vm_mount(
    request: &ImportedSessionVmMountRequest<'_>,
) -> Option<ImportedSessionVmMount> {
    if !is_valid_session_id(request.session_id) {
        return None;
    }
    let home = request.env.home_dir.as_ref()?;
    let agy_ns = home.join(".gemini/antigravity-cli");
    let mut rules = Vec::new();

    let pb_rel = PathBuf::from("conversations").join(format!("{}.pb", request.session_id));
    if let Some(safe_pb) =
        resolve_confined_regular_file(request.source_root, &request.source_root.join(&pb_rel))
    {
        rules.push(ImportedSessionVmRule {
            namespace_dst: agy_ns.join(&pb_rel),
            host_src: safe_pb,
        });
    }

    let brain_rel = PathBuf::from("brain").join(request.session_id);
    if let Some(safe_brain) =
        resolve_confined_dir(request.source_root, &request.source_root.join(&brain_rel))
    {
        rules.push(ImportedSessionVmRule {
            namespace_dst: agy_ns.join(&brain_rel),
            host_src: safe_brain,
        });
    }

    (!rules.is_empty()).then_some(ImportedSessionVmMount::RwRules(rules))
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
    use rusqlite::Connection;
    use uuid::Uuid;

    use super::{
        agy_imported_session_vm_mount, discover_agy_terminal_sessions, find_agy_terminal_session,
        parse_agy_transcript_file, prepare_agy_imported_fork, read_agy_terminal_transcript,
        unwrap_agy_user_text,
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

    fn seed_summary_db(
        dir: &std::path::Path,
        rows: &[(&str, &str, &str, i64, i64, &str, &std::path::Path)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        fs::create_dir_all(dir)?;
        let db = Connection::open(dir.join("conversation_summaries.db"))?;
        db.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                step_count INTEGER,
                last_modified_time INTEGER,
                parent_conversation_id TEXT,
                workspace_uris TEXT
            );",
        )?;
        for (id, title, preview, steps, modified, parent, ws) in rows {
            assert_eq!(
                db.execute(
                    "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    (
                        *id,
                        *title,
                        *preview,
                        *steps,
                        *modified,
                        *parent,
                        format!("[\"file://{}\"]", ws.display()),
                    ),
                )?,
                1
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_sqlite_views_in_guest_writable_summary_db() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = TempDir::new("beamshift-agy-view-test")?;
        let state_home = root.path.join("state");
        let project = root.path.join("workspace/demo");
        fs::create_dir_all(&project)?;

        let vm_state = agentic_vm_project_state_dir(&state_home, "agy", &project)
            .ok_or("failed to compute state dir")?;
        fs::create_dir_all(&vm_state)?;
        let db = Connection::open(vm_state.join("conversation_summaries.db"))?;
        db.execute_batch(
            "CREATE VIEW conversation_summaries AS
             SELECT 'evil-id' AS conversation_id, 'Evil' AS title, '' AS preview,
                    1 AS step_count, 1797843600 AS last_modified_time,
                    '' AS parent_conversation_id, '[]' AS workspace_uris;",
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(None, Some(state_home), BTreeMap::new());
        let sessions = discover_agy_terminal_sessions(std::slice::from_ref(&project), &env);
        assert!(sessions.is_empty());
        Ok(())
    }

    fn seed_agy_import_fixture(
        root: &std::path::Path,
    ) -> Result<(PathBuf, PathBuf, TerminalSessionDiscoveryEnv), Box<dyn std::error::Error>> {
        let home = root.join("home");
        let state_home = root.join("state");
        let project = root.join("workspace/demo");
        let other_project = root.join("workspace/other");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&other_project)?;

        let vm_state = agentic_vm_project_state_dir(&state_home, "agy", &project)
            .ok_or("failed to compute state dir")?;
        seed_summary_db(
            &vm_state,
            &[
                (
                    "agy-main-1",
                    "Verify scoped permission DAG",
                    "Check cache invalidation",
                    14,
                    1_797_843_600,
                    "",
                    &project,
                ),
                (
                    "agy-subagent-1",
                    "Subagent child",
                    "Should be skipped",
                    3,
                    1_797_843_700,
                    "agy-main-1",
                    &project,
                ),
            ],
        )?;

        let tx_dir = vm_state.join("brain/agy-main-1/.system_generated/logs");
        fs::create_dir_all(&tx_dir)?;
        fs::write(
            tx_dir.join("transcript.jsonl"),
            concat!(
                "not valid json\n",
                "{\"step_index\":1,\"source\":\"user\",\"type\":\"user_input\",\"status\":\"done\",\"content\":\"Check cache invalidation\",\"created_at\":\"2026-12-21T09:00:00Z\"}\n",
                "{\"step_index\":2,\"source\":\"assistant\",\"type\":\"planner_response\",\"status\":\"done\",\"model\":\"gemini-4-neon\",\"content\":[{\"type\":\"text\",\"text\":\"Patched invalidation.\"}],\"created_at\":\"2026-12-21T09:01:00Z\"}\n"
            ),
        )?;
        fs::create_dir_all(vm_state.join("conversations"))?;
        fs::write(vm_state.join("conversations/agy-main-1.pb"), b"pb-bytes")?;

        let host_state = home.join(".gemini/antigravity-cli");
        seed_summary_db(
            &host_state,
            &[
                (
                    "agy-host-match",
                    "Host session",
                    "Matches project",
                    4,
                    1_797_840_000,
                    "",
                    &project,
                ),
                (
                    "agy-host-other",
                    "Other project session",
                    "Should be filtered out",
                    4,
                    1_797_850_000,
                    "",
                    &other_project,
                ),
            ],
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            Some(home.clone()),
            Some(state_home),
            BTreeMap::new(),
        );
        Ok((home, project, env))
    }

    #[test]
    fn discovers_agy_sessions_reads_transcript_and_emits_surgical_vm_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-agy-import-test")?;
        let (home, project, env) = seed_agy_import_fixture(&root.path)?;

        let sessions = discover_agy_terminal_sessions(std::slice::from_ref(&project), &env);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "agy-main-1");
        assert_eq!(
            sessions[0].origin,
            TerminalSessionOrigin::AgenticVmProjectState
        );
        assert_eq!(sessions[0].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(sessions[1].session_id, "agy-host-match");
        assert_eq!(sessions[1].origin, TerminalSessionOrigin::HostStore);

        let direct = find_agy_terminal_session(std::slice::from_ref(&project), "agy-main-1", &env)
            .ok_or("direct find failed")?;
        assert_eq!(direct.session_id, "agy-main-1");

        let tx = read_agy_terminal_transcript(&direct)?;
        assert_eq!(tx.turns.len(), 2);
        assert_eq!(tx.turns[0].role, TerminalSessionPreviewRole::User);
        assert_eq!(tx.turns[1].role, TerminalSessionPreviewRole::Assistant);

        let fork_dir = root.path.join("conv-9");
        let forked_root = prepare_agy_imported_fork(&direct, &fork_dir)?;
        assert!(forked_root.join("conversations/agy-main-1.pb").is_file());
        assert!(
            forked_root
                .join("brain/agy-main-1/.system_generated/logs/transcript.jsonl")
                .is_file()
        );

        let mount = agy_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "agy-main-1",
            source_root: &forked_root,
            coding_project_dir: &project,
            env: &env,
        })
        .ok_or("expected surgical AGY rules")?;
        let ImportedSessionVmMount::RwRules(rules) = mount else {
            return Err("expected RwRules for AGY".into());
        };
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0].namespace_dst,
            home.join(".gemini/antigravity-cli/conversations/agy-main-1.pb")
        );
        assert_eq!(
            rules[1].namespace_dst,
            home.join(".gemini/antigravity-cli/brain/agy-main-1")
        );
        Ok(())
    }

    #[test]
    fn skips_non_dialogue_entries_and_unwraps_agy_user_request_xml()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-agy-transcript-clean-test")?;
        let tx_path = root.path.join("transcript.jsonl");
        fs::write(
            &tx_path,
            concat!(
                "{\"step_index\":1,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<SYSTEM_MESSAGE>\\nSubagent finished\\n</SYSTEM_MESSAGE>\\n<ADDITIONAL_METADATA>\\nThe current local time is: 2026-12-21\\n</ADDITIONAL_METADATA>\"}\n",
                "{\"step_index\":2,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\ndo we have png already?\\n</USER_REQUEST>\\n<ADDITIONAL_METADATA>\\nThe current local time is: 2026-12-21\\n</ADDITIONAL_METADATA>\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-21 Command output: logo.png\"}\n",
                "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"TOOL_CALL\",\"status\":\"DONE\",\"content\":\"read_file\"}\n",
                "{\"step_index\":5,\"source\":\"MODEL\",\"type\":\"TOOL_RESULT\",\"status\":\"DONE\",\"content\":\"ok\"}\n",
                "{\"step_index\":6,\"source\":\"MODEL\",\"type\":\"THINKING\",\"status\":\"DONE\",\"content\":\"Checking assets\"}\n",
                "{\"step_index\":7,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Yes, logo.png is already in assets/.\"}\n",
                "{\"step_index\":8,\"source\":\"user\",\"status\":\"CANCELLED\",\"content\":\"Aborted turn\"}\n",
                "{\"step_index\":9,\"source\":\"user\",\"status\":\"CANCELED\",\"content\":\"Aborted turn US\"}\n",
                "{\"step_index\":10,\"source\":\"user\",\"status\":\"DONE\",\"content\":\"Thanks!\"}\n"
            ),
        )?;

        let parsed = parse_agy_transcript_file(&tx_path)?;
        assert_eq!(parsed.turns.len(), 3);
        assert_eq!(parsed.turns[0].role, TerminalSessionPreviewRole::User);
        assert_eq!(parsed.turns[0].text, "do we have png already?");
        assert_eq!(
            parsed.first_user_prompt.as_deref(),
            Some("do we have png already?")
        );
        assert_eq!(parsed.turns[1].role, TerminalSessionPreviewRole::Assistant);
        assert_eq!(parsed.turns[1].text, "Yes, logo.png is already in assets/.");
        assert_eq!(parsed.turns[2].role, TerminalSessionPreviewRole::User);
        assert_eq!(parsed.turns[2].text, "Thanks!");

        assert_eq!(
            unwrap_agy_user_text(
                "<CONTEXT_SUMMARY>old</CONTEXT_SUMMARY>\n<USER_REQUEST>\nfirst\n</USER_REQUEST>\n<USER_REQUEST>\nsecond\n</USER_REQUEST>\n<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>"
            ),
            "first\n\nsecond"
        );
        assert_eq!(
            unwrap_agy_user_text(
                "<SYSTEM_MESSAGE>internal</SYSTEM_MESSAGE>\n<ADDITIONAL_METADATA>meta</ADDITIONAL_METADATA>"
            ),
            ""
        );
        assert_eq!(
            unwrap_agy_user_text(
                "<USER_REQUEST>\nExplain <SYSTEM_MESSAGE>foo</SYSTEM_MESSAGE> and <ADDITIONAL_METADATA>bar</ADDITIONAL_METADATA>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>real</ADDITIONAL_METADATA>"
            ),
            "Explain <SYSTEM_MESSAGE>foo</SYSTEM_MESSAGE> and <ADDITIONAL_METADATA>bar</ADDITIONAL_METADATA>"
        );
        assert_eq!(
            unwrap_agy_user_text(
                "<USER_REQUEST>\nFix </USER_REQUEST> parsing\n</USER_REQUEST>\n<ADDITIONAL_METADATA>real </USER_REQUEST></ADDITIONAL_METADATA>"
            ),
            "Fix </USER_REQUEST> parsing"
        );
        assert_eq!(
            unwrap_agy_user_text("Keep <SYSTEM_MESSAGE>unclosed text intact"),
            "Keep <SYSTEM_MESSAGE>unclosed text intact"
        );
        assert_eq!(
            unwrap_agy_user_text("<USER_REQUEST>unclosed prompt <ADDITIONAL_METADATA>still here"),
            "<USER_REQUEST>unclosed prompt <ADDITIONAL_METADATA>still here"
        );
        Ok(())
    }

    #[test]
    fn parses_agy_thinking_double_encoded_tool_calls_fifo_generic_outputs_and_effort()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-agy-rich-blocks-test")?;
        let tx_path = root.path.join("transcript.jsonl");
        fs::write(
            &tx_path,
            concat!(
                "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nInspect Cargo.toml\\n</USER_REQUEST>\"}\n",
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-high\",\"thought_level\":\"high\",\"thinking\":\"Checking files first.\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/Cargo.toml\\\"\",\"StartLine\":\"1\"}},{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"\\\"git status\\\"\"}}]}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-21T21:29:38+01:00\\nCompleted At: 2026-12-21T21:29:40+01:00\\n[workspace]\\nmembers = []\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"ERROR\",\"error\":\"permission denied\",\"content\":\"Created At: 2026-12-21T21:29:41+01:00\\nCompleted At: 2026-12-21T21:29:42+01:00\\nEncountered error\"}\n",
                "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-high\",\"content\":\"Done inspecting.\"}\n"
            ),
        )?;

        let parsed = parse_agy_transcript_file(&tx_path)?;
        assert_eq!(parsed.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(parsed.reasoning_effort, Some(ReasoningEffortLevel::High));
        assert_eq!(parsed.turns.len(), 2);
        assert_eq!(
            parsed.blocks,
            vec![
                TerminalSessionImportBlock::UserText {
                    content: String::from("Inspect Cargo.toml"),
                },
                TerminalSessionImportBlock::Thinking {
                    content: String::from("Checking files first."),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-1-0"),
                    name: String::from("read_file"),
                    input: String::from("{\"Path\":\"/repo/Cargo.toml\",\"StartLine\":\"1\"}"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-1-1"),
                    name: String::from("run_command"),
                    input: String::from("{\"CommandLine\":\"git status\"}"),
                },
                TerminalSessionImportBlock::ToolResult {
                    call_id: String::from("agy-step-1-0"),
                    content: String::from("[workspace]\nmembers = []"),
                },
                TerminalSessionImportBlock::ToolError {
                    call_id: String::from("agy-step-1-1"),
                    message: String::from("permission denied"),
                },
                TerminalSessionImportBlock::AssistantText {
                    content: String::from("Done inspecting."),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn preserves_fifo_on_cancelled_generic_resets_on_user_input_and_unwraps_args_safely()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-agy-fifo-args-test")?;
        let tx_path = root.path.join("transcript.jsonl");
        fs::write(
            &tx_path,
            concat!(
                "{\"step_index\":0,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"Turn 1\"}\n",
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/Cargo.toml\\\"\",\"Count\":\"5\",\"Flag\":\"true\",\"Empty\":\"null\",\"Blob\":\"{\\\"k\\\":1}\"}},{\"name\":\"run_command\",\"args\":\"{\\\"CommandLine\\\":\\\"\\\\\\\"quoted\\\\\\\"\\\",\\\"Retries\\\":\\\"3\\\"}\"},{\"name\":\"orphan_tool\",\"args\":{\"Path\":\"\\\"/repo/orphan.rs\\\"\"}}]}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"CANCELLED\",\"content\":\"ignored\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"cmd output\"}\n",
                "{\"step_index\":4,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"Turn 2\"}\n",
                "{\"step_index\":5,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/next.rs\\\"\"}}]}\n",
                "{\"step_index\":6,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"next output\"}\n",
                "{\"step_index\":7,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"All set.\"}\n"
            ),
        )?;

        let parsed = parse_agy_transcript_file(&tx_path)?;
        assert_eq!(
            parsed.blocks,
            vec![
                TerminalSessionImportBlock::UserText {
                    content: String::from("Turn 1"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-1-0"),
                    name: String::from("read_file"),
                    input: String::from(
                        "{\"Blob\":\"{\\\"k\\\":1}\",\"Count\":\"5\",\"Empty\":\"null\",\"Flag\":\"true\",\"Path\":\"/repo/Cargo.toml\"}"
                    ),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-1-1"),
                    name: String::from("run_command"),
                    input: String::from("{\"CommandLine\":\"\\\"quoted\\\"\",\"Retries\":\"3\"}"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-1-2"),
                    name: String::from("orphan_tool"),
                    input: String::from("{\"Path\":\"/repo/orphan.rs\"}"),
                },
                TerminalSessionImportBlock::ToolError {
                    call_id: String::from("agy-step-1-0"),
                    message: String::from("Cancelled"),
                },
                TerminalSessionImportBlock::ToolResult {
                    call_id: String::from("agy-step-1-1"),
                    content: String::from("cmd output"),
                },
                TerminalSessionImportBlock::UserText {
                    content: String::from("Turn 2"),
                },
                TerminalSessionImportBlock::ToolCall {
                    call_id: String::from("agy-step-5-0"),
                    name: String::from("read_file"),
                    input: String::from("{\"Path\":\"/repo/next.rs\"}"),
                },
                TerminalSessionImportBlock::ToolResult {
                    call_id: String::from("agy-step-5-0"),
                    content: String::from("next output"),
                },
                TerminalSessionImportBlock::AssistantText {
                    content: String::from("All set."),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn read_agy_terminal_transcript_prefers_untruncated_full_transcript_for_web_search_sources()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-agy-full-transcript-import")?;
        let state_home = root.path.join("state");
        let project = root.path.join("workspace/demo");
        fs::create_dir_all(&project)?;

        let vm_state = agentic_vm_project_state_dir(&state_home, "agy", &project)
            .ok_or("failed to compute state dir")?;
        seed_summary_db(
            &vm_state,
            &[(
                "agy-search-full-1",
                "Web search import",
                "Search rust",
                3,
                1_797_843_600,
                "",
                &project,
            )],
        )?;
        let logs_dir = vm_state.join("brain/agy-search-full-1/.system_generated/logs");
        fs::create_dir_all(&logs_dir)?;
        fs::write(
            logs_dir.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust\\\"\"}}]}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30\\nTruncated summary\"}\n"
            ),
        )?;
        fs::write(
            logs_dir.join("transcript_full.jsonl"),
            concat!(
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust\\\"\"}}]}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30\\nFull summary\\n\\nSources:\\n[1] [rust-lang.org](https://www.rust-lang.org/)\"}\n"
            ),
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(None, Some(state_home), BTreeMap::new());
        let found =
            find_agy_terminal_session(std::slice::from_ref(&project), "agy-search-full-1", &env)
                .ok_or("session not found")?;
        let tx = read_agy_terminal_transcript(&found)?;
        assert!(tx.blocks.iter().any(|block| matches!(
            block,
            TerminalSessionImportBlock::ToolResult { content, .. }
                if content.contains("Full summary")
                    && content.contains("[rust-lang.org](https://www.rust-lang.org/)")
        )));
        Ok(())
    }
}
