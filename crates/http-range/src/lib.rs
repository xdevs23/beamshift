// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRangeSpec {
    FromStart { start: u64, end: Option<u64> },
    Suffix { count: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalRange {
    pub spec: ByteRangeSpec,
    pub if_range_etag: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedRange {
    pub start: u64,
    pub end_inclusive: u64,
    pub length: u64,
    pub total_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeResolution {
    Satisfiable(ResolvedRange),
    NotSatisfiable { total_size: u64 },
}

impl ByteRangeSpec {
    #[must_use]
    pub const fn resolve(self, total_size: u64) -> RangeResolution {
        if total_size == 0 {
            return RangeResolution::NotSatisfiable { total_size: 0 };
        }
        let last_byte = total_size - 1;
        match self {
            Self::FromStart { start, end } => {
                if start >= total_size {
                    return RangeResolution::NotSatisfiable { total_size };
                }
                let end_inclusive = match end {
                    Some(explicit_end) if explicit_end < start => {
                        return RangeResolution::NotSatisfiable { total_size };
                    }
                    Some(explicit_end) => {
                        if explicit_end < last_byte {
                            explicit_end
                        } else {
                            last_byte
                        }
                    }
                    None => last_byte,
                };
                RangeResolution::Satisfiable(ResolvedRange {
                    start,
                    end_inclusive,
                    length: end_inclusive - start + 1,
                    total_size,
                })
            }
            Self::Suffix { count } => {
                if count == 0 {
                    return RangeResolution::NotSatisfiable { total_size };
                }
                let length = if count < total_size {
                    count
                } else {
                    total_size
                };
                RangeResolution::Satisfiable(ResolvedRange {
                    start: total_size - length,
                    end_inclusive: last_byte,
                    length,
                    total_size,
                })
            }
        }
    }

    #[must_use]
    pub fn to_wire_string(self) -> String {
        match self {
            Self::FromStart {
                start,
                end: Some(end),
            } => format!("{start}-{end}"),
            Self::FromStart { start, end: None } => format!("{start}-"),
            Self::Suffix { count } => format!("-{count}"),
        }
    }

    #[must_use]
    pub fn from_wire_str(spec: &str) -> Option<Self> {
        if spec.is_empty() || spec.contains(',') {
            return None;
        }
        let (start_str, end_str) = spec.split_once('-')?;
        match (start_str.is_empty(), end_str.is_empty()) {
            (true, true) => None,
            (true, false) => Some(Self::Suffix {
                count: parse_ascii_u64(end_str)?,
            }),
            (false, true) => Some(Self::FromStart {
                start: parse_ascii_u64(start_str)?,
                end: None,
            }),
            (false, false) => Some(Self::FromStart {
                start: parse_ascii_u64(start_str)?,
                end: Some(parse_ascii_u64(end_str)?),
            }),
        }
    }
}

impl ResolvedRange {
    #[must_use]
    pub const fn from_bounds(start: u64, end_inclusive: u64, total_size: u64) -> Option<Self> {
        if total_size == 0 || start > end_inclusive || end_inclusive >= total_size {
            return None;
        }
        Some(Self {
            start,
            end_inclusive,
            length: end_inclusive - start + 1,
            total_size,
        })
    }

    #[must_use]
    pub fn content_range_header(self) -> String {
        format!(
            "bytes {}-{}/{}",
            self.start, self.end_inclusive, self.total_size
        )
    }
}

#[must_use]
pub fn unsatisfiable_content_range(total_size: u64) -> String {
    format!("bytes */{total_size}")
}

#[must_use]
pub fn parse_range_value(raw: &str) -> Option<ByteRangeSpec> {
    let trimmed = raw.trim_matches([' ', '\t']);
    let (unit, spec) = trimmed.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    ByteRangeSpec::from_wire_str(spec)
}

#[must_use]
pub fn format_etag(size: u64, mtime_secs: i64, mtime_nsec: i64, ino: u64) -> String {
    format!("\"{size:x}-{mtime_secs:x}-{mtime_nsec:x}-{ino:x}\"")
}

#[must_use]
pub fn is_valid_strong_etag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value[1..value.len() - 1]
            .bytes()
            .all(|byte| byte == 0x21 || (0x23..=0x7e).contains(&byte) || byte >= 0x80)
}

#[must_use]
pub fn etag_matches_if_none_match(header: &str, current_etag: &str) -> bool {
    let mut rest = header.trim_matches([' ', '\t']);
    if rest == "*" {
        return true;
    }
    let current_opaque = current_etag.strip_prefix("W/").unwrap_or(current_etag);
    if !is_valid_strong_etag(current_opaque) {
        return false;
    }
    while !rest.is_empty() {
        rest = rest.trim_start_matches([',', ' ', '\t']);
        if rest.is_empty() {
            break;
        }
        let candidate = rest.strip_prefix("W/").unwrap_or(rest);
        let Some(after_open) = candidate.strip_prefix('"') else {
            return false;
        };
        let Some(close_idx) = after_open.find('"') else {
            return false;
        };
        let quoted = &candidate[..=close_idx + 1];
        if !is_valid_strong_etag(quoted) {
            return false;
        }
        rest = after_open[close_idx + 1..].trim_start_matches([' ', '\t']);
        if !rest.is_empty() && !rest.starts_with(',') {
            return false;
        }
        if quoted == current_opaque {
            return true;
        }
    }
    false
}

fn parse_ascii_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}
