// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JsonTokenKind {
    Key,
    String,
    Bool,
    Number,
    Null,
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JsonToken {
    pub(super) kind: JsonTokenKind,
    pub(super) text: String,
}

#[must_use]
pub(super) fn pretty_print_json(raw: &str) -> String {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| raw.to_owned())
}

#[must_use]
pub(super) fn count_raw_json_keys(raw: &str) -> usize {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| value.as_object().map(serde_json::Map::len))
        .unwrap_or(0)
}

fn scan_json_string(bytes: &[u8], start: usize) -> usize {
    let mut idx = start + 1;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\\' => idx = (idx + 2).min(bytes.len()),
            b'"' => return idx + 1,
            _ => idx += 1,
        }
    }
    bytes.len()
}

fn is_followed_by_colon(bytes: &[u8], mut idx: usize) -> bool {
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx < bytes.len() && bytes[idx] == b':'
}

fn scan_json_number(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    if idx < bytes.len() && bytes[idx] == b'-' {
        idx += 1;
    }
    while idx < bytes.len() && matches!(bytes[idx], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
    {
        idx += 1;
    }
    idx
}

#[must_use]
pub(super) fn tokenize_json(pretty: &str) -> Vec<JsonToken> {
    let bytes = pretty.as_bytes();
    let mut tokens = Vec::new();
    let mut idx = 0_usize;
    let mut punct_start = 0_usize;

    let flush_punct = |tokens: &mut Vec<JsonToken>, start: usize, end: usize| {
        if end > start {
            tokens.push(JsonToken {
                kind: JsonTokenKind::Punct,
                text: pretty[start..end].to_owned(),
            });
        }
    };

    while idx < bytes.len() {
        match bytes[idx] {
            b'"' => {
                flush_punct(&mut tokens, punct_start, idx);
                let end = scan_json_string(bytes, idx);
                let kind = if is_followed_by_colon(bytes, end) {
                    JsonTokenKind::Key
                } else {
                    JsonTokenKind::String
                };
                tokens.push(JsonToken {
                    kind,
                    text: pretty[idx..end].to_owned(),
                });
                idx = end;
                punct_start = end;
            }
            b't' if pretty[idx..].starts_with("true") => {
                flush_punct(&mut tokens, punct_start, idx);
                let end = idx + 4;
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Bool,
                    text: String::from("true"),
                });
                idx = end;
                punct_start = end;
            }
            b'f' if pretty[idx..].starts_with("false") => {
                flush_punct(&mut tokens, punct_start, idx);
                let end = idx + 5;
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Bool,
                    text: String::from("false"),
                });
                idx = end;
                punct_start = end;
            }
            b'n' if pretty[idx..].starts_with("null") => {
                flush_punct(&mut tokens, punct_start, idx);
                let end = idx + 4;
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Null,
                    text: String::from("null"),
                });
                idx = end;
                punct_start = end;
            }
            b'-' | b'0'..=b'9' => {
                flush_punct(&mut tokens, punct_start, idx);
                let end = scan_json_number(bytes, idx);
                tokens.push(JsonToken {
                    kind: JsonTokenKind::Number,
                    text: pretty[idx..end].to_owned(),
                });
                idx = end;
                punct_start = end;
            }
            _ => {
                idx += 1;
            }
        }
    }
    flush_punct(&mut tokens, punct_start, bytes.len());
    tokens
}
