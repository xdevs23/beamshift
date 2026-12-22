// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::UNIX_EPOCH;

use beamshift_confined_fs::{
    ConfinedDir, ConfinedOpenError, ConfinedPathError, open_confined_regular_file,
};
use beamshift_contracts::{HarnessId, MAX_CONVERSATION_TITLE_CHARS, ReasoningEffortLevel};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_DISCOVERY_SCAN_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TRANSCRIPT_TAIL_BYTES: usize = 512 * 1024;
pub const MAX_TRANSCRIPT_PREVIEW_TURNS: usize = 40;
pub const MAX_PREVIEW_TURN_CHARS: usize = 4_000;
pub const MAX_IMPORT_THINKING_CHARS: usize = 8_000;
pub const MAX_IMPORT_TOOL_OUTPUT_CHARS: usize = 8_000;
pub const MAX_IMPORT_TOOL_INPUT_CHARS: usize = 16_000;
pub const MAX_IMPORT_TOOL_META_CHARS: usize = 256;
const COMPACT_TOOL_INPUT_FIELD_CHARS: usize = 1_024;
const TIGHT_TOOL_INPUT_FIELD_CHARS: usize = 256;
const FALLBACK_TOOL_INPUT_FIELD_CHARS: usize = 64;
const PRESENTATION_TOOL_INPUT_KEYS: [&str; 11] = [
    "Path",
    "path",
    "file_path",
    "CommandLine",
    "command",
    "cmd",
    "ServerName",
    "ToolName",
    "query",
    "url",
    "pattern",
];
const MAX_SESSION_ID_BYTES: usize = 256;

#[derive(Debug)]
pub enum TerminalSessionError {
    InvalidSessionId,
    Unsupported {
        harness: HarnessId,
    },
    NotFound {
        session_id: String,
    },
    MissingSourceFile {
        session_id: String,
    },
    InvalidRelativePath,
    ConfinedOpen {
        source: ConfinedOpenError,
    },
    ConfinedPath {
        source: ConfinedPathError,
    },
    Io {
        context: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for TerminalSessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSessionId => formatter.write_str("invalid terminal session id"),
            Self::Unsupported { harness } => {
                write!(
                    formatter,
                    "terminal session import is not supported by {harness}"
                )
            }
            Self::NotFound { session_id } => {
                write!(formatter, "terminal session '{session_id}' not found")
            }
            Self::MissingSourceFile { session_id } => {
                write!(
                    formatter,
                    "source session file is missing for '{session_id}'"
                )
            }
            Self::InvalidRelativePath => {
                formatter.write_str("session path is not a safe relative path")
            }
            Self::ConfinedOpen { source } => {
                write!(formatter, "failed to open confined session file: {source}")
            }
            Self::ConfinedPath { source } => {
                write!(formatter, "invalid confined session directory: {source}")
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
        }
    }
}

