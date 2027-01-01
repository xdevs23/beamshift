// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use serde_json::Value;

use super::types::DraftRenderError;

pub const DRAFT_STATES_SCRIPT_ID: &str = "beamshift-draft-states";

pub fn normalize_requested_state(state: Option<&str>) -> Result<Option<String>, DraftRenderError> {
    match state {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(DraftRenderError::BlankState)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        None => Ok(None),
    }
}

pub fn runtime_states_js_expression() -> Result<String, DraftRenderError> {
    let script_id =
        serde_json::to_string(DRAFT_STATES_SCRIPT_ID).map_err(DraftRenderError::Json)?;
    Ok(format!(
        r"(() => {{
            const out = [];
            const pushFrom = (raw) => {{
                const arr = Array.isArray(raw) ? raw : (raw && Array.isArray(raw.states) ? raw.states : []);
                for (const item of arr) {{
                    if (typeof item === 'string' && item.trim()) out.push(item.trim());
                }}
            }};
            const el = document.getElementById({script_id});
            if (el && el.textContent) {{ try {{ pushFrom(JSON.parse(el.textContent)); }} catch (_) {{}} }}
            const hook = window.__beamshiftDraft;
            if (hook && typeof hook.getStates === 'function') {{ try {{ pushFrom(hook.getStates()); }} catch (_) {{}} }}
            else if (hook && Array.isArray(hook.states)) {{ pushFrom(hook.states); }}
            return out;
        }})()"
    ))
}

#[must_use]
pub fn parse_declared_states_from_html(html_bytes: &[u8]) -> Vec<String> {
    let html = String::from_utf8_lossy(html_bytes);
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut cursor = 0_usize;

    while let Some(rel_open) = lower[cursor..].find("<script") {
        let open_start = cursor + rel_open;
        let after_tag = open_start + "<script".len();
        let valid_boundary = lower
            .as_bytes()
            .get(after_tag)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/'));
        if !valid_boundary {
            cursor = after_tag;
            continue;
        }
        let Some(rel_gt) = lower[after_tag..].find('>') else {
            break;
        };
        let open_end = after_tag + rel_gt;
        let attrs = &html[after_tag..open_end];
        let body_start = open_end + 1;
        let Some(rel_close) = lower[body_start..].find("</script") else {
            break;
        };
        let body_end = body_start + rel_close;
        if is_draft_states_script_attrs(attrs) {
            let body = html[body_start..body_end].trim();
            if let Ok(parsed) = serde_json::from_str::<Value>(body) {
                out = merge_state_lists(out, extract_states_from_json(&parsed));
            }
        }
        cursor = body_end + "</script".len();
    }

    out
}

#[must_use]
pub fn extract_states_from_json(value: &Value) -> Vec<String> {
    let items = match value {
        Value::Array(array) => Some(array.as_slice()),
        Value::Object(map) => map
            .get("states")
            .and_then(Value::as_array)
            .map(Vec::as_slice),
        _ => None,
    };
    let Some(items) = items else {
        return Vec::new();
    };
    let raw: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect();
    normalize_state_list(raw)
}

#[must_use]
pub fn normalize_state_list(states: Vec<String>) -> Vec<String> {
    merge_state_lists(Vec::new(), states)
}

#[must_use]
pub fn merge_state_lists(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for raw in primary.into_iter().chain(secondary) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let owned = trimmed.to_owned();
        if seen.insert(owned.clone()) {
            merged.push(owned);
        }
    }
    merged
}

fn is_draft_states_script_attrs(attrs: &str) -> bool {
    let mut has_id = false;
    let mut has_json_type = false;

    for (name, value) in parse_html_attributes(attrs) {
        if name.eq_ignore_ascii_case("id") && value == DRAFT_STATES_SCRIPT_ID {
            has_id = true;
        } else if name.eq_ignore_ascii_case("type") {
            let media = value.split(';').next().map_or("", str::trim);
            if media.eq_ignore_ascii_case("application/json") {
                has_json_type = true;
            }
        }
    }

    has_id && has_json_type
}

fn parse_html_attributes(input: &str) -> Vec<(&str, &str)> {
    let bytes = input.as_bytes();
    let mut idx = 0_usize;
    let mut attrs = Vec::new();

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] == b'/' {
            break;
        }
        let name_start = idx;
        while idx < bytes.len()
            && !bytes[idx].is_ascii_whitespace()
            && bytes[idx] != b'='
            && bytes[idx] != b'/'
        {
            idx += 1;
        }
        let name = &input[name_start..idx];
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'=' {
            continue;
        }
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let value = if bytes[idx] == b'"' || bytes[idx] == b'\'' {
            let quote = bytes[idx];
            idx += 1;
            let val_start = idx;
            while idx < bytes.len() && bytes[idx] != quote {
                idx += 1;
            }
            let val = &input[val_start..idx];
            if idx < bytes.len() {
                idx += 1;
            }
            val
        } else {
            let val_start = idx;
            while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            &input[val_start..idx]
        };
        attrs.push((name, value));
    }

    attrs
}
