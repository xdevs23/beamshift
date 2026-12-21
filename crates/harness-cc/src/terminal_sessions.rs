// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_contracts::HarnessId;
use beamshift_harness::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    ImportedSessionVmRule, MAX_DISCOVERY_SCAN_BYTES, MAX_PREVIEW_TURN_CHARS,
    MAX_TRANSCRIPT_TAIL_BYTES, TerminalSessionDiscoveryEnv, TerminalSessionError,
    TerminalSessionOrigin, TerminalSessionPreviewRole, TerminalSessionPreviewTurn,
    TerminalSessionStore, TerminalSessionTranscript, canonical_project_targets, copy_confined_file,
    deduplicate_and_sort_sessions, derive_title_from_prompt, file_modified_ms, is_valid_session_id,
    keep_recent_turns, parse_json_timestamp_ms, read_bounded_head_and_tail_lines,
    resolve_confined_dir, resolve_confined_regular_file, sanitize_preview_text,
};
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::CC_DESCRIPTOR;

const MAX_SLUG_LEN: usize = 200;
const BASE36_DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

pub(crate) struct ClaudeTerminalSessionStore;

pub(crate) static CLAUDE_TERMINAL_SESSION_STORE: ClaudeTerminalSessionStore =
    ClaudeTerminalSessionStore;

impl TerminalSessionStore for ClaudeTerminalSessionStore {
    fn discover_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<DiscoveredTerminalSession> {
        discover_claude_terminal_sessions(project_paths, env)
    }

    fn find_session(
        &self,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        find_claude_terminal_session(project_paths, session_id, env)
    }

    fn read_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        read_claude_terminal_transcript(session)
    }

    fn prepare_imported_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        prepare_claude_imported_fork(session, conversation_session_dir)
    }

    fn imported_vm_mount(
        &self,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        claude_imported_session_vm_mount(request)
    }

    fn allowed_source_roots(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        let Some(claude_dir) = effective_claude_config_dir(env) else {
            return Vec::new();
        };
        let projects_root = claude_dir.join("projects");
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        for target in canonical_project_targets(project_paths) {
            let Some(target_str) = target.to_str() else {
                continue;
            };
            let dir = projects_root.join(claude_project_slug(target_str));
            if seen.insert(dir.clone()) {
                roots.push(dir);
            }
        }
        roots
    }
}

fn effective_claude_config_dir(env: &TerminalSessionDiscoveryEnv) -> Option<PathBuf> {
    env.var_path("CLAUDE_CONFIG_DIR")
        .or_else(|| env.home_dir.as_ref().map(|home| home.join(".claude")))
}

#[must_use]
pub(crate) fn claude_project_slug(path: &str) -> String {
    let slug: String = path
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    if slug.len() <= MAX_SLUG_LEN {
        return slug;
    }
    let hash = js_string_hash(path).unsigned_abs();
    format!("{}-{}", &slug[..MAX_SLUG_LEN], to_base36(u64::from(hash)))
}

fn js_string_hash(text: &str) -> i32 {
    let mut acc: i32 = 0;
    for ch in text.chars() {
        let code = i32::try_from(u32::from(ch)).unwrap_or(0);
        acc = acc.wrapping_mul(31).wrapping_add(code);
    }
    acc
}

fn to_base36(mut value: u64) -> String {
    if value == 0 {
        return String::from("0");
    }
    let mut digits = Vec::new();
    while value > 0 {
        let rem = usize::try_from(value % 36).unwrap_or(0);
        digits.push(char::from(BASE36_DIGITS[rem]));
        value /= 36;
    }
    digits.into_iter().rev().collect()
}

#[derive(Deserialize)]
struct ClaudeJsonlLine {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default, rename = "gitBranch")]
    git_branch: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default, rename = "isSidechain")]
    is_sidechain: bool,
    #[serde(default, rename = "isMeta")]
    is_meta: bool,
    #[serde(default, rename = "customTitle")]
    custom_title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    message: Option<ClaudeJsonlMessage>,
}