impl Error for TerminalSessionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfinedOpen { source } => Some(source),
            Self::ConfinedPath { source } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::InvalidSessionId
            | Self::Unsupported { .. }
            | Self::NotFound { .. }
            | Self::MissingSourceFile { .. }
            | Self::InvalidRelativePath => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalSessionOrigin {
    AgenticVmProjectState,
    HostStore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalSessionPreviewRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSessionPreviewTurn {
    pub role: TerminalSessionPreviewRole,
    pub text: String,
    pub timestamp_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalSessionImportBlock {
    UserText {
        content: String,
    },
    AssistantText {
        content: String,
    },
    Thinking {
        content: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: String,
    },
    ToolResult {
        call_id: String,
        content: String,
    },
    ToolError {
        call_id: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredTerminalSession {
    pub harness: HarnessId,
    pub session_id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    pub git_branch: Option<String>,
    pub cwd: Option<String>,
    pub updated_at_ms: Option<i64>,
    pub turn_count: u32,
    pub source_root: PathBuf,
    pub source_file: Option<PathBuf>,
    pub origin: TerminalSessionOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSessionTranscript {
    pub session: DiscoveredTerminalSession,
    pub turns: Vec<TerminalSessionPreviewTurn>,
    pub blocks: Vec<TerminalSessionImportBlock>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedSessionVmRule {
    pub namespace_dst: PathBuf,
    pub host_src: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedSessionVmMount {
    ReplaceSessionDir {
        host_dir: PathBuf,
    },
    RwShare {
        host_src: PathBuf,
        guest_dst: PathBuf,
    },
    RwRules(Vec<ImportedSessionVmRule>),
}

pub struct ImportedSessionVmMountRequest<'a> {
    pub session_id: &'a str,
    pub source_root: &'a Path,
    pub coding_project_dir: &'a Path,
    pub env: &'a TerminalSessionDiscoveryEnv,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalSessionDiscoveryEnv {
    pub home_dir: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub env_overrides: Option<BTreeMap<String, String>>,
}

impl TerminalSessionDiscoveryEnv {
    #[must_use]
    pub fn from_process_env() -> Self {
        Self {
            home_dir: non_empty_env_path("HOME"),
            xdg_state_home: non_empty_env_path("XDG_STATE_HOME"),
            env_overrides: None,
        }
    }

    #[must_use]
    pub fn isolated(
        home_dir: Option<PathBuf>,
        xdg_state_home: Option<PathBuf>,
        env_overrides: BTreeMap<String, String>,
    ) -> Self {
        Self {
            home_dir,
            xdg_state_home,
            env_overrides: Some(env_overrides),
        }
    }

    #[must_use]
    pub fn var_path(&self, key: &str) -> Option<PathBuf> {
        if let Some(overrides) = self.env_overrides.as_ref() {
            let value = overrides.get(key)?;
            return (!value.is_empty()).then(|| PathBuf::from(value));
        }
        non_empty_env_path(key)
    }

    #[must_use]
    pub fn effective_xdg_state_home(&self) -> Option<PathBuf> {
        self.xdg_state_home
            .clone()
            .or_else(|| self.home_dir.as_ref().map(|home| home.join(".local/state")))
    }
}

pub trait TerminalSessionStore: Send + Sync {
    fn discover_sessions(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<DiscoveredTerminalSession>;

    fn find_session(
        &self,
        project_paths: &[PathBuf],
        session_id: &str,
        env: &TerminalSessionDiscoveryEnv,
    ) -> Option<DiscoveredTerminalSession> {
        self.discover_sessions(project_paths, env)
            .into_iter()
            .find(|item| item.session_id == session_id)
    }

    fn read_transcript(
        &self,
        session: &DiscoveredTerminalSession,
    ) -> Result<TerminalSessionTranscript, TerminalSessionError>;

    fn prepare_imported_fork(
        &self,
        session: &DiscoveredTerminalSession,
        conversation_session_dir: &Path,
    ) -> Result<PathBuf, TerminalSessionError>;

    fn imported_vm_mount(
        &self,
        request: &ImportedSessionVmMountRequest<'_>,
    ) -> Option<ImportedSessionVmMount>;

    fn allowed_source_roots(
        &self,
        project_paths: &[PathBuf],
        env: &TerminalSessionDiscoveryEnv,
    ) -> Vec<PathBuf>;
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(key)?;
    (!raw.is_empty()).then(|| PathBuf::from(raw))
}

#[must_use]
pub fn is_valid_session_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SESSION_ID_BYTES {
        return false;
    }
    if matches!(bytes[0], b'-' | b'.') || raw.contains("..") {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[must_use]
pub fn deduplicate_and_sort_sessions(
    sessions: Vec<DiscoveredTerminalSession>,
) -> Vec<DiscoveredTerminalSession> {
    let mut dedup: HashMap<(HarnessId, String), DiscoveredTerminalSession> = HashMap::new();
    for item in sessions {
        let key = (item.harness.clone(), item.session_id.clone());
        let replace = dedup
            .get(&key)
            .is_none_or(|existing| item.updated_at_ms > existing.updated_at_ms);
        if replace {
            drop(dedup.insert(key, item));
        }
    }
    let mut out: Vec<DiscoveredTerminalSession> = dedup.into_values().collect();
    out.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| left.harness.as_str().cmp(right.harness.as_str()))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
    out
}

#[must_use]
pub fn agentic_vm_project_state_dir(
    state_home: &Path,
    harness_subdir: &str,
    project_path: &Path,
) -> Option<PathBuf> {
    let path_str = project_path.to_str()?;
    if path_str.is_empty() {
        return None;
    }
    let stripped = path_str.strip_prefix('/').unwrap_or(path_str);
    let slug = stripped.replace('/', "-");
    let digest = Sha256::digest(path_str.as_bytes());
    let mut hash_hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        if write!(&mut hash_hex, "{byte:02x}").is_err() {
            return None;
        }
    }
    Some(
        state_home
            .join("agentic-vm")
            .join(harness_subdir)
            .join(format!("{slug}-{hash_hex}")),
    )
}

#[must_use]
pub fn canonical_project_targets(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for path in paths {
        let trimmed = strip_trailing_slashes(path);
        if seen.insert(trimmed.clone()) {
            targets.push(trimmed);
        }
        if let Ok(canon) = fs::canonicalize(path) {
            let clean = strip_trailing_slashes(&canon);
            if seen.insert(clean.clone()) {
                targets.push(clean);
            }
        }
    }
    targets
}

#[must_use]
pub fn path_matches_targets(candidate: &str, targets: &[PathBuf]) -> bool {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return false;
    }
    let raw_path = strip_trailing_slashes(Path::new(trimmed));
    if targets.iter().any(|target| target == &raw_path) {
        return true;
    }
    if let Ok(canon) = fs::canonicalize(&raw_path) {
        let clean = strip_trailing_slashes(&canon);
        return targets.iter().any(|target| target == &clean);
    }
    false
}

fn strip_trailing_slashes(path: &Path) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "/" {
        return PathBuf::from("/");
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

#[must_use]
pub fn resolve_confined_regular_file(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let root_meta = fs::symlink_metadata(root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let file_meta = fs::symlink_metadata(candidate).ok()?;
    if file_meta.file_type().is_symlink() || !file_meta.is_file() {
        return None;
    }
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_file = fs::canonicalize(candidate).ok()?;
    canon_file.starts_with(&canon_root).then_some(canon_file)
}

#[must_use]
pub fn resolve_confined_dir(root: &Path, candidate: &Path) -> Option<PathBuf> {
    let root_meta = fs::symlink_metadata(root).ok()?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return None;
    }
    let dir_meta = fs::symlink_metadata(candidate).ok()?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return None;
    }
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_dir = fs::canonicalize(candidate).ok()?;
    canon_dir.starts_with(&canon_root).then_some(canon_dir)
}

pub fn read_bounded_bytes(path: &Path, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    let file = File::open(path)?;
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let mut reader = file.take(limit.saturating_add(1));
    let mut buffer = Vec::new();
    let bytes_read = reader.read_to_end(&mut buffer)?;
    let truncated = bytes_read > max_bytes;
    if truncated {
        buffer.truncate(max_bytes);
    }
    Ok((buffer, truncated))
}

pub fn read_bounded_head_and_tail_lines(
    path: &Path,
    head_bytes: usize,
    tail_bytes: usize,
) -> io::Result<(Vec<String>, bool)> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let combined_limit = u64::try_from(head_bytes.saturating_add(tail_bytes)).unwrap_or(u64::MAX);
    if file_len <= combined_limit {
        let mut raw = Vec::new();
        let bytes_read = file.read_to_end(&mut raw)?;
        raw.truncate(bytes_read);
        let text = String::from_utf8_lossy(&raw);
        let lines = text.lines().map(str::to_owned).collect();
        return Ok((lines, false));
    }

    let mut head_buf = vec![0_u8; head_bytes];
    let head_read = file.read(&mut head_buf)?;
    head_buf.truncate(head_read);
    let head_text = String::from_utf8_lossy(&head_buf);
    let mut lines: Vec<String> = head_text.lines().map(str::to_owned).collect();
    if head_read == head_bytes && !head_text.ends_with('\n') && !lines.is_empty() {
        drop(lines.pop());
    }

    let tail_u64 = u64::try_from(tail_bytes).unwrap_or(u64::MAX);
    let start_offset = file_len.saturating_sub(tail_u64);
    let seeked = file.seek(SeekFrom::Start(start_offset))?;
    debug_assert_eq!(seeked, start_offset);
    let mut tail_buf = Vec::new();
    let tail_read = file.take(tail_u64).read_to_end(&mut tail_buf)?;
    tail_buf.truncate(tail_read);
    let tail_text = String::from_utf8_lossy(&tail_buf);
    let skip_partial = usize::from(start_offset > 0);
    lines.extend(tail_text.lines().skip(skip_partial).map(str::to_owned));
    Ok((lines, true))
}

#[must_use]
pub fn file_modified_ms(path: &Path) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_millis()).ok()
}

#[must_use]
pub fn finite_positive_f64_to_i64(value: f64) -> Option<i64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let truncated = value.trunc();
    if truncated == 0.0 {
        return Some(0);
    }
    let bits = truncated.to_bits();
    let biased_exp = u16::try_from((bits >> 52) & 0x7ff).ok()?;
    let exponent = i32::from(biased_exp) - 1023;
    if !(0..=62).contains(&exponent) {
        return None;
    }
    let significand = (bits & ((1_u64 << 52) - 1)) | (1_u64 << 52);
    let integer = if exponent >= 52 {
        let shift = u32::try_from(exponent - 52).ok()?;
        significand.checked_shl(shift)?
    } else {
        let shift = u32::try_from(52 - exponent).ok()?;
        significand >> shift
    };
    i64::try_from(integer).ok()
}

#[must_use]
pub fn parse_rfc3339_millis(raw: &str) -> Option<i64> {
    jiff::Timestamp::from_str(raw.trim())
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

#[must_use]
pub fn parse_json_timestamp_ms(value: &Value) -> Option<i64> {
    match value {
        Value::String(raw) => parse_rfc3339_millis(raw),
        Value::Number(num) => {
            let raw = num.as_i64()?;
            if raw <= 0 {
                None
            } else if raw < 10_000_000_000 {
                raw.checked_mul(1_000)
            } else {
                Some(raw)
            }
        }
        _ => None,
    }
}

#[must_use]
pub fn sanitize_preview_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return out;
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[must_use]
pub fn derive_title_from_prompt(prompt: &str) -> Option<String> {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut collapsed = String::with_capacity(first_line.len().min(MAX_CONVERSATION_TITLE_CHARS));
    let mut in_space = false;
    for ch in first_line.chars() {
        if ch.is_whitespace() {
            in_space = true;
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if in_space && !collapsed.is_empty() {
            collapsed.push(' ');
        }
        in_space = false;
        collapsed.push(ch);
    }
    if collapsed.is_empty() {
        return None;
    }
    Some(sanitize_preview_text(
        &collapsed,
        MAX_CONVERSATION_TITLE_CHARS,
    ))
}

#[must_use]
pub fn keep_recent_turns(
    mut turns: Vec<TerminalSessionPreviewTurn>,
    already_truncated: bool,
) -> (Vec<TerminalSessionPreviewTurn>, bool) {
    if turns.len() > MAX_TRANSCRIPT_PREVIEW_TURNS {
        let drop_count = turns.len() - MAX_TRANSCRIPT_PREVIEW_TURNS;
        drop(turns.drain(..drop_count));
        (turns, true)
    } else {
        (turns, already_truncated)
    }
}

#[must_use]
pub fn bound_import_tool_meta(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_IMPORT_TOOL_META_CHARS).collect())
}

const fn is_dialogue_import_block(block: &TerminalSessionImportBlock) -> bool {
    matches!(
        block,
        TerminalSessionImportBlock::UserText { .. }
            | TerminalSessionImportBlock::AssistantText { .. }
    )
}

fn find_unpaired_tool_skip_start(blocks: &[TerminalSessionImportBlock], start: usize) -> usize {
    let mut dropped_calls: HashMap<&str, usize> = HashMap::new();
    for block in blocks.iter().take(start) {
        match block {
            TerminalSessionImportBlock::ToolCall { call_id, .. } => {
                *dropped_calls.entry(call_id.as_str()).or_insert(0) += 1;
            }
            TerminalSessionImportBlock::ToolResult { call_id, .. }
            | TerminalSessionImportBlock::ToolError { call_id, .. } => {
                if let Some(count) = dropped_calls.get_mut(call_id.as_str())
                    && *count > 0
                {
                    *count -= 1;
                }
            }
            TerminalSessionImportBlock::UserText { .. }
            | TerminalSessionImportBlock::AssistantText { .. }
            | TerminalSessionImportBlock::Thinking { .. } => {}
        }
    }
    let mut adjusted = start;
    while let Some(block) = blocks.get(adjusted) {
        match block {
            TerminalSessionImportBlock::ToolResult { call_id, .. }
            | TerminalSessionImportBlock::ToolError { call_id, .. }
                if dropped_calls.get(call_id.as_str()).copied().unwrap_or(0) > 0 =>
            {
                if let Some(count) = dropped_calls.get_mut(call_id.as_str()) {
                    *count -= 1;
                }
                adjusted += 1;
            }
            _ => break,
        }
    }
    adjusted
}

#[must_use]
pub fn keep_recent_import_blocks(
    mut blocks: Vec<TerminalSessionImportBlock>,
    already_truncated: bool,
) -> (Vec<TerminalSessionImportBlock>, bool) {
    let dialogue_count = blocks
        .iter()
        .filter(|block| is_dialogue_import_block(block))
        .count();
    if dialogue_count <= MAX_TRANSCRIPT_PREVIEW_TURNS {
        return (blocks, already_truncated);
    }
    let drop_dialogue = dialogue_count - MAX_TRANSCRIPT_PREVIEW_TURNS;
    let mut seen_dialogue = 0_usize;
    let mut last_dropped_idx = None;
    for (idx, block) in blocks.iter().enumerate() {
        if is_dialogue_import_block(block) {
            seen_dialogue += 1;
            if seen_dialogue == drop_dialogue {
                last_dropped_idx = Some(idx);
                break;
            }
        }
    }
    let Some(last_dropped_idx) = last_dropped_idx else {
        return (blocks, already_truncated);
    };

    let raw_start = last_dropped_idx + 1;
    let aligned_start = blocks
        .get(raw_start..)
        .and_then(|tail| {
            tail.iter()
                .position(|block| matches!(block, TerminalSessionImportBlock::UserText { .. }))
                .map(|offset| raw_start + offset)
        })
        .or_else(|| {
            blocks
                .iter()
                .take(raw_start)
                .rposition(|block| matches!(block, TerminalSessionImportBlock::UserText { .. }))
        })
        .unwrap_or_else(|| find_unpaired_tool_skip_start(&blocks, raw_start));

    if aligned_start > 0 {
        drop(blocks.drain(..aligned_start));
        return (blocks, true);
    }
    (blocks, already_truncated)
}

fn truncate_json_string(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        let Some(ch) = chars.next() else {
            return raw.to_owned();
        };
        out.push(ch);
    }
    if chars.next().is_some() {
        out.push('…');
        out
    } else {
        raw.to_owned()
    }
}

