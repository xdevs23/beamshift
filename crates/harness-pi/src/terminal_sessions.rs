// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_contracts::HarnessId;
use beamshift_harness::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    MAX_DISCOVERY_SCAN_BYTES, MAX_PREVIEW_TURN_CHARS, MAX_TRANSCRIPT_TAIL_BYTES,
    TerminalSessionDiscoveryEnv, TerminalSessionError, TerminalSessionOrigin,
    TerminalSessionPreviewRole, TerminalSessionPreviewTurn, TerminalSessionStore,
    TerminalSessionTranscript, canonical_project_targets, copy_confined_file,
    deduplicate_and_sort_sessions, derive_title_from_prompt, file_modified_ms, is_valid_session_id,
    keep_recent_turns, parse_json_timestamp_ms, read_bounded_head_and_tail_lines,
    resolve_confined_dir, resolve_confined_regular_file, sanitize_preview_text,
};
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::PI_DESCRIPTOR;

pub(crate) struct PiTerminalSessionStore;

pub(crate) static PI_TERMINAL_SESSION_STORE: PiTerminalSessionStore = PiTerminalSessionStore;

impl TerminalSessionStore for PiTerminalSessionStore {
    fn discover_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<DiscoveredTerminalSession> {
        discover_pi_terminal_sessions(project_paths, env)
    }

    fn find_session(
        &self,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        find_pi_terminal_session(project_paths, session_id, env)
    }

    fn read_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError> {
        read_pi_terminal_transcript(session)
    }

    fn prepare_imported_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError> {
        prepare_pi_imported_fork(session, conversation_session_dir)
    }