#[derive(Deserialize)]
struct ClaudeJsonlMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Default)]
struct ParsedClaudeFile {
    custom_title: Option<String>,
    summary_title: Option<String>,
    first_user_prompt: Option<String>,
    model: Option<String>,
    git_branch: Option<String>,
    cwd: Option<String>,
    last_timestamp_ms: Option<i64>,
    is_sidechain: bool,
    last_assistant_message_id: Option<String>,
    turns: Vec<TerminalSessionPreviewTurn>,
    truncated: bool,
}

#[must_use]
pub(crate) fn discover_claude_terminal_sessions(
    project_paths: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<DiscoveredTerminalSession> {
    let Ok(harness_id) = CC_DESCRIPTOR.harness_id() else {
        return Vec::new();
    };
    let Some(claude_dir) = effective_claude_config_dir(env) else {
        return Vec::new();
    };
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return Vec::new();
    }

    let projects_root = claude_dir.join("projects");
    let mut seen_dirs = HashSet::new();
    let mut sessions = Vec::new();

    for target in &targets {
        let Some(target_str) = target.to_str() else {
            continue;
        };
        let slug = claude_project_slug(target_str);
        let project_dir = projects_root.join(&slug);
        if !seen_dirs.insert(project_dir.clone()) {
            continue;
        }
        let Some(safe_dir) = resolve_confined_dir(&projects_root, &project_dir) else {
            continue;
        };
        scan_claude_project_dir(&harness_id, &safe_dir, target_str, &mut sessions);
    }

    deduplicate_and_sort_sessions(sessions)
}

#[must_use]
pub(crate) fn find_claude_terminal_session(
    project_paths: &[PathBuf],
    session_id: &str,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(session_id) || session_id.starts_with("agent-") {
        return None;
    }
    let harness_id = CC_DESCRIPTOR.harness_id().ok()?;
    let claude_dir = effective_claude_config_dir(env)?;
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return None;
    }

    let projects_root = claude_dir.join("projects");
    let mut seen_dirs = HashSet::new();
    let mut matches = Vec::new();

    for target in &targets {
        let Some(target_str) = target.to_str() else {
            continue;
        };
        let project_dir = projects_root.join(claude_project_slug(target_str));
        if !seen_dirs.insert(project_dir.clone()) {
            continue;
        }
        let Some(safe_dir) = resolve_confined_dir(&projects_root, &project_dir) else {
            continue;
        };
        let candidate = safe_dir.join(format!("{session_id}.jsonl"));
        if let Some(session) = parse_claude_session_candidate(
            &harness_id,
            &safe_dir,
            target_str,
            session_id,
            &candidate,
        ) {
            matches.push(session);
        }
    }

    deduplicate_and_sort_sessions(matches).into_iter().next()
}

fn scan_claude_project_dir(
    harness_id: &HarnessId,
    safe_dir: &Path,
    target_str: &str,
    out: &mut Vec<DiscoveredTerminalSession>,
) {
    let Ok(entries) = fs::read_dir(safe_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let is_jsonl = Path::new(name_str)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
        if name_str.starts_with("agent-") || !is_jsonl {
            continue;
        }
        let Some(stem) = Path::new(name_str).file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(session) =
            parse_claude_session_candidate(harness_id, safe_dir, target_str, stem, &entry.path())
        {
            out.push(session);
        }
    }
}

fn parse_claude_session_candidate(
    harness_id: &HarnessId,
    safe_dir: &Path,
    target_str: &str,
    stem: &str,
    candidate_path: &Path,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(stem) {
        return None;
    }
    let safe_file = resolve_confined_regular_file(safe_dir, candidate_path)?;
    let parsed = match parse_claude_jsonl_file(&safe_file) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(path = %safe_file.display(), error = %err, "failed to parse Claude session file during scan");
            return None;
        }
    };
    if parsed.is_sidechain || parsed.turns.is_empty() {
        return None;
    }
    let title = parsed
        .custom_title
        .as_deref()
        .and_then(derive_title_from_prompt)
        .or_else(|| {
            parsed
                .summary_title
                .as_deref()
                .and_then(derive_title_from_prompt)
        })
        .or_else(|| {
            parsed
                .first_user_prompt
                .as_deref()
                .and_then(derive_title_from_prompt)
        });
    let updated_at_ms = parsed
        .last_timestamp_ms
        .or_else(|| file_modified_ms(&safe_file));
    let turn_count = u32::try_from(parsed.turns.len()).unwrap_or(u32::MAX);
    Some(DiscoveredTerminalSession {
        harness: harness_id.clone(),
        session_id: stem.to_owned(),
        title,
        model: parsed.model,
        git_branch: parsed.git_branch,
        cwd: parsed.cwd.or_else(|| Some(target_str.to_owned())),
        updated_at_ms,
        turn_count,
        source_root: safe_dir.to_path_buf(),
        source_file: Some(safe_file),
        origin: TerminalSessionOrigin::HostStore,
    })
}