fn shrink_json_strings(value: &Value, max_field_chars: usize) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_json_string(text, max_field_chars)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| shrink_json_strings(item, max_field_chars))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), shrink_json_strings(v, max_field_chars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn build_truncated_tool_input_fallback(value: &Value, max_chars: usize) -> String {
    let mut fallback = serde_json::Map::new();
    drop(fallback.insert(String::from("_truncated"), Value::Bool(true)));
    let base_encoded = serde_json::to_string(&Value::Object(fallback.clone())).unwrap_or_default();
    if base_encoded.chars().count() > max_chars {
        return String::from("{}");
    }

    if let Value::Object(map) = value {
        for key in PRESENTATION_TOOL_INPUT_KEYS {
            let Some(raw_val) = map.get(key) else {
                continue;
            };
            let mut inserted = false;
            for limit in [
                TIGHT_TOOL_INPUT_FIELD_CHARS,
                FALLBACK_TOOL_INPUT_FIELD_CHARS,
            ] {
                let bounded_val = shrink_json_strings(raw_val, limit);
                drop(fallback.insert(key.to_owned(), bounded_val));
                let encoded =
                    serde_json::to_string(&Value::Object(fallback.clone())).unwrap_or_default();
                if encoded.chars().count() <= max_chars {
                    inserted = true;
                    break;
                }
            }
            if !inserted {
                drop(fallback.remove(key));
            }
        }
    }

    serde_json::to_string(&Value::Object(fallback)).unwrap_or_else(|_| String::from("{}"))
}

#[must_use]
pub fn serialize_bounded_tool_input(value: &Value, max_chars: usize) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| String::from("{}"));
    if encoded.chars().count() <= max_chars {
        return encoded;
    }
    for field_limit in [COMPACT_TOOL_INPUT_FIELD_CHARS, TIGHT_TOOL_INPUT_FIELD_CHARS] {
        let shrunk = shrink_json_strings(value, field_limit);
        let candidate = serde_json::to_string(&shrunk).unwrap_or_else(|_| String::from("{}"));
        if candidate.chars().count() <= max_chars {
            return candidate;
        }
    }
    build_truncated_tool_input_fallback(value, max_chars)
}

