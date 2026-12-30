// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::transcript_tail::{transcript_full_path_for_session, transcript_path_for_session};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecoveredTranscriptToolResult {
    pub(crate) step_index: Option<u64>,
    pub(crate) content: String,
}

#[derive(Deserialize)]
struct TranscriptSearchToolCall {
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
struct TranscriptSearchLine {
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    tool_calls: Option<Vec<TranscriptSearchToolCall>>,
}

#[derive(Default, Deserialize)]
struct SearchQueryArgs {
    #[serde(default, alias = "Query", alias = "SearchTerm", alias = "search_term")]
    query: Option<String>,
}

struct PendingTranscriptCall {
    is_web_search: bool,
    query: Option<String>,
}

fn is_web_search_name(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "search_web" | "web_search"
    )
}

fn unwrap_double_encoded_string(raw: &str) -> Option<String> {
    (raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"'))
        .then(|| serde_json::from_str::<String>(raw).ok())
        .flatten()
}

fn extract_call_query(call: &TranscriptSearchToolCall) -> Option<String> {
    let raw_args = call
        .args
        .as_ref()
        .or(call.arguments.as_ref())
        .or(call.input.as_ref())?;
    let parsed: SearchQueryArgs = match raw_args {
        Value::String(text) => serde_json::from_str(text).ok()?,
        other => serde_json::from_value(other.clone()).ok()?,
    };
    let raw_query = parsed.query?;
    let unwrapped = unwrap_double_encoded_string(&raw_query).unwrap_or(raw_query);
    let trimmed = unwrapped.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn strip_timestamp_headers(raw: &str) -> &str {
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

fn extract_summary_header_query(content: &str) -> Option<&str> {
    let first_line = content.lines().next()?.trim();
    let rest = first_line.strip_prefix("The search for \"")?;
    let query = rest.strip_suffix("\" returned the following summary:")?;
    let trimmed = query.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn extract_text_content(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(extract_text_content).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return Some(text.to_owned());
            }
            map.get("content").and_then(extract_text_content)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

fn normalized_query_matches(candidate: &str, expected: &str) -> bool {
    let clean_candidate = candidate.trim().trim_matches('"').trim();
    let clean_expected = expected.trim().trim_matches('"').trim();
    !clean_candidate.is_empty()
        && !clean_expected.is_empty()
        && clean_candidate.eq_ignore_ascii_case(clean_expected)
}

enum GenericMatch {
    Exact(RecoveredTranscriptToolResult),
    Fallback(RecoveredTranscriptToolResult),
    None,
}

fn match_generic_search_entry(
    entry: &TranscriptSearchLine,
    matched_call: Option<&PendingTranscriptCall>,
    expected_query: Option<&str>,
    consumed_steps: &BTreeSet<u64>,
) -> GenericMatch {
    let is_non_success = entry.status.as_deref().is_some_and(|status| {
        matches!(
            status.trim().to_ascii_lowercase().as_str(),
            "error" | "failed" | "cancelled" | "canceled" | "pending" | "running"
        )
    });
    if is_non_success {
        return GenericMatch::None;
    }
    if let Some(step) = entry.step_index
        && consumed_steps.contains(&step)
    {
        return GenericMatch::None;
    }
    let Some(raw_text) = entry.content.as_ref().and_then(extract_text_content) else {
        return GenericMatch::None;
    };
    let cleaned = strip_timestamp_headers(&raw_text);
    if cleaned.is_empty() {
        return GenericMatch::None;
    }
    let header_query = extract_summary_header_query(cleaned);
    let is_search_entry =
        matched_call.is_some_and(|call| call.is_web_search) || header_query.is_some();
    if !is_search_entry {
        return GenericMatch::None;
    }
    let candidate = RecoveredTranscriptToolResult {
        step_index: entry.step_index,
        content: cleaned.to_owned(),
    };
    let Some(wanted) = expected_query else {
        return GenericMatch::Exact(candidate);
    };
    let call_matches = matched_call
        .and_then(|call| call.query.as_deref())
        .is_some_and(|q| normalized_query_matches(q, wanted));
    let header_matches = header_query.is_some_and(|q| normalized_query_matches(q, wanted));
    if call_matches || header_matches {
        GenericMatch::Exact(candidate)
    } else {
        GenericMatch::Fallback(candidate)
    }
}

fn scan_transcript_for_web_search(
    path: &Path,
    expected_query: Option<&str>,
    consumed_steps: &BTreeSet<u64>,
) -> Option<RecoveredTranscriptToolResult> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            debug!(
                path = %path.display(),
                error = %err,
                "agy transcript unavailable for web search result lookup"
            );
            return None;
        }
    };
    let reader = BufReader::new(file);
    let mut pending_calls: VecDeque<PendingTranscriptCall> = VecDeque::new();
    let mut fallback_match: Option<RecoveredTranscriptToolResult> = None;

    for line_result in reader.lines() {
        let Ok(line) = line_result else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<TranscriptSearchLine>(trimmed) else {
            continue;
        };
        let kind = entry
            .kind
            .as_deref()
            .map_or("", str::trim)
            .to_ascii_uppercase();

        if matches!(kind.as_str(), "USER" | "USER_INPUT" | "USER_MESSAGE") {
            pending_calls.clear();
        } else if matches!(
            kind.as_str(),
            "PLANNER_RESPONSE" | "CORTEX_STEP_TYPE_PLANNER_RESPONSE"
        ) {
            if let Some(calls) = entry.tool_calls.as_deref() {
                for call in calls {
                    let is_web_search = call.name.as_deref().is_some_and(is_web_search_name);
                    let query = is_web_search.then(|| extract_call_query(call)).flatten();
                    pending_calls.push_back(PendingTranscriptCall {
                        is_web_search,
                        query,
                    });
                }
            }
        } else if kind == "GENERIC" {
            let matched_call = pending_calls.pop_front();
            match match_generic_search_entry(
                &entry,
                matched_call.as_ref(),
                expected_query,
                consumed_steps,
            ) {
                GenericMatch::Exact(found) => return Some(found),
                GenericMatch::Fallback(candidate) => {
                    if fallback_match.is_none() {
                        fallback_match = Some(candidate);
                    }
                }
                GenericMatch::None => {}
            }
        }
    }

    fallback_match
}

#[must_use]
pub(crate) fn find_web_search_result_in_transcript(
    brain_dir: Option<&Path>,
    session_id: &str,
    expected_query: Option<&str>,
    consumed_steps: &BTreeSet<u64>,
) -> Option<RecoveredTranscriptToolResult> {
    if let Some(full_path) = transcript_full_path_for_session(brain_dir, session_id)
        && let Some(found) =
            scan_transcript_for_web_search(&full_path, expected_query, consumed_steps)
    {
        return Some(found);
    }
    let compact_path = transcript_path_for_session(brain_dir, session_id)?;
    scan_transcript_for_web_search(&compact_path, expected_query, consumed_steps)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::find_web_search_result_in_transcript;

    struct TempBrain {
        dir: PathBuf,
    }

    impl TempBrain {
        fn new() -> Result<Self, std::io::Error> {
            let dir = std::env::temp_dir().join(format!("beamshift-agy-search-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir)?;
            Ok(Self { dir })
        }

        fn write_log(&self, session_id: &str, file_name: &str, body: &str) -> std::io::Result<()> {
            let logs = self.dir.join(session_id).join(".system_generated/logs");
            fs::create_dir_all(&logs)?;
            fs::write(logs.join(file_name), body)
        }
    }

    impl Drop for TempBrain {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.dir.display());
            }
        }
    }

    #[test]
    fn prefers_full_transcript_and_tracks_consumed_steps_for_repeated_searches()
    -> Result<(), std::io::Error> {
        let brain = TempBrain::new()?;
        let sid = "sess-search-1";
        let truncated_line = concat!(
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust release\\\"\"}}]}\n",
            "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T20:00:00Z\\nCompleted At: 2026-12-30T20:00:02Z\\nThe search for \\\"rust release\\\" returned the following summary:\\nTruncated...\"}\n"
        );
        let full_lines = concat!(
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust release\\\"\"}},{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust release\\\"\"}}]}\n",
            "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T20:00:00Z\\nCompleted At: 2026-12-30T20:00:02Z\\nThe search for \\\"rust release\\\" returned the following summary:\\nFirst full body.\\n\\nSources:\\n[1] [rust-lang.org](https://www.rust-lang.org/)\"}\n",
            "{\"step_index\":3,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T20:00:03Z\\nCompleted At: 2026-12-30T20:00:04Z\\nThe search for \\\"rust release\\\" returned the following summary:\\nSecond full body.\\n\\nSources:\\n[1] [blog.rust-lang.org](https://blog.rust-lang.org/)\"}\n"
        );
        brain.write_log(sid, "transcript.jsonl", truncated_line)?;
        brain.write_log(sid, "transcript_full.jsonl", full_lines)?;

        let mut consumed = BTreeSet::new();
        let first = find_web_search_result_in_transcript(
            Some(&brain.dir),
            sid,
            Some("rust release"),
            &consumed,
        );
        let Some(first) = first else {
            return Err(std::io::Error::other("expected first search result"));
        };
        assert_eq!(first.step_index, Some(2));
        assert!(first.content.contains("First full body."));
        assert!(
            first
                .content
                .contains("[rust-lang.org](https://www.rust-lang.org/)")
        );
        assert!(!first.content.contains("Created At:"));

        if let Some(step) = first.step_index {
            let inserted = consumed.insert(step);
            assert!(inserted);
        }

        let second = find_web_search_result_in_transcript(
            Some(&brain.dir),
            sid,
            Some("rust release"),
            &consumed,
        );
        let Some(second) = second else {
            return Err(std::io::Error::other("expected second search result"));
        };
        assert_eq!(second.step_index, Some(3));
        assert!(second.content.contains("Second full body."));
        assert!(second.content.contains("https://blog.rust-lang.org/"));
        Ok(())
    }

    #[test]
    fn falls_back_to_compact_transcript_and_skips_non_search_generic_entries()
    -> Result<(), std::io::Error> {
        let brain = TempBrain::new()?;
        let sid = "sess-search-2";
        let compact = concat!(
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"Cargo.toml\"}},{\"name\":\"search_web\",\"args\":{\"query\":\"cargo lints\"}}]}\n",
            "{\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T20:00:00Z\\n[workspace]\"}\n",
            "{\"step_index\":3,\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T20:00:01Z\\nCompleted At: 2026-12-30T20:00:02Z\\nThe search for \\\"cargo lints\\\" returned the following summary:\\nCargo lints summary.\"}\n"
        );
        brain.write_log(sid, "transcript.jsonl", compact)?;

        let consumed = BTreeSet::new();
        let found = find_web_search_result_in_transcript(
            Some(&brain.dir),
            sid,
            Some("cargo lints"),
            &consumed,
        );
        let Some(found) = found else {
            return Err(std::io::Error::other("expected search result"));
        };
        assert_eq!(found.step_index, Some(3));
        assert!(found.content.contains("Cargo lints summary."));
        assert!(!found.content.contains("[workspace]"));
        Ok(())
    }
}