fn parse_claude_jsonl_file(path: &Path) -> Result<ParsedClaudeFile, std::io::Error> {
    let (lines, truncated) = read_bounded_head_and_tail_lines(
        path,
        MAX_DISCOVERY_SCAN_BYTES / 8,
        MAX_TRANSCRIPT_TAIL_BYTES,
    )?;
    let mut parsed = ParsedClaudeFile {
        truncated,
        ..ParsedClaudeFile::default()
    };
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<ClaudeJsonlLine>(trimmed) else {
            continue;
        };
        if entry.is_sidechain {
            parsed.is_sidechain = true;
            return Ok(parsed);
        }
        apply_claude_jsonl_entry(&mut parsed, &entry);
    }
    Ok(parsed)
}

fn apply_claude_jsonl_entry(parsed: &mut ParsedClaudeFile, entry: &ClaudeJsonlLine) {
    let ts = apply_claude_entry_metadata(parsed, entry);
    if entry.is_meta {
        return;
    }
    let Some(message) = entry.message.as_ref() else {
        return;
    };
    apply_claude_message_turn(parsed, entry.kind.as_deref(), message, ts);
}

fn apply_claude_entry_metadata(
    parsed: &mut ParsedClaudeFile,
    entry: &ClaudeJsonlLine,
) -> Option<i64> {
    if let Some(branch) = entry
        .git_branch
        .as_deref()
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && *branch != "HEAD")
    {
        parsed.git_branch = Some(branch.to_owned());
    }
    if let Some(cwd) = entry
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        parsed.cwd = Some(cwd.to_owned());
    }
    let ts = entry.timestamp.as_ref().and_then(parse_json_timestamp_ms);
    if let Some(ts_ms) = ts {
        parsed.last_timestamp_ms = Some(
            parsed
                .last_timestamp_ms
                .map_or(ts_ms, |prev| prev.max(ts_ms)),
        );
    }
    if let Some(custom) = entry
        .custom_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        parsed.custom_title = Some(custom.to_owned());
    }
    if entry.kind.as_deref() == Some("summary")
        && let Some(summary) = entry
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
    {
        parsed.summary_title = Some(summary.to_owned());
    }
    ts
}

fn apply_claude_message_turn(
    parsed: &mut ParsedClaudeFile,
    entry_kind: Option<&str>,
    message: &ClaudeJsonlMessage,
    ts: Option<i64>,
) {
    if let Some(model) = message
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty() && *model != "<synthetic>")
    {
        parsed.model = Some(model.to_owned());
    }
    let role_str = message.role.as_deref().or(entry_kind).unwrap_or("");
    let role = match role_str {
        "user" => TerminalSessionPreviewRole::User,
        "assistant" => TerminalSessionPreviewRole::Assistant,
        _ => return,
    };
    let Some(content) = message.content.as_ref() else {
        return;
    };
    let text = extract_claude_content_text(content);
    let clean = sanitize_preview_text(&text, MAX_PREVIEW_TURN_CHARS);
    if clean.is_empty() {
        return;
    }
    if role == TerminalSessionPreviewRole::Assistant {
        let msg_id = message
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        if msg_id.is_some()
            && parsed.last_assistant_message_id == msg_id
            && let Some(last_turn) = parsed.turns.last_mut()
            && last_turn.role == TerminalSessionPreviewRole::Assistant
        {
            if !last_turn.text.ends_with(&clean) {
                let merged = format!("{}\n{clean}", last_turn.text);
                last_turn.text = sanitize_preview_text(&merged, MAX_PREVIEW_TURN_CHARS);
            }
            if ts.is_some() {
                last_turn.timestamp_ms = ts;
            }
            return;
        }
        parsed.last_assistant_message_id = msg_id;
    } else {
        parsed.last_assistant_message_id = None;
        if parsed.first_user_prompt.is_none() {
            parsed.first_user_prompt = Some(clean.clone());
        }
    }
    parsed.turns.push(TerminalSessionPreviewTurn {
        role,
        text: clean,
        timestamp_ms: ts,
    });
}