#[must_use]
pub fn bound_tool_input_str(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::from("{}");
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        return serialize_bounded_tool_input(&value, max_chars);
    }
    sanitize_preview_text(trimmed, max_chars)
}

pub fn copy_confined_file(
    src_root: &Path,
    src_rel: &Path,
    dst_root: &Path,
    dst_rel: &Path,
) -> Result<(), TerminalSessionError> {
    let (mut src_file, _) = open_confined_regular_file(src_root, src_rel)
        .map_err(|source| TerminalSessionError::ConfinedOpen { source })?;

    let mut dst_segments = Vec::new();
    for component in dst_rel.components() {
        match component {
            Component::Normal(seg) => dst_segments.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(TerminalSessionError::InvalidRelativePath);
            }
        }
    }
    let Some((leaf, parents)) = dst_segments.split_last() else {
        return Err(TerminalSessionError::InvalidRelativePath);
    };

    let mut dir = ConfinedDir::ensure_private(dst_root)
        .map_err(|source| TerminalSessionError::ConfinedPath { source })?;
    for segment in parents {
        dir = dir
            .ensure_private_subdir(segment)
            .map_err(|source| TerminalSessionError::ConfinedPath { source })?;
    }

    let copied = dir
        .write_new_private_file(leaf, &mut src_file)
        .map_err(|source| TerminalSessionError::Io {
            context: "write confined imported session file for fork",
            source,
        })?;
    tracing::debug!(
        bytes = copied,
        src_root = %src_root.display(),
        src_rel = %src_rel.display(),
        dst_root = %dst_root.display(),
        dst_rel = %dst_rel.display(),
        "copied confined imported session file for fork"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use uuid::Uuid;

    use super::{
        MAX_IMPORT_TOOL_META_CHARS, MAX_TRANSCRIPT_PREVIEW_TURNS, TerminalSessionError,
        TerminalSessionImportBlock, agentic_vm_project_state_dir, bound_import_tool_meta,
        bound_tool_input_str, copy_confined_file, derive_title_from_prompt,
        finite_positive_f64_to_i64, is_valid_session_id, keep_recent_import_blocks,
        parse_rfc3339_millis, sanitize_preview_text, serialize_bounded_tool_input,
    };

    #[test]
    fn validates_session_ids_and_rejects_flags_and_traversal() {
        assert!(is_valid_session_id("cc-81f02a4b"));
        assert!(is_valid_session_id("0196e7d4-6e8d-71a1-b71d-8d93c4602a8f"));
        assert!(is_valid_session_id("2026-12-21_pi-30a7d5c2.v1"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id("."));
        assert!(!is_valid_session_id(".."));
        assert!(!is_valid_session_id(".hidden"));
        assert!(!is_valid_session_id("-flag"));
        assert!(!is_valid_session_id("--resume"));
        assert!(!is_valid_session_id("a..b"));
        assert!(!is_valid_session_id("../secret"));
        assert!(!is_valid_session_id("a/b"));
        assert!(!is_valid_session_id("a\\b"));
        assert!(!is_valid_session_id("a\nb"));
        assert!(!is_valid_session_id("a b"));
        assert!(!is_valid_session_id("a\0b"));
        assert!(!is_valid_session_id(&"x".repeat(300)));
    }

    #[test]
    fn converts_positive_f64_timestamps_without_string_roundtrip() {
        assert_eq!(finite_positive_f64_to_i64(0.0), Some(0));
        assert_eq!(
            finite_positive_f64_to_i64(1_797_843_600_000.0),
            Some(1_797_843_600_000)
        );
        assert_eq!(finite_positive_f64_to_i64(-1.0), None);
        assert_eq!(finite_positive_f64_to_i64(f64::NAN), None);
        assert_eq!(finite_positive_f64_to_i64(f64::INFINITY), None);
    }

    #[test]
    fn copy_confined_file_rejects_symlinks_and_copies_regular_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("beamshift-copy-confined-{}", Uuid::new_v4()));
        let src_root = base.join("src");
        let dst_root = base.join("dst");
        fs::create_dir_all(src_root.join("nested"))?;
        fs::write(src_root.join("nested/session.jsonl"), b"payload")?;
        symlink(
            src_root.join("nested/session.jsonl"),
            src_root.join("nested/link.jsonl"),
        )?;

        copy_confined_file(
            &src_root,
            Path::new("nested/session.jsonl"),
            &dst_root,
            Path::new("nested/session.jsonl"),
        )?;
        assert_eq!(fs::read(dst_root.join("nested/session.jsonl"))?, b"payload");

        let symlink_err = copy_confined_file(
            &src_root,
            Path::new("nested/link.jsonl"),
            &dst_root,
            Path::new("nested/link.jsonl"),
        );
        assert!(matches!(
            symlink_err,
            Err(TerminalSessionError::ConfinedOpen { .. })
        ));

        fs::remove_dir_all(&base)?;
        Ok(())
    }

    #[test]
    fn computes_agentic_vm_project_state_dir_matching_launch_script() {
        let dir = agentic_vm_project_state_dir(
            Path::new("/home/simao/.local/state"),
            "agy",
            Path::new("/home/simao/Projects/beamshift"),
        );
        let expected_prefix =
            "/home/simao/.local/state/agentic-vm/agy/home-simao-Projects-beamshift-";
        let rendered = dir.as_ref().and_then(|p| p.to_str()).unwrap_or("");
        assert!(rendered.starts_with(expected_prefix));
        assert_eq!(rendered.len(), expected_prefix.len() + 16);
    }

    #[test]
    fn parses_timestamps_and_sanitizes_titles() {
        assert_eq!(
            parse_rfc3339_millis("2026-12-21T09:00:00Z"),
            Some(1_797_843_600_000)
        );
        assert_eq!(parse_rfc3339_millis("not-a-timestamp"), None);
        assert_eq!(
            derive_title_from_prompt("\n  Fix   parser\tcrash \nsecond line"),
            Some(String::from("Fix parser crash"))
        );
        assert_eq!(sanitize_preview_text("abcdef", 4), "abcd…");
    }

    #[test]
    fn keep_recent_import_blocks_aligns_with_recent_turns_and_preserves_preceding_tools() {
        let mut blocks = Vec::new();
        for idx in 0..=MAX_TRANSCRIPT_PREVIEW_TURNS {
            blocks.push(TerminalSessionImportBlock::UserText {
                content: format!("user-{idx}"),
            });
            blocks.push(TerminalSessionImportBlock::Thinking {
                content: format!("think-{idx}"),
            });
            blocks.push(TerminalSessionImportBlock::ToolCall {
                call_id: format!("call-{idx}"),
                name: String::from("read_file"),
                input: String::from("{\"Path\":\"/a.rs\"}"),
            });
            blocks.push(TerminalSessionImportBlock::ToolResult {
                call_id: format!("call-{idx}"),
                content: format!("res-{idx}"),
            });
            blocks.push(TerminalSessionImportBlock::AssistantText {
                content: format!("assistant-{idx}"),
            });
        }
        let (kept, truncated) = keep_recent_import_blocks(blocks, false);
        assert!(truncated);
        let dialogue_count = kept
            .iter()
            .filter(|block| {
                matches!(
                    block,
                    TerminalSessionImportBlock::UserText { .. }
                        | TerminalSessionImportBlock::AssistantText { .. }
                )
            })
            .count();
        assert_eq!(dialogue_count, MAX_TRANSCRIPT_PREVIEW_TURNS);
        assert_eq!(
            kept.first(),
            Some(&TerminalSessionImportBlock::UserText {
                content: format!("user-{}", MAX_TRANSCRIPT_PREVIEW_TURNS / 2 + 1),
            })
        );
        assert!(kept.iter().any(|block| matches!(
            block,
            TerminalSessionImportBlock::ToolCall { call_id, .. }
                if call_id == &format!("call-{MAX_TRANSCRIPT_PREVIEW_TURNS}")
        )));
    }

    #[test]
    fn serialize_bounded_tool_input_keeps_valid_json_when_shrinking_large_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let large_body = "x".repeat(5_000);
        let payload = serde_json::json!({
            "Path": "/repo/src/lib.rs",
            "Content": large_body,
        });
        let bounded = serialize_bounded_tool_input(&payload, 2_000);
        assert!(bounded.chars().count() <= 2_000);
        let reparsed: serde_json::Value = serde_json::from_str(&bounded)?;
        assert_eq!(
            reparsed.get("Path").and_then(serde_json::Value::as_str),
            Some("/repo/src/lib.rs")
        );
        assert_eq!(bound_tool_input_str("", 100), "{}");
        assert_eq!(
            bound_tool_input_str("{\"cmd\":\"git status\"}", 100),
            "{\"cmd\":\"git status\"}"
        );
        Ok(())
    }

    #[test]
    fn keep_recent_import_blocks_cuts_on_user_turn_boundaries_for_multi_step_turns() {
        let mut blocks = Vec::new();
        for idx in 0..20 {
            blocks.push(TerminalSessionImportBlock::UserText {
                content: format!("question-{idx}"),
            });
            blocks.push(TerminalSessionImportBlock::Thinking {
                content: format!("plan-{idx}-a"),
            });
            blocks.push(TerminalSessionImportBlock::ToolCall {
                call_id: format!("call-{idx}-a"),
                name: String::from("read_file"),
                input: String::from("{\"Path\":\"/a.rs\"}"),
            });
            blocks.push(TerminalSessionImportBlock::ToolResult {
                call_id: format!("call-{idx}-a"),
                content: format!("out-{idx}-a"),
            });
            blocks.push(TerminalSessionImportBlock::AssistantText {
                content: format!("step-{idx}-a"),
            });
            blocks.push(TerminalSessionImportBlock::Thinking {
                content: format!("plan-{idx}-b"),
            });
            blocks.push(TerminalSessionImportBlock::ToolCall {
                call_id: format!("call-{idx}-b"),
                name: String::from("run_command"),
                input: String::from("{\"CommandLine\":\"cargo test\"}"),
            });
            blocks.push(TerminalSessionImportBlock::ToolResult {
                call_id: format!("call-{idx}-b"),
                content: format!("out-{idx}-b"),
            });
            blocks.push(TerminalSessionImportBlock::AssistantText {
                content: format!("step-{idx}-b"),
            });
        }

        let (kept, truncated) = keep_recent_import_blocks(blocks, false);
        assert!(truncated);
        assert!(matches!(
            kept.first(),
            Some(TerminalSessionImportBlock::UserText { content }) if content == "question-7"
        ));
        let dialogue_count = kept
            .iter()
            .filter(|block| {
                matches!(
                    block,
                    TerminalSessionImportBlock::UserText { .. }
                        | TerminalSessionImportBlock::AssistantText { .. }
                )
            })
            .count();
        assert!(dialogue_count <= MAX_TRANSCRIPT_PREVIEW_TURNS);
        assert!(!kept.iter().any(|block| matches!(
            block,
            TerminalSessionImportBlock::AssistantText { content } if content == "step-6-b"
        )));

        let mut odd_blocks = Vec::new();
        for idx in 0..=20 {
            odd_blocks.push(TerminalSessionImportBlock::UserText {
                content: format!("q-{idx}"),
            });
            odd_blocks.push(TerminalSessionImportBlock::ToolCall {
                call_id: format!("c-{idx}"),
                name: String::from("read_file"),
                input: String::from("{}"),
            });
            odd_blocks.push(TerminalSessionImportBlock::ToolResult {
                call_id: format!("c-{idx}"),
                content: String::from("ok"),
            });
            if idx < 20 {
                odd_blocks.push(TerminalSessionImportBlock::AssistantText {
                    content: format!("a-{idx}"),
                });
            }
        }
        let (odd_kept, odd_truncated) = keep_recent_import_blocks(odd_blocks, false);
        assert!(odd_truncated);
        assert_eq!(
            odd_kept.first(),
            Some(&TerminalSessionImportBlock::UserText {
                content: String::from("q-1"),
            })
        );
    }

    #[test]
    fn serialize_bounded_tool_input_preserves_short_whitespace_and_builds_valid_json_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let indented_old = "    let value = 1;\n";
        let indented_new = "    let value = 2;\n";
        let edit_payload = serde_json::json!({
            "Path": "/repo/src/lib.rs",
            "old_string": indented_old,
            "new_string": indented_new,
            "extra_blob": "z".repeat(4_000),
        });
        let shrunk = serialize_bounded_tool_input(&edit_payload, 1_500);
        assert!(shrunk.chars().count() <= 1_500);
        let reparsed_edit: serde_json::Value = serde_json::from_str(&shrunk)?;
        assert_eq!(
            reparsed_edit
                .get("old_string")
                .and_then(serde_json::Value::as_str),
            Some(indented_old)
        );
        assert_eq!(
            reparsed_edit
                .get("new_string")
                .and_then(serde_json::Value::as_str),
            Some(indented_new)
        );

        let mut massive_map = serde_json::Map::new();
        drop(massive_map.insert(
            String::from("Path"),
            serde_json::Value::String(String::from("/repo/src/main.rs")),
        ));
        drop(massive_map.insert(
            String::from("CommandLine"),
            serde_json::Value::String(String::from("cargo test --workspace")),
        ));
        for idx in 0..300 {
            drop(massive_map.insert(
                format!("key_{idx:03}"),
                serde_json::Value::String("v".repeat(120)),
            ));
        }
        let massive_obj = serde_json::Value::Object(massive_map);
        let fallback_obj = serialize_bounded_tool_input(&massive_obj, 256);
        assert!(fallback_obj.chars().count() <= 256);
        let parsed_obj: serde_json::Value = serde_json::from_str(&fallback_obj)?;
        assert_eq!(
            parsed_obj
                .get("_truncated")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            parsed_obj.get("Path").and_then(serde_json::Value::as_str),
            Some("/repo/src/main.rs")
        );
        assert_eq!(
            parsed_obj
                .get("CommandLine")
                .and_then(serde_json::Value::as_str),
            Some("cargo test --workspace")
        );

        let massive_array = serde_json::Value::Array(
            (0..500)
                .map(|idx| serde_json::Value::String(format!("item-{idx}-{}", "a".repeat(64))))
                .collect(),
        );
        let fallback_arr = serialize_bounded_tool_input(&massive_array, 128);
        assert!(fallback_arr.chars().count() <= 128);
        let parsed_arr: serde_json::Value = serde_json::from_str(&fallback_arr)?;
        assert_eq!(
            parsed_arr
                .get("_truncated")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        assert_eq!(bound_import_tool_meta("   "), None);
        let huge_id = "c".repeat(MAX_IMPORT_TOOL_META_CHARS + 50);
        let capped = bound_import_tool_meta(&huge_id).ok_or("expected capped meta")?;
        assert_eq!(capped.chars().count(), MAX_IMPORT_TOOL_META_CHARS);
        Ok(())
    }
}
