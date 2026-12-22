// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{
    GitChangedFileDto, GitDiffHunkDto, GitDiffLineDto, GitDiffLineKindWire, GitFileChangeKindWire,
    GitFileDiffResponse, GitFileGroupWire, GitHeadState,
};

pub(super) const MAX_DIFF_LINES: usize = 4_000;
const SHORT_OID_LEN: usize = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NumstatEntry {
    pub(super) additions: Option<u64>,
    pub(super) deletions: Option<u64>,
    pub(super) binary: bool,
}

#[derive(Debug, Default)]
pub(super) struct ParsedPorcelainStatus {
    pub(super) branch: Option<String>,
    pub(super) head_oid: Option<String>,
    pub(super) detached_head: bool,
    pub(super) unborn_head: bool,
    pub(super) upstream: Option<String>,
    pub(super) ahead: u32,
    pub(super) behind: u32,
    pub(super) conflicts: Vec<GitChangedFileDto>,
    pub(super) staged: Vec<GitChangedFileDto>,
    pub(super) unstaged: Vec<GitChangedFileDto>,
    pub(super) untracked: Vec<GitChangedFileDto>,
}

impl ParsedPorcelainStatus {
    pub(super) fn into_head_state(
        self,
    ) -> (
        GitHeadState,
        Vec<GitChangedFileDto>,
        Vec<GitChangedFileDto>,
        Vec<GitChangedFileDto>,
        Vec<GitChangedFileDto>,
    ) {
        let head = if self.unborn_head {
            GitHeadState::Unborn {
                branch: self.branch,
            }
        } else if self.detached_head {
            GitHeadState::Detached {
                short_sha: self.head_oid.unwrap_or_default(),
            }
        } else if let Some(name) = self.branch {
            GitHeadState::Branch {
                name,
                upstream: self.upstream,
                ahead: self.ahead,
                behind: self.behind,
            }
        } else {
            GitHeadState::Unknown
        };
        (
            head,
            self.conflicts,
            self.staged,
            self.unstaged,
            self.untracked,
        )
    }
}

pub(super) fn parse_porcelain_v2_z(bytes: &[u8]) -> ParsedPorcelainStatus {
    let mut parsed = ParsedPorcelainStatus::default();
    let tokens: Vec<&[u8]> = bytes
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .collect();
    let mut idx = 0;

    while idx < tokens.len() {
        let token = String::from_utf8_lossy(tokens[idx]);
        if let Some(header) = token.strip_prefix("# ") {
            parse_branch_header(&mut parsed, header);
            idx += 1;
            continue;
        }
        if let Some(rest) = token.strip_prefix("1 ") {
            parse_ordinary_entry(&mut parsed, rest);
            idx += 1;
            continue;
        }
        if let Some(rest) = token.strip_prefix("2 ") {
            let orig_path = tokens
                .get(idx + 1)
                .map(|raw| String::from_utf8_lossy(raw).into_owned());
            parse_rename_entry(&mut parsed, rest, orig_path);
            idx += 2;
            continue;
        }
        if let Some(rest) = token.strip_prefix("u ") {
            parse_unmerged_entry(&mut parsed, rest);
            idx += 1;
            continue;
        }
        if let Some(path) = token.strip_prefix("? ") {
            if !path.is_empty() {
                parsed.untracked.push(GitChangedFileDto {
                    path: path.to_owned(),
                    old_path: None,
                    group: GitFileGroupWire::Untracked,
                    kind: GitFileChangeKindWire::Untracked,
                    additions: None,
                    deletions: None,
                    binary: false,
                });
            }
            idx += 1;
            continue;
        }
        idx += 1;
    }

    parsed
}