fn extract_claude_content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                let Some(obj) = block.as_object() else {
                    continue;
                };
                if obj.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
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

pub(crate) fn read_claude_terminal_transcript(
    session: &DiscoveredTerminalSession,
) -> Result<TerminalSessionTranscript, TerminalSessionError> {
    let source_file = session.source_file.clone().unwrap_or_else(|| {
        session
            .source_root
            .join(format!("{}.jsonl", session.session_id))
    });
    let Some(safe_file) = resolve_confined_regular_file(&session.source_root, &source_file) else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let parsed =
        parse_claude_jsonl_file(&safe_file).map_err(|source| TerminalSessionError::Io {
            context: "read Claude session transcript",
            source,
        })?;
    let (turns, truncated) = keep_recent_turns(parsed.turns, parsed.truncated);
    Ok(TerminalSessionTranscript {
        session: session.clone(),
        turns,
        truncated,
    })
}

pub(crate) fn prepare_claude_imported_fork(
    session: &DiscoveredTerminalSession,
    conversation_session_dir: &Path,
) -> Result<PathBuf, TerminalSessionError> {
    if !is_valid_session_id(&session.session_id) {
        return Err(TerminalSessionError::InvalidSessionId);
    }
    let file_name = session
        .source_file
        .as_deref()
        .and_then(Path::file_name)
        .map_or_else(
            || PathBuf::from(format!("{}.jsonl", session.session_id)),
            PathBuf::from,
        );
    let target_root = conversation_session_dir.join("cc-project");
    copy_confined_file(&session.source_root, &file_name, &target_root, &file_name)?;
    Ok(target_root)
}

