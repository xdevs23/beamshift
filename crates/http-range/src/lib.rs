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
pub fn parse_conditional_range(
    spec: ByteRangeSpec,
    raw_if_range: Option<&str>,
) -> Option<ConditionalRange> {
    let Some(raw) = raw_if_range else {
        return Some(ConditionalRange {
            spec,
            if_range_etag: None,
        });
    };
    let trimmed = raw.trim_matches([' ', '\t']);
    if is_valid_strong_etag(trimmed) {
        Some(ConditionalRange {
            spec,
            if_range_etag: Some(trimmed.to_owned()),
        })
    } else {
        None
    }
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

#[cfg(test)]
mod tests {
    use super::{
        ByteRangeSpec, ConditionalRange, RangeResolution, ResolvedRange,
        etag_matches_if_none_match, format_etag, is_valid_strong_etag, parse_conditional_range,
        parse_range_value, unsatisfiable_content_range,
    };

    #[test]
    fn wire_roundtrip_and_header_parsing() {
        let closed = ByteRangeSpec::FromStart {
            start: 10,
            end: Some(25),
        };
        assert_eq!(closed.to_wire_string(), "10-25");
        assert_eq!(ByteRangeSpec::from_wire_str("10-25"), Some(closed));
        assert_eq!(parse_range_value("bytes=10-25"), Some(closed));
        assert_eq!(parse_range_value(" \tBYTES=10-25\t "), Some(closed));

        let open = ByteRangeSpec::FromStart {
            start: 42,
            end: None,
        };
        assert_eq!(open.to_wire_string(), "42-");
        assert_eq!(ByteRangeSpec::from_wire_str("42-"), Some(open));
        assert_eq!(parse_range_value("bytes=42-"), Some(open));

        let suffix = ByteRangeSpec::Suffix { count: 128 };
        assert_eq!(suffix.to_wire_string(), "-128");
        assert_eq!(ByteRangeSpec::from_wire_str("-128"), Some(suffix));
        assert_eq!(parse_range_value("bytes=-128"), Some(suffix));
    }

    #[test]
    fn rejects_invalid_and_multi_range_syntax() {
        for invalid in [
            "",
            "-",
            "abc-10",
            "0-abc",
            "0-10, 20-30",
            "0-10,20-30",
            "+0-10",
            "0--10",
            "0-10-20",
            "10",
        ] {
            assert_eq!(ByteRangeSpec::from_wire_str(invalid), None, "{invalid:?}");
        }

        for invalid_header in [
            "",
            "items=0-10",
            "bytes 0-10",
            "bytes=",
            "bytes=-",
            "bytes=0-10,20-30",
            "bytes=0- 10",
        ] {
            assert_eq!(
                parse_range_value(invalid_header),
                None,
                "{invalid_header:?}"
            );
        }
    }

    #[test]
    fn resolves_closed_open_suffix_and_unsatisfiable_ranges() {
        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 10,
                end: Some(19),
            }
            .resolve(100),
            RangeResolution::Satisfiable(ResolvedRange {
                start: 10,
                end_inclusive: 19,
                length: 10,
                total_size: 100,
            })
        );

        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 90,
                end: Some(500),
            }
            .resolve(100),
            RangeResolution::Satisfiable(ResolvedRange {
                start: 90,
                end_inclusive: 99,
                length: 10,
                total_size: 100,
            })
        );

        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 80,
                end: None,
            }
            .resolve(100),
            RangeResolution::Satisfiable(ResolvedRange {
                start: 80,
                end_inclusive: 99,
                length: 20,
                total_size: 100,
            })
        );

        assert_eq!(
            ByteRangeSpec::Suffix { count: 25 }.resolve(100),
            RangeResolution::Satisfiable(ResolvedRange {
                start: 75,
                end_inclusive: 99,
                length: 25,
                total_size: 100,
            })
        );

        assert_eq!(
            ByteRangeSpec::Suffix { count: 250 }.resolve(100),
            RangeResolution::Satisfiable(ResolvedRange {
                start: 0,
                end_inclusive: 99,
                length: 100,
                total_size: 100,
            })
        );

        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 100,
                end: None,
            }
            .resolve(100),
            RangeResolution::NotSatisfiable { total_size: 100 }
        );
        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 20,
                end: Some(10),
            }
            .resolve(100),
            RangeResolution::NotSatisfiable { total_size: 100 }
        );
        assert_eq!(
            ByteRangeSpec::Suffix { count: 0 }.resolve(100),
            RangeResolution::NotSatisfiable { total_size: 100 }
        );
        assert_eq!(
            ByteRangeSpec::FromStart {
                start: 0,
                end: Some(0),
            }
            .resolve(0),
            RangeResolution::NotSatisfiable { total_size: 0 }
        );
        assert_eq!(
            ByteRangeSpec::Suffix { count: 1 }.resolve(0),
            RangeResolution::NotSatisfiable { total_size: 0 }
        );
    }

    #[test]
    fn resolved_range_bounds_and_headers() {
        let range = ResolvedRange::from_bounds(0, 9, 100);
        assert_eq!(
            range,
            Some(ResolvedRange {
                start: 0,
                end_inclusive: 9,
                length: 10,
                total_size: 100,
            })
        );
        if let Some(resolved) = range {
            assert_eq!(resolved.content_range_header(), "bytes 0-9/100");
        }
        assert_eq!(ResolvedRange::from_bounds(0, 0, 0), None);
        assert_eq!(ResolvedRange::from_bounds(5, 4, 10), None);
        assert_eq!(ResolvedRange::from_bounds(0, 10, 10), None);
        assert_eq!(unsatisfiable_content_range(42), "bytes */42");
    }

    #[test]
    fn formats_and_validates_strong_etags() {
        let etag = format_etag(255, 16, 32, 4096);
        assert_eq!(etag, "\"ff-10-20-1000\"");
        assert!(is_valid_strong_etag(&etag));
        assert!(is_valid_strong_etag("\"\""));
        assert!(is_valid_strong_etag("\"!#~\""));
        assert!(is_valid_strong_etag("\"caf\u{00e9}\""));

        assert!(!is_valid_strong_etag(""));
        assert!(!is_valid_strong_etag("\""));
        assert!(!is_valid_strong_etag("unquoted"));
        assert!(!is_valid_strong_etag("W/\"weak\""));
        assert!(!is_valid_strong_etag("\"has space\""));
        assert!(!is_valid_strong_etag("\"inner\"quote\""));
        assert!(!is_valid_strong_etag("\"ctrl\x07\""));
    }

    #[test]
    fn parses_conditional_range_with_optional_if_range() {
        let spec = ByteRangeSpec::FromStart {
            start: 0,
            end: Some(99),
        };
        assert_eq!(
            parse_conditional_range(spec, None),
            Some(ConditionalRange {
                spec,
                if_range_etag: None,
            })
        );
        assert_eq!(
            parse_conditional_range(spec, Some(" \t\"abc-1\"\t ")),
            Some(ConditionalRange {
                spec,
                if_range_etag: Some(String::from("\"abc-1\"")),
            })
        );
        assert_eq!(parse_conditional_range(spec, Some("W/\"abc-1\"")), None);
        assert_eq!(
            parse_conditional_range(spec, Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_conditional_range(spec, Some("")), None);
    }

    #[test]
    fn evaluates_if_none_match_headers() {
        let current = "\"abc-1\"";
        assert!(etag_matches_if_none_match("\"abc-1\"", current));
        assert!(etag_matches_if_none_match(
            " \"other\", \"abc-1\", \"third\" ",
            current
        ));
        assert!(etag_matches_if_none_match("*", current));
        assert!(etag_matches_if_none_match(" \t*\t ", current));
        assert!(etag_matches_if_none_match("W/\"abc-1\"", current));
        assert!(etag_matches_if_none_match("\"abc-1\"", "W/\"abc-1\""));

        assert!(!etag_matches_if_none_match("\"different\"", current));
        assert!(!etag_matches_if_none_match("\"one\", \"two\"", current));
        assert!(!etag_matches_if_none_match("not-a-tag", current));
        assert!(!etag_matches_if_none_match("\"unclosed", current));
        assert!(!etag_matches_if_none_match("\"abc-1\" trailing", current));
        assert!(!etag_matches_if_none_match("\"abc-1\"", "invalid-current"));
    }
}