fn parse_branch_header(parsed: &mut ParsedPorcelainStatus, header: &str) {
    if let Some(oid) = header.strip_prefix("branch.oid ") {
        if oid == "(initial)" {
            parsed.unborn_head = true;
            parsed.head_oid = None;
        } else {
            parsed.head_oid = Some(oid.chars().take(SHORT_OID_LEN).collect());
        }
    } else if let Some(head) = header.strip_prefix("branch.head ") {
        if head == "(detached)" {
            parsed.detached_head = true;
            parsed.branch = None;
        } else {
            parsed.branch = Some(head.to_owned());
        }
    } else if let Some(upstream) = header.strip_prefix("branch.upstream ") {
        if !upstream.is_empty() {
            parsed.upstream = Some(upstream.to_owned());
        }
    } else if let Some(ab) = header.strip_prefix("branch.ab ") {
        let mut parts = ab.split_whitespace();
        if let Some(ahead_raw) = parts.next().and_then(|value| value.strip_prefix('+'))
            && let Ok(ahead) = ahead_raw.parse::<u32>()
        {
            parsed.ahead = ahead;
        }
        if let Some(behind_raw) = parts.next().and_then(|value| value.strip_prefix('-'))
            && let Ok(behind) = behind_raw.parse::<u32>()
        {
            parsed.behind = behind;
        }
    }
}

fn parse_ordinary_entry(parsed: &mut ParsedPorcelainStatus, rest: &str) {
    let mut parts = rest.splitn(8, ' ');
    let Some(xy) = parts.next() else {
        return;
    };
    let Some(path) = parts.nth(6) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');

    if x != '.' {
        parsed.staged.push(GitChangedFileDto {
            path: path.to_owned(),
            old_path: None,
            group: GitFileGroupWire::Staged,
            kind: map_porcelain_change_kind(x),
            additions: None,
            deletions: None,
            binary: false,
        });
    }
    if y != '.' {
        parsed.unstaged.push(GitChangedFileDto {
            path: path.to_owned(),
            old_path: None,
            group: GitFileGroupWire::Unstaged,
            kind: map_porcelain_change_kind(y),
            additions: None,
            deletions: None,
            binary: false,
        });
    }
}

fn parse_rename_entry(parsed: &mut ParsedPorcelainStatus, rest: &str, orig_path: Option<String>) {
    let mut parts = rest.splitn(9, ' ');
    let Some(xy) = parts.next() else {
        return;
    };
    let Some(path) = parts.nth(7) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    let mut chars = xy.chars();
    let x = chars.next().unwrap_or('.');
    let y = chars.next().unwrap_or('.');

    if x != '.' {
        parsed.staged.push(GitChangedFileDto {
            path: path.to_owned(),
            old_path: orig_path.clone(),
            group: GitFileGroupWire::Staged,
            kind: map_porcelain_change_kind(x),
            additions: None,
            deletions: None,
            binary: false,
        });
    }
    if y != '.' {
        parsed.unstaged.push(GitChangedFileDto {
            path: path.to_owned(),
            old_path: if x == '.' { orig_path } else { None },
            group: GitFileGroupWire::Unstaged,
            kind: map_porcelain_change_kind(y),
            additions: None,
            deletions: None,
            binary: false,
        });
    }
}

fn parse_unmerged_entry(parsed: &mut ParsedPorcelainStatus, rest: &str) {
    let mut parts = rest.splitn(10, ' ');
    let Some(path) = parts.nth(9) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    parsed.conflicts.push(GitChangedFileDto {
        path: path.to_owned(),
        old_path: None,
        group: GitFileGroupWire::Conflict,
        kind: GitFileChangeKindWire::Conflict,
        additions: None,
        deletions: None,
        binary: false,
    });
}

const fn map_porcelain_change_kind(code: char) -> GitFileChangeKindWire {
    match code {
        'M' | 'T' => GitFileChangeKindWire::Modified,
        'A' => GitFileChangeKindWire::Added,
        'D' => GitFileChangeKindWire::Deleted,
        'R' => GitFileChangeKindWire::Renamed,
        'C' => GitFileChangeKindWire::Copied,
        'U' => GitFileChangeKindWire::Conflict,
        _ => GitFileChangeKindWire::Unknown,
    }
}

