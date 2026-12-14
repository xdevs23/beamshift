// SPDX-License-Identifier: AGPL-3.0-only

use serde::Deserialize;

const STORE_PREFIX: &str = "/nix/store/";
const STORE_HASH_LEN: usize = 32;

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum NixField {
    Unsigned(u64),
    Signed(i64),
    Text(String),
    Ignored(serde::de::IgnoredAny),
}

impl NixField {
    pub(super) const fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Unsigned(value) => Some(*value),
            Self::Signed(value) => {
                if *value >= 0 {
                    Some(value.unsigned_abs())
                } else {
                    None
                }
            }
            Self::Text(_) | Self::Ignored(_) => None,
        }
    }

    pub(super) fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value.as_str()),
            Self::Unsigned(_) | Self::Signed(_) | Self::Ignored(_) => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(super) enum NixLogEvent {
    Start {
        id: u64,
        #[serde(rename = "type")]
        activity_type: u32,
        #[serde(default)]
        text: String,
        #[serde(default)]
        fields: Vec<NixField>,
    },
    Stop {
        id: u64,
    },
    Result {
        id: u64,
        #[serde(rename = "type")]
        result_type: u32,
        #[serde(default)]
        fields: Vec<NixField>,
    },
    Msg {
        level: u32,
        #[serde(default)]
        msg: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NixActivityType {
    CopyPath,
    FileTransfer,
    Realise,
    CopyPaths,
    Builds,
    Build,
    Substitute,
    QueryPathInfo,
    FetchTree,
    Other,
}

impl NixActivityType {
    pub(super) const fn from_id(id: u32) -> Self {
        match id {
            100 => Self::CopyPath,
            101 => Self::FileTransfer,
            102 => Self::Realise,
            103 => Self::CopyPaths,
            104 => Self::Builds,
            105 => Self::Build,
            108 => Self::Substitute,
            109 => Self::QueryPathInfo,
            112 => Self::FetchTree,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NixResultType {
    SetPhase,
    Progress,
    SetExpected,
    Other,
}

impl NixResultType {
    pub(super) const fn from_id(id: u32) -> Self {
        match id {
            104 => Self::SetPhase,
            105 => Self::Progress,
            106 => Self::SetExpected,
            _ => Self::Other,
        }
    }
}

pub(super) fn extract_store_drv_name(raw: &str) -> Option<String> {
    let start = raw.find(STORE_PREFIX)?;
    let after_store = &raw[start + STORE_PREFIX.len()..];
    let token_end = after_store
        .find(|ch: char| ch.is_whitespace() || ch == '\'' || ch == '"' || ch == '/')
        .unwrap_or(after_store.len());
    let token = &after_store[..token_end];
    let rest = if token.len() > STORE_HASH_LEN + 1 && token.as_bytes()[STORE_HASH_LEN] == b'-' {
        &token[STORE_HASH_LEN + 1..]
    } else {
        token
    };
    let name = rest.strip_suffix(".drv").unwrap_or(rest).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub(super) fn strip_ansi_and_controls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{009b}' {
            skip_csi_sequence(&mut chars);
            continue;
        }
        if ch == '\x1b' {
            skip_escape_sequence(&mut chars);
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control() {
            continue;
        }
        out.push(ch);
    }
    out
}

fn skip_csi_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for next in chars.by_ref() {
        if ('@'..='~').contains(&next) {
            break;
        }
    }
}

fn skip_osc_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\x07' || next == '\u{009c}' {
            break;
        }
        if next == '\x1b' && chars.next_if_eq(&'\\').is_some() {
            break;
        }
    }
}

fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi_sequence(chars),
        Some(']') => skip_osc_sequence(chars),
        Some('(' | ')' | '*' | '+') => if chars.next().is_some() {},
        Some(_) | None => {}
    }
}