#[must_use]
pub(crate) fn claude_imported_session_vm_mount(
    request: &ImportedSessionVmMountRequest<'_>,
) -> Option<ImportedSessionVmMount> {
    let claude_dir = effective_claude_config_dir(request.env)?;
    let project_str = request.coding_project_dir.to_str()?;
    let slug = claude_project_slug(project_str);
    let safe_root = resolve_confined_dir(request.source_root, request.source_root)?;
    Some(ImportedSessionVmMount::RwRules(vec![
        ImportedSessionVmRule {
            namespace_dst: claude_dir.join("projects").join(slug),
            host_src: safe_root,
        },
    ]))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_harness::{
        ImportedSessionVmMount, ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv,
        TerminalSessionOrigin, TerminalSessionPreviewRole,
    };
    use uuid::Uuid;

    use super::{
        claude_imported_session_vm_mount, claude_project_slug, discover_claude_terminal_sessions,
        find_claude_terminal_session, prepare_claude_imported_fork,
        read_claude_terminal_transcript,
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

    #[test]
    fn claude_project_slug_matches_python_script_for_short_and_long_paths() {
        assert_eq!(
            claude_project_slug("/home/simao/Projects/beamshift"),
            "-home-simao-Projects-beamshift"
        );
        let long_path = format!("/home/simao/{}", "segment_with_chars/".repeat(15));
        let slug = claude_project_slug(&long_path);
        assert!(slug.len() > 200);
        assert_eq!(
            &slug[..200],
            &long_path
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect::<String>()[..200]
        );
        assert!(slug[200..].starts_with('-'));
        assert!(
            slug[201..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        );
    }

    #[test]
    fn uses_filename_stem_as_authoritative_id_dedups_streamed_chunks_and_honors_claude_config_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-cc-import-test")?;
        let custom_claude_dir = root.path.join("custom-claude");
        let project = root.path.join("workspace/app");
        fs::create_dir_all(&project)?;
        let project_str = project.to_str().ok_or("utf8")?;
        let slug = claude_project_slug(project_str);
        let store_dir = custom_claude_dir.join("projects").join(&slug);
        fs::create_dir_all(&store_dir)?;

        fs::write(
            store_dir.join("stem-authoritative-id.jsonl"),
            concat!(
                "{corrupt json line\n",
                "{\"type\":\"user\",\"sessionId\":\"inner-stale-parent-id\",\"gitBranch\":\"feat/import\",\"cwd\":\"/workspace/app\",\"timestamp\":\"2026-12-21T08:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Debug VM shutdown race\"}}\n",
                "{\"type\":\"assistant\",\"sessionId\":\"inner-stale-parent-id\",\"timestamp\":\"2026-12-21T08:04:00Z\",\"message\":{\"id\":\"msg_01\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[{\"type\":\"text\",\"text\":\"Wait on child reap\"}]}}\n",
                "{\"type\":\"assistant\",\"sessionId\":\"inner-stale-parent-id\",\"timestamp\":\"2026-12-21T08:05:00Z\",\"message\":{\"id\":\"msg_01\",\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[{\"type\":\"text\",\"text\":\"before removing dir.\"}]}}\n"
            ),
        )?;
        fs::write(
            store_dir.join("agent-sub-1.jsonl"),
            "{\"type\":\"user\",\"sessionId\":\"agent-sub-1\",\"message\":{\"role\":\"user\",\"content\":\"Subagent\"}}\n",
        )?;
        fs::write(
            store_dir.join("sidechain-1.jsonl"),
            "{\"type\":\"user\",\"isSidechain\":true,\"sessionId\":\"sidechain-1\",\"message\":{\"role\":\"user\",\"content\":\"Sidechain\"}}\n",
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            Some(root.path.join("unused-home")),
            None,
            BTreeMap::from([(
                String::from("CLAUDE_CONFIG_DIR"),
                custom_claude_dir.to_string_lossy().into_owned(),
            )]),
        );
        let sessions = discover_claude_terminal_sessions(std::slice::from_ref(&project), &env);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "stem-authoritative-id");
        assert_eq!(sessions[0].title.as_deref(), Some("Debug VM shutdown race"));
        assert_eq!(sessions[0].git_branch.as_deref(), Some("feat/import"));
        assert_eq!(sessions[0].model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(sessions[0].turn_count, 2);
        assert_eq!(sessions[0].origin, TerminalSessionOrigin::HostStore);

        let direct = find_claude_terminal_session(
            std::slice::from_ref(&project),
            "stem-authoritative-id",
            &env,
        )
        .ok_or("direct find failed")?;
        assert_eq!(direct.session_id, "stem-authoritative-id");

        let tx = read_claude_terminal_transcript(&direct)?;
        assert_eq!(tx.turns.len(), 2);
        assert_eq!(tx.turns[0].role, TerminalSessionPreviewRole::User);
        assert_eq!(tx.turns[1].role, TerminalSessionPreviewRole::Assistant);
        assert!(tx.turns[1].text.contains("Wait on child reap"));
        assert!(tx.turns[1].text.contains("before removing dir."));

        let fork_dir = root.path.join("conv-12");
        let forked_root = prepare_claude_imported_fork(&direct, &fork_dir)?;
        assert!(forked_root.join("stem-authoritative-id.jsonl").is_file());

        let mount = claude_imported_session_vm_mount(&ImportedSessionVmMountRequest {
            session_id: "stem-authoritative-id",
            source_root: &forked_root,
            coding_project_dir: &project,
            workspace_dir: &fork_dir,
            env: &env,
        })
        .ok_or("expected CC RwRules")?;
        let ImportedSessionVmMount::RwRules(rules) = mount else {
            return Err("expected RwRules for CC".into());
        };
        assert_eq!(rules.len(), 1);
        assert_eq!(
            rules[0].namespace_dst,
            custom_claude_dir.join("projects").join(&slug)
        );
        Ok(())
    }
}