pub(super) fn parse_numstat_z(bytes: &[u8]) -> HashMap<String, NumstatEntry> {
    let mut stats = HashMap::new();
    let tokens: Vec<&[u8]> = bytes.split(|byte| *byte == 0).collect();
    let mut idx = 0;

    while idx < tokens.len() {
        if tokens[idx].is_empty() {
            idx += 1;
            continue;
        }
        let record = String::from_utf8_lossy(tokens[idx]);
        let mut fields = record.splitn(3, '\t');
        let Some(add_raw) = fields.next() else {
            idx += 1;
            continue;
        };
        let Some(del_raw) = fields.next() else {
            idx += 1;
            continue;
        };
        let Some(path_field) = fields.next() else {
            idx += 1;
            continue;
        };

        let entry = if add_raw == "-" && del_raw == "-" {
            NumstatEntry {
                additions: None,
                deletions: None,
                binary: true,
            }
        } else {
            NumstatEntry {
                additions: add_raw.parse::<u64>().ok(),
                deletions: del_raw.parse::<u64>().ok(),
                binary: false,
            }
        };

        if path_field.is_empty() {
            if let Some(new_path_raw) = tokens.get(idx + 2) {
                let new_path = String::from_utf8_lossy(new_path_raw).into_owned();
                if !new_path.is_empty() {
                    stats.extend([(new_path, entry)]);
                }
            }
            idx += 3;
        } else {
            stats.extend([(path_field.to_owned(), entry)]);
            idx += 1;
        }
    }

    stats
}

pub(super) fn decode_text_or_binary(bytes: &[u8], byte_truncated: bool) -> Option<&str> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if byte_truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

pub(super) fn build_untracked_diff_response(
    rel_path: &str,
    text: &str,
    byte_truncated: bool,
) -> GitFileDiffResponse {
    if text.is_empty() {
        return GitFileDiffResponse {
            path: rel_path.to_owned(),
            group: GitFileGroupWire::Untracked,
            is_binary: false,
            truncated: byte_truncated,
            additions: 0,
            deletions: 0,
            hunks: Vec::new(),
            raw_diff: format!("--- /dev/null\n+++ b/{rel_path}\n"),
        };
    }

    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let mut lines = Vec::new();
    let mut line_truncated = false;
    for (idx, raw_line) in trimmed.split('\n').enumerate() {
        if lines.len() >= MAX_DIFF_LINES {
            line_truncated = true;
            break;
        }
        let cleaned = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_no = u32::try_from(idx + 1).ok();
        lines.push(GitDiffLineDto {
            kind: GitDiffLineKindWire::Addition,
            old_line: None,
            new_line: line_no,
            content: cleaned.to_owned(),
        });
    }

    let additions = u64::try_from(lines.len()).unwrap_or(u64::MAX);
    let header = format!("@@ -0,0 +1,{additions} @@");
    let mut raw_diff = format!("--- /dev/null\n+++ b/{rel_path}\n{header}\n");
    for line in &lines {
        raw_diff.push('+');
        raw_diff.push_str(&line.content);
        raw_diff.push('\n');
    }

    GitFileDiffResponse {
        path: rel_path.to_owned(),
        group: GitFileGroupWire::Untracked,
        is_binary: false,
        truncated: byte_truncated || line_truncated,
        additions,
        deletions: 0,
        hunks: vec![GitDiffHunkDto { header, lines }],
        raw_diff,
    }
}

pub(super) fn parse_unified_diff(
    rel_path: &str,
    group: GitFileGroupWire,
    raw_bytes: &[u8],
    byte_truncated: bool,
) -> GitFileDiffResponse {
    let raw_text = String::from_utf8_lossy(raw_bytes);
    let mut parser = UnifiedDiffParser::default();

    for raw_line in raw_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if !parser.push_line(line) {
            break;
        }
    }

    parser.finish(rel_path, group, byte_truncated)
}

#[derive(Default)]
struct UnifiedDiffParser {
    is_binary: bool,
    hunks: Vec<GitDiffHunkDto>,
    current_hunk: Option<GitDiffHunkDto>,
    old_line: u32,
    new_line: u32,
    hunk_remaining: Option<(u32, u32)>,
    combined_hunk: bool,
    additions: u64,
    deletions: u64,
    total_lines: usize,
    line_truncated: bool,
    kept_raw: String,
}

impl UnifiedDiffParser {
    fn flush_current_hunk(&mut self) {
        if let Some(finished) = self.current_hunk.take() {
            self.hunks.push(finished);
        }
        self.hunk_remaining = None;
        self.combined_hunk = false;
    }