    fn imported_vm_mount(
        &self,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount> {
        pi_imported_session_vm_mount(request)
    }

    fn allowed_source_roots(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf> {
        let Some(pi_agent_dir) = effective_pi_agent_dir(env) else {
            return Vec::new();
        };
        let sessions_root = pi_agent_dir.join("sessions");
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        for target in canonical_project_targets(project_paths) {
            let Some(target_str) = target.to_str() else {
                continue;
            };
            let dir = sessions_root.join(pi_project_slug(target_str));
            if seen.insert(dir.clone()) {
                roots.push(dir);
            }
        }
        roots
    }
}

fn effective_pi_agent_dir(env: &TerminalSessionDiscoveryEnv) -> Option<PathBuf> {
    env.var_path("PI_CODING_AGENT_DIR")
        .or_else(|| env.home_dir.as_ref().map(|home| home.join(".pi/agent")))
}

#[must_use]
pub(crate) fn pi_project_slug(path: &str) -> String {
    let stripped = path.strip_prefix('/').unwrap_or(path);
    let mut replaced = String::with_capacity(stripped.len() + 4);
    replaced.push_str("--");
    for ch in stripped.chars() {
        if matches!(ch, '/' | '\\' | ':') {
            replaced.push('-');
        } else {
            replaced.push(ch);
        }
    }
    replaced.push_str("--");
    replaced
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiJsonlLine {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timestamp: Option<Value>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    message: Option<PiJsonlMessage>,
}

#[derive(Deserialize)]
struct PiJsonlMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Option<Value>,
}

#[derive(Default)]
struct ParsedPiFile {
    session_id: Option<String>,
    cwd: Option<String>,
    model: Option<String>,
    session_name: Option<String>,
    first_user_prompt: Option<String>,
    last_timestamp_ms: Option<i64>,
    turns: Vec<TerminalSessionPreviewTurn>,
    truncated: bool,
}

#[must_use]
pub(crate) fn discover_pi_terminal_sessions(
    project_paths: &[PathBuf],
    env: &TerminalSessionDiscoveryEnv,
) -> Vec<DiscoveredTerminalSession> {
    let Ok(harness_id) = PI_DESCRIPTOR.harness_id() else {
        return Vec::new();
    };
    let Some(pi_agent_dir) = effective_pi_agent_dir(env) else {
        return Vec::new();
    };
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return Vec::new();
    }

    let sessions_root = pi_agent_dir.join("sessions");
    let mut seen_dirs = HashSet::new();
    let mut sessions = Vec::new();

    for target in &targets {
        let Some(target_str) = target.to_str() else {
            continue;
        };
        let project_dir = sessions_root.join(pi_project_slug(target_str));
        if !seen_dirs.insert(project_dir.clone()) {
            continue;
        }
        let Some(safe_dir) = resolve_confined_dir(&sessions_root, &project_dir) else {
            continue;
        };
        scan_pi_project_dir(&harness_id, &safe_dir, target_str, None, &mut sessions);
    }

    deduplicate_and_sort_sessions(sessions)
}

#[must_use]
pub(crate) fn find_pi_terminal_session(
    project_paths: &[PathBuf],
    session_id: &str,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<DiscoveredTerminalSession> {
    if !is_valid_session_id(session_id) {
        return None;
    }
    let harness_id = PI_DESCRIPTOR.harness_id().ok()?;
    let pi_agent_dir = effective_pi_agent_dir(env)?;
    let targets = canonical_project_targets(project_paths);
    if targets.is_empty() {
        return None;
    }

    let sessions_root = pi_agent_dir.join("sessions");
    let mut seen_dirs = HashSet::new();
    let mut matches = Vec::new();

    for target in &targets {
        let Some(target_str) = target.to_str() else {
            continue;
        };
        let project_dir = sessions_root.join(pi_project_slug(target_str));
        if !seen_dirs.insert(project_dir.clone()) {
            continue;
        }
        let Some(safe_dir) = resolve_confined_dir(&sessions_root, &project_dir) else {
            continue;
        };
        scan_pi_project_dir(
            &harness_id,
            &safe_dir,
            target_str,
            Some(session_id),
            &mut matches,
        );
    }

    deduplicate_and_sort_sessions(matches).into_iter().next()
}

fn scan_pi_project_dir(
    harness_id: &HarnessId,
    safe_dir: &Path,
    target_str: &str,
    target_session_id: Option<&str>,
    out: &mut Vec<DiscoveredTerminalSession>,
) {
    let Ok(entries) = fs::read_dir(safe_dir) else {
        return;
    };
    let mut matching_names = Vec::new();
    let mut others = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".jsonl") else {
            continue;
        };
        if let Some(needle) = target_session_id
            && stem.contains(needle)
        {
            matching_names.push((stem.to_owned(), entry.path()));
        } else {
            others.push((stem.to_owned(), entry.path()));
        }
    }

    for (stem, path) in matching_names {
        if let Some(session) =
            parse_pi_session_candidate(harness_id, safe_dir, target_str, &stem, &path)
            && target_session_id.is_none_or(|wanted| session.session_id == wanted)
        {
            out.push(session);
        }
    }
    if target_session_id.is_some() && !out.is_empty() {
        return;
    }
    for (stem, path) in others {
        if let Some(session) =
            parse_pi_session_candidate(harness_id, safe_dir, target_str, &stem, &path)
            && target_session_id.is_none_or(|wanted| session.session_id == wanted)
        {
            out.push(session);
            if target_session_id.is_some() {
                break;
            }
        }
    }
}

fn parse_pi_session_candidate(
    harness_id: &HarnessId,
    safe_dir: &Path,
    target_str: &str,
    stem: &str,
    candidate_path: &Path,
) -> Option<DiscoveredTerminalSession> {
    let safe_file = resolve_confined_regular_file(safe_dir, candidate_path)?;
    let parsed = match parse_pi_jsonl_file(&safe_file) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(path = %safe_file.display(), error = %err, "failed to parse Pi session file during scan");
            return None;
        }
    };
    if parsed.turns.is_empty() {
        return None;
    }
    let session_id = parsed
        .session_id
        .filter(|id| is_valid_session_id(id))
        .or_else(|| is_valid_session_id(stem).then(|| stem.to_owned()))?;
    let title = parsed
        .session_name
        .as_deref()
        .and_then(derive_title_from_prompt)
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
        session_id,
        title,
        model: parsed.model,
        git_branch: None,
        cwd: parsed.cwd.or_else(|| Some(target_str.to_owned())),
        updated_at_ms,
        turn_count,
        source_root: safe_dir.to_path_buf(),
        source_file: Some(safe_file),
        origin: TerminalSessionOrigin::HostStore,
    })
}

fn parse_pi_jsonl_file(path: &Path) -> Result<ParsedPiFile, std::io::Error> {
    let (lines, truncated) = read_bounded_head_and_tail_lines(
        path,
        MAX_DISCOVERY_SCAN_BYTES / 8,
        MAX_TRANSCRIPT_TAIL_BYTES,
    )?;
    let mut parsed = ParsedPiFile {
        truncated,
        ..ParsedPiFile::default()
    };
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<PiJsonlLine>(trimmed) else {
            continue;
        };
        apply_pi_jsonl_entry(&mut parsed, entry);
    }
    Ok(parsed)
}

fn apply_pi_jsonl_entry(parsed: &mut ParsedPiFile, entry: PiJsonlLine) {
    let ts = entry.timestamp.as_ref().and_then(parse_json_timestamp_ms);
    if let Some(ts_ms) = ts {
        parsed.last_timestamp_ms = Some(
            parsed
                .last_timestamp_ms
                .map_or(ts_ms, |prev| prev.max(ts_ms)),
        );
    }
    match entry.kind.as_deref() {
        Some("session") => {
            if let Some(id) = entry
                .id
                .as_deref()
                .map(str::trim)
                .filter(|id| is_valid_session_id(id))
            {
                parsed.session_id = Some(id.to_owned());
            }
            if let Some(cwd) = entry
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                parsed.cwd = Some(cwd.to_owned());
            }
        }
        Some("model_change") => {
            if let Some(model_id) = entry
                .model_id
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
            {
                let combined = match entry
                    .provider
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    Some(provider) => format!("{provider}/{model_id}"),
                    None => model_id.to_owned(),
                };
                parsed.model = Some(combined);
            }
        }
        Some("session_info") => {
            if let Some(name) = entry
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
            {
                parsed.session_name = Some(name.to_owned());
            }
        }
        Some("message") => {
            let Some(message) = entry.message else {
                return;
            };
            let role = match message.role.as_deref() {
                Some("user") => TerminalSessionPreviewRole::User,
                Some("assistant") => TerminalSessionPreviewRole::Assistant,
                _ => return,
            };
            let Some(content) = message.content.as_ref() else {
                return;
            };
            let text = extract_pi_content(content);
            let clean = sanitize_preview_text(&text, MAX_PREVIEW_TURN_CHARS);
            if clean.is_empty() {
                return;
            }
            if role == TerminalSessionPreviewRole::User && parsed.first_user_prompt.is_none() {
                parsed.first_user_prompt = Some(clean.clone());
            }
            parsed.turns.push(TerminalSessionPreviewTurn {
                role,
                text: clean,
                timestamp_ms: ts,
            });
        }
        _ => {}
    }
}