    fn begin_hunk(&mut self, line: &str, parsed: ParsedHunkHeader) {
        self.flush_current_hunk();
        self.old_line = parsed.old_start;
        self.new_line = parsed.new_start;
        self.hunk_remaining = parsed.remaining;
        self.combined_hunk = parsed.combined;
        self.current_hunk = Some(GitDiffHunkDto {
            header: line.to_owned(),
            lines: Vec::new(),
        });
        self.kept_raw.push_str(line);
        self.kept_raw.push('\n');
    }

    fn push_line(&mut self, line: &str) -> bool {
        if self.current_hunk.is_some()
            && (is_patch_boundary_header(line)
                || (self.hunk_remaining == Some((0, 0)) && !line.starts_with('\\')))
        {
            self.flush_current_hunk();
        }

        if self.current_hunk.is_none() {
            if is_binary_diff_marker(line) {
                self.is_binary = true;
            }
            if let Some(parsed) = parse_hunk_header(line) {
                self.begin_hunk(line, parsed);
                return true;
            }
            self.kept_raw.push_str(line);
            self.kept_raw.push('\n');
            return true;
        }

        if let Some(parsed) = parse_hunk_header(line) {
            self.begin_hunk(line, parsed);
            return true;
        }

        if self.total_lines >= MAX_DIFF_LINES {
            self.line_truncated = true;
            return false;
        }

        let Some(diff_line) = parse_hunk_body_line(
            line,
            self.combined_hunk,
            &mut self.old_line,
            &mut self.new_line,
            &mut self.additions,
            &mut self.deletions,
        ) else {
            return true;
        };

        decrement_hunk_remaining(&mut self.hunk_remaining, diff_line.kind);
        self.total_lines += 1;
        self.kept_raw.push_str(line);
        self.kept_raw.push('\n');
        if let Some(hunk) = self.current_hunk.as_mut() {
            hunk.lines.push(diff_line);
        }
        true
    }

    fn finish(
        mut self,
        rel_path: &str,
        group: GitFileGroupWire,
        byte_truncated: bool,
    ) -> GitFileDiffResponse {
        self.flush_current_hunk();
        if self.is_binary && self.hunks.is_empty() {
            return GitFileDiffResponse {
                path: rel_path.to_owned(),
                group,
                is_binary: true,
                truncated: byte_truncated,
                additions: 0,
                deletions: 0,
                hunks: Vec::new(),
                raw_diff: self.kept_raw,
            };
        }

        GitFileDiffResponse {
            path: rel_path.to_owned(),
            group,
            is_binary: self.is_binary,
            truncated: byte_truncated || self.line_truncated,
            additions: self.additions,
            deletions: self.deletions,
            hunks: self.hunks,
            raw_diff: self.kept_raw,
        }
    }
}

fn decrement_hunk_remaining(remaining: &mut Option<(u32, u32)>, kind: GitDiffLineKindWire) {
    if let Some((old_rem, new_rem)) = remaining.as_mut() {
        match kind {
            GitDiffLineKindWire::Context => {
                *old_rem = old_rem.saturating_sub(1);
                *new_rem = new_rem.saturating_sub(1);
            }
            GitDiffLineKindWire::Deletion => {
                *old_rem = old_rem.saturating_sub(1);
            }
            GitDiffLineKindWire::Addition => {
                *new_rem = new_rem.saturating_sub(1);
            }
            GitDiffLineKindWire::Meta | GitDiffLineKindWire::Unknown => {}
        }
    }
}

#[derive(Clone, Copy)]
struct ParsedHunkHeader {
    old_start: u32,
    new_start: u32,
    remaining: Option<(u32, u32)>,
    combined: bool,
}

fn is_binary_diff_marker(line: &str) -> bool {
    line.starts_with("Binary files ") || line == "GIT binary patch"
}

fn is_patch_boundary_header(line: &str) -> bool {
    line.starts_with("diff --git ")
        || line.starts_with("diff --cc ")
        || line.starts_with("diff --combined ")
        || is_binary_diff_marker(line)
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("deleted file mode ")
        || line.starts_with("new file mode ")
}