fn extract_pi_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let Some(obj) = item.as_object() else {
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

pub(crate) fn read_pi_terminal_transcript(
    session: &DiscoveredTerminalSession,
) -> Result<TerminalSessionTranscript, TerminalSessionError> {
    let Some(source_file) = session.source_file.as_deref() else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let Some(safe_file) = resolve_confined_regular_file(&session.source_root, source_file) else {
        return Err(TerminalSessionError::MissingSourceFile {
            session_id: session.session_id.clone(),
        });
    };
    let parsed = parse_pi_jsonl_file(&safe_file).map_err(|source| TerminalSessionError::Io {
        context: "read Pi session transcript",
        source,
    })?;
    let (turns, truncated) = keep_recent_turns(parsed.turns, parsed.truncated);
    Ok(TerminalSessionTranscript {
        session: session.clone(),
        turns,
        truncated,
    })
}

pub(crate) fn prepare_pi_imported_fork(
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
    let file_name = source_file
        .file_name()
        .ok_or(TerminalSessionError::InvalidRelativePath)?;
    let rel = Path::new(file_name);
    copy_confined_file(&session.source_root, rel, conversation_session_dir, rel)?;
    Ok(conversation_session_dir.to_path_buf())
}

#[must_use]
pub(crate) fn pi_imported_session_vm_mount(
    request: &ImportedSessionVmMountRequest<'_>,
) -> Option<ImportedSessionVmMount> {
    let safe_root = resolve_confined_dir(request.source_root, request.source_root)?;
    Some(ImportedSessionVmMount::ReplaceSessionDir {
        host_dir: safe_root,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_harness::{
        TerminalSessionDiscoveryEnv, TerminalSessionOrigin, TerminalSessionPreviewRole,
    };
    use uuid::Uuid;

    use super::{
        discover_pi_terminal_sessions, find_pi_terminal_session, pi_project_slug,
        prepare_pi_imported_fork, read_pi_terminal_transcript,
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
    fn pi_project_slug_matches_launch_script() {
        assert_eq!(
            pi_project_slug("/home/simao/Projects/beamshift"),
            "--home-simao-Projects-beamshift--"
        );
        assert_eq!(pi_project_slug("C:\\work:dir/app"), "--C--work-dir-app--");
    }

    #[test]
    fn discovers_pi_sessions_parses_models_and_prepares_fork()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-pi-import-test")?;
        let pi_dir = root.path.join("pi-agent");
        let project = root.path.join("workspace/demo");
        fs::create_dir_all(&project)?;
        let project_str = project.to_str().ok_or("utf8")?;
        let slug = pi_project_slug(project_str);
        let sess_dir = pi_dir.join("sessions").join(&slug);
        fs::create_dir_all(&sess_dir)?;

        fs::write(
            sess_dir.join("2026-12-21_pi-30a7d5c2.jsonl"),
            format!(
                concat!(
                    "bad-line\n",
                    "{{\"type\":\"session\",\"id\":\"pi-30a7d5c2\",\"cwd\":\"{}\",\"timestamp\":\"2026-12-21T07:00:00Z\"}}\n",
                    "{{\"type\":\"model_change\",\"provider\":\"google\",\"modelId\":\"gemini-4-helium\"}}\n",
                    "{{\"type\":\"message\",\"timestamp\":\"2026-12-21T07:01:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"Benchmark SQLite WAL checkpoint latency\"}}}}\n",
                    "{{\"type\":\"message\",\"timestamp\":\"2026-12-21T07:02:00Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"p99 stayed under 4.2ms.\"}}]}}}}\n"
                ),
                project.display()
            ),
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            None,
            None,
            BTreeMap::from([(
                String::from("PI_CODING_AGENT_DIR"),
                pi_dir.to_string_lossy().into_owned(),
            )]),
        );
        let sessions = discover_pi_terminal_sessions(std::slice::from_ref(&project), &env);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "pi-30a7d5c2");
        assert_eq!(
            sessions[0].title.as_deref(),
            Some("Benchmark SQLite WAL checkpoint latency")
        );
        assert_eq!(sessions[0].model.as_deref(), Some("google/gemini-4-helium"));
        assert_eq!(sessions[0].turn_count, 2);
        assert_eq!(sessions[0].origin, TerminalSessionOrigin::HostStore);

        let direct = find_pi_terminal_session(std::slice::from_ref(&project), "pi-30a7d5c2", &env)
            .ok_or("direct find failed")?;
        assert_eq!(direct.session_id, "pi-30a7d5c2");

        let tx = read_pi_terminal_transcript(&direct)?;
        assert_eq!(tx.turns.len(), 2);
        assert_eq!(tx.turns[0].role, TerminalSessionPreviewRole::User);
        assert_eq!(tx.turns[1].role, TerminalSessionPreviewRole::Assistant);

        let conv_dir = root.path.join("conv-88");
        let forked_root = prepare_pi_imported_fork(&direct, &conv_dir)?;
        assert_eq!(forked_root, conv_dir);
        assert!(conv_dir.join("2026-12-21_pi-30a7d5c2.jsonl").is_file());
        Ok(())
    }
}