fn parse_hunk_header(line: &str) -> Option<ParsedHunkHeader> {
    if let Some(rest) = line.strip_prefix("@@@ ") {
        let mut new_start = 1_u32;
        for token in rest.split_whitespace() {
            if token == "@@@" {
                break;
            }
            if let Some(after_plus) = token.strip_prefix('+') {
                new_start = parse_hunk_range(after_plus).map_or(1, |(start, _)| start);
            }
        }
        return Some(ParsedHunkHeader {
            old_start: 1,
            new_start,
            remaining: None,
            combined: true,
        });
    }
    let rest = line.strip_prefix("@@ ")?;
    let mut parts = rest.split_whitespace();
    let old_token = parts.next()?.strip_prefix('-')?;
    let new_token = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_hunk_range(old_token)?;
    let (new_start, new_count) = parse_hunk_range(new_token)?;
    Some(ParsedHunkHeader {
        old_start,
        new_start,
        remaining: Some((old_count, new_count)),
        combined: false,
    })
}

fn parse_hunk_range(token: &str) -> Option<(u32, u32)> {
    if let Some((start_raw, count_raw)) = token.split_once(',') {
        let start = start_raw.parse::<u32>().ok()?;
        let count = count_raw.parse::<u32>().ok()?;
        Some((start, count))
    } else {
        let start = token.parse::<u32>().ok()?;
        let count = u32::from(start > 0);
        Some((start, count))
    }
}

fn parse_hunk_body_line(
    line: &str,
    combined_hunk: bool,
    old_line: &mut u32,
    new_line: &mut u32,
    additions: &mut u64,
    deletions: &mut u64,
) -> Option<GitDiffLineDto> {
    if line.starts_with('\\') {
        return Some(GitDiffLineDto {
            kind: GitDiffLineKindWire::Meta,
            old_line: None,
            new_line: None,
            content: line.to_owned(),
        });
    }

    if combined_hunk {
        let mut chars = line.chars();
        let c1 = chars.next()?;
        let c2 = chars.next().unwrap_or(' ');
        let content = chars.as_str().to_owned();
        if c1 == '+' || c2 == '+' {
            let line_no = *new_line;
            *new_line = new_line.saturating_add(1);
            *additions = additions.saturating_add(1);
            return Some(GitDiffLineDto {
                kind: GitDiffLineKindWire::Addition,
                old_line: None,
                new_line: Some(line_no),
                content,
            });
        }
        if c1 == '-' || c2 == '-' {
            *deletions = deletions.saturating_add(1);
            return Some(GitDiffLineDto {
                kind: GitDiffLineKindWire::Deletion,
                old_line: None,
                new_line: None,
                content,
            });
        }
        let line_no = *new_line;
        *new_line = new_line.saturating_add(1);
        return Some(GitDiffLineDto {
            kind: GitDiffLineKindWire::Context,
            old_line: None,
            new_line: Some(line_no),
            content,
        });
    }

    let first = line.as_bytes().first().copied()?;
    let rest = &line[1..];
    match first {
        b'+' => {
            let line_no = *new_line;
            *new_line = new_line.saturating_add(1);
            *additions = additions.saturating_add(1);
            Some(GitDiffLineDto {
                kind: GitDiffLineKindWire::Addition,
                old_line: None,
                new_line: Some(line_no),
                content: rest.to_owned(),
            })
        }
        b'-' => {
            let line_no = *old_line;
            *old_line = old_line.saturating_add(1);
            *deletions = deletions.saturating_add(1);
            Some(GitDiffLineDto {
                kind: GitDiffLineKindWire::Deletion,
                old_line: Some(line_no),
                new_line: None,
                content: rest.to_owned(),
            })
        }
        b' ' => {
            let cur_old = *old_line;
            let cur_new = *new_line;
            *old_line = old_line.saturating_add(1);
            *new_line = new_line.saturating_add(1);
            Some(GitDiffLineDto {
                kind: GitDiffLineKindWire::Context,
                old_line: Some(cur_old),
                new_line: Some(cur_new),
                content: rest.to_owned(),
            })
        }
        _ => None,
    }
}
