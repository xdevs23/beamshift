// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::MAX_CHECK_PATH_BYTES;

use super::LinkTarget;

const BLOCKED_PROSE_URI_SCHEMES: [&str; 7] = [
    "javascript:",
    "data:",
    "vbscript:",
    "mailto:",
    "about:",
    "blob:",
    "file:",
];

const COMMON_DOMAIN_TLDS: [&str; 16] = [
    "com", "org", "net", "io", "dev", "edu", "gov", "ai", "app", "co", "eu", "uk", "de", "xyz",
    "info", "biz",
];

const WELL_KNOWN_FILENAMES: [&str; 11] = [
    "Makefile",
    "Dockerfile",
    "LICENSE",
    "README",
    "Justfile",
    "Procfile",
    "Containerfile",
    "Vagrantfile",
    "Gemfile",
    "Rakefile",
    "Brewfile",
];

const RECOGNIZED_BARE_FILE_EXTENSIONS: [&str; 77] = [
    "rs", "toml", "nix", "md", "txt", "json", "jsonc", "yaml", "yml", "xml", "html", "htm", "css",
    "scss", "sass", "less", "svg", "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "py",
    "pyi", "rb", "go", "java", "kt", "kts", "scala", "swift", "c", "h", "cc", "hh", "cpp", "hpp",
    "cxx", "hxx", "m", "mm", "zig", "cs", "fs", "php", "lua", "pl", "pm", "r", "jl", "ex", "exs",
    "erl", "hrl", "hs", "ml", "mli", "sh", "bash", "zsh", "fish", "ps1", "bat", "cmd", "sql",
    "graphql", "gql", "proto", "wasm", "wat", "ini", "cfg", "conf", "lock",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScanSurface {
    Terminal,
    Prose,
}

pub(super) trait ScanChar: Copy {
    fn ch(self) -> char;
}

impl ScanChar for char {
    fn ch(self) -> char {
        self
    }
}

impl ScanChar for (char, u16, u16) {
    fn ch(self) -> char {
        self.0
    }
}

impl ScanChar for (char, usize) {
    fn ch(self) -> char {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DetectedLinkKind {
    Url(LinkTarget),
    FilePath {
        path: String,
        fragment: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetectedTextSpan {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) kind: DetectedLinkKind,
}

pub(super) struct ScannedPathSpan {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) path: String,
    pub(super) fragment: Option<String>,
}

#[must_use]
pub(crate) fn scan_text_links(text: &str) -> Vec<DetectedTextSpan> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(char, usize)> = text
        .char_indices()
        .map(|(byte_idx, ch)| (ch, byte_idx))
        .collect();
    let mut url_spans: Vec<(usize, usize, LinkTarget)> = Vec::new();
    let mut pos = 0;
    while let Some((start, end, target)) = next_explicit_url_span(&chars, pos) {
        url_spans.push((start, end, target));
        pos = end.max(start + 1);
    }

    let mut out = Vec::new();
    let mut path_spans = Vec::new();
    let mut gap_start = 0;
    for (url_start, url_end, target) in url_spans {
        if gap_start < url_start {
            collect_prose_paths(
                &chars,
                gap_start,
                url_start,
                text.len(),
                &mut path_spans,
                &mut out,
            );
        }
        out.push(DetectedTextSpan {
            start: char_byte_offset(&chars, text.len(), url_start),
            end: char_byte_offset(&chars, text.len(), url_end),
            kind: DetectedLinkKind::Url(target),
        });
        gap_start = url_end;
    }
    if gap_start < chars.len() {
        collect_prose_paths(
            &chars,
            gap_start,
            chars.len(),
            text.len(),
            &mut path_spans,
            &mut out,
        );
    }
    out
}

#[must_use]
pub(crate) fn detect_inline_code_link(raw: &str) -> Option<DetectedLinkKind> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let spans = scan_text_links(trimmed);
    if let [span] = spans.as_slice()
        && span.start == 0
        && span.end == trimmed.len()
    {
        return Some(span.kind.clone());
    }
    is_bare_file_name(trimmed).then(|| DetectedLinkKind::FilePath {
        path: trimmed.to_owned(),
        fragment: None,
    })
}

fn collect_prose_paths(
    chars: &[(char, usize)],
    range_start: usize,
    range_end: usize,
    text_len: usize,
    buf: &mut Vec<ScannedPathSpan>,
    out: &mut Vec<DetectedTextSpan>,
) {
    buf.clear();
    scan_path_spans(
        &chars[range_start..range_end],
        range_start,
        ScanSurface::Prose,
        |_| {},
        buf,
    );
    for span in buf.drain(..) {
        out.push(DetectedTextSpan {
            start: char_byte_offset(chars, text_len, span.start),
            end: char_byte_offset(chars, text_len, span.end),
            kind: DetectedLinkKind::FilePath {
                path: span.path,
                fragment: span.fragment,
            },
        });
    }
}

pub(super) fn scan_path_spans<T: ScanChar, F>(
    slice: &[T],
    base_offset: usize,
    surface: ScanSurface,
    mut on_scheme_token: F,
    out: &mut Vec<ScannedPathSpan>,
) where
    F: FnMut(&[T]),
{
    let mut pos = 0;
    while pos < slice.len() {
        while pos < slice.len() && is_hard_delimiter(slice[pos].ch(), surface) {
            pos += 1;
        }
        if pos >= slice.len() {
            break;
        }
        if surface == ScanSurface::Prose && starts_with_blocked_uri_scheme(&slice[pos..]) {
            while pos < slice.len() && !is_uri_run_terminator(slice[pos].ch()) {
                pos += 1;
            }
            continue;
        }
        let tok_start = pos;
        while pos < slice.len() && !is_hard_delimiter(slice[pos].ch(), surface) {
            pos += 1;
        }
        let token = &slice[tok_start..pos];
        if contains_scheme_separator(token) {
            on_scheme_token(token);
            continue;
        }
        extract_path_spans_from_token(token, base_offset + tok_start, surface, out);
    }
}

fn char_byte_offset(chars: &[(char, usize)], text_len: usize, char_idx: usize) -> usize {
    chars.get(char_idx).map_or(text_len, |(_, offset)| *offset)
}

pub(super) fn next_explicit_url_span<T: ScanChar>(
    cells: &[T],
    mut pos: usize,
) -> Option<(usize, usize, LinkTarget)> {
    while pos < cells.len() {
        let blocked_before = pos > 0 && is_scheme_blocker(cells[pos - 1].ch());
        if let Some(scheme_len) = match_scheme_at(cells, pos) {
            if blocked_before {
                pos += 1;
                continue;
            }
            let mut end = pos + scheme_len;
            while end < cells.len() && is_url_body_char(cells[end].ch()) {
                end += 1;
            }
            let trimmed_end = trim_url_end(cells, pos, end);
            let raw_uri = slice_to_string(&cells[pos..trimmed_end]);
            if let Some(target) = LinkTarget::parse_uri(&raw_uri) {
                return Some((pos, trimmed_end, target));
            }
            pos = end.max(pos + 1);
            continue;
        }
        if !blocked_before && starts_with_blocked_uri_scheme(&cells[pos..]) {
            while pos < cells.len() && !is_uri_run_terminator(cells[pos].ch()) {
                pos += 1;
            }
            continue;
        }
        pos += 1;
    }
    None
}

fn match_scheme_at<T: ScanChar>(cells: &[T], start: usize) -> Option<usize> {
    if matches_ascii_literal(cells, start, "https://") {
        Some(8)
    } else if matches_ascii_literal(cells, start, "http://")
        || matches_ascii_literal(cells, start, "file://")
    {
        Some(7)
    } else {
        None
    }
}

fn matches_ascii_literal<T: ScanChar>(cells: &[T], start: usize, literal: &str) -> bool {
    let bytes = literal.as_bytes();
    if start + bytes.len() > cells.len() {
        return false;
    }
    bytes.iter().enumerate().all(|(offset, expected)| {
        cells[start + offset]
            .ch()
            .eq_ignore_ascii_case(&char::from(*expected))
    })
}

const fn is_scheme_blocker(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

pub(super) fn is_url_body_char(ch: char) -> bool {
    if ch == '\0' {
        return true;
    }
    if ch.is_whitespace() || ch.is_control() {
        return false;
    }
    if matches!(ch, '<' | '>' | '"' | '`') {
        return false;
    }
    !is_box_border_char(ch) && !is_unicode_quote_or_cjk_punct(ch)
}

fn trim_url_end<T: ScanChar>(cells: &[T], start: usize, mut end: usize) -> usize {
    while end > start {
        let last = cells[end - 1].ch();
        if last == '\0' {
            end -= 1;
            continue;
        }
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            '\'' => has_unmatched_trailing_apostrophe(cells, start, end),
            ')' => unmatched_closer(cells, start, end, '(', ')'),
            ']' => unmatched_closer(cells, start, end, '[', ']'),
            '}' => unmatched_closer(cells, start, end, '{', '}'),
            _ => false,
        };
        if strip {
            end -= 1;
        } else {
            break;
        }
    }
    end
}

fn has_unmatched_trailing_apostrophe<T: ScanChar>(cells: &[T], start: usize, end: usize) -> bool {
    if start > 0 && cells[start - 1].ch() == '\'' {
        return true;
    }
    let count = cells[start..end]
        .iter()
        .filter(|cell| cell.ch() == '\'')
        .count();
    count % 2 == 1
}

fn unmatched_closer<T: ScanChar>(
    cells: &[T],
    start: usize,
    end: usize,
    open: char,
    close: char,
) -> bool {
    let mut opens = 0_usize;
    let mut closes = 0_usize;
    for cell in &cells[start..end] {
        let ch = cell.ch();
        if ch == open {
            opens += 1;
        } else if ch == close {
            closes += 1;
        }
    }
    closes > opens
}

fn extract_path_spans_from_token<T: ScanChar>(
    token: &[T],
    token_offset: usize,
    surface: ScanSurface,
    out: &mut Vec<ScannedPathSpan>,
) {
    let mut idx = 0;
    while idx < token.len() {
        while idx < token.len() && matches!(token[idx].ch(), ':' | '#') {
            idx += 1;
        }
        if idx >= token.len() {
            break;
        }
        let start = idx;
        while idx < token.len() && !matches!(token[idx].ch(), ':' | '#') {
            idx += 1;
        }
        let raw_path_end = idx;
        let (path_end, full_end, fragment, next_idx) =
            if idx < token.len() && token[idx].ch() == '#' {
                if let Some((frag_end, frag)) = parse_line_fragment(token, idx) {
                    (raw_path_end, frag_end, Some(frag), frag_end)
                } else {
                    let trimmed = trim_trailing_punct(token, start, raw_path_end);
                    (trimmed, trimmed, None, idx + 1)
                }
            } else if idx < token.len() && token[idx].ch() == ':' {
                if let Some((suffix_end, frag)) = parse_line_col_suffix(token, idx) {
                    (raw_path_end, suffix_end, Some(frag), suffix_end)
                } else {
                    let trimmed = trim_trailing_punct(token, start, raw_path_end);
                    (trimmed, trimmed, None, idx + 1)
                }
            } else {
                let trimmed = trim_trailing_punct(token, start, raw_path_end);
                (trimmed, trimmed, None, raw_path_end)
            };

        if path_end > start {
            let path = slice_to_string(&token[start..path_end]);
            let accepted = match surface {
                ScanSurface::Terminal => is_path_candidate(&path),
                ScanSurface::Prose => is_prose_file_path(&path, fragment.is_some()),
            };
            if accepted {
                out.push(ScannedPathSpan {
                    start: token_offset + start,
                    end: token_offset + full_end,
                    path,
                    fragment,
                });
            }
        }

        idx = next_idx.max(idx + 1);
    }
}

#[must_use]
pub(crate) fn split_line_col_suffix(raw: &str) -> Option<(&str, String)> {
    let colon_byte = raw.find(':')?;
    let base = &raw[..colon_byte];
    if base.is_empty() || !base.chars().any(char::is_alphabetic) {
        return None;
    }
    let suffix_chars: Vec<char> = raw[colon_byte..].chars().collect();
    let (end, fragment) = parse_line_col_suffix(&suffix_chars, 0)?;
    (end == suffix_chars.len()).then_some((base, fragment))
}

fn parse_line_col_suffix<T: ScanChar>(token: &[T], colon_idx: usize) -> Option<(usize, String)> {
    let line_start = colon_idx + 1;
    let first_end = scan_ascii_digits(token, line_start)?;
    let (end, col_range) = if first_end < token.len() && token[first_end].ch() == ':' {
        if let Some(second_end) = scan_ascii_digits(token, first_end + 1) {
            (second_end, Some((first_end + 1, second_end)))
        } else {
            (first_end, None)
        }
    } else {
        (first_end, None)
    };
    if end < token.len() && !matches!(token[end].ch(), ':' | '.' | '!') {
        return None;
    }
    let line = slice_to_string(&token[line_start..first_end]);
    let fragment = match col_range {
        Some((col_start, col_end)) => {
            let col = slice_to_string(&token[col_start..col_end]);
            format!("L{line}C{col}")
        }
        None => format!("L{line}"),
    };
    Some((end, fragment))
}

fn parse_line_fragment<T: ScanChar>(token: &[T], hash_idx: usize) -> Option<(usize, String)> {
    let l_idx = hash_idx + 1;
    if l_idx >= token.len() || token[l_idx].ch() != 'L' {
        return None;
    }
    let first_end = scan_ascii_digits(token, l_idx + 1)?;
    let mut end = first_end;
    if end + 1 < token.len()
        && token[end].ch() == '-'
        && token[end + 1].ch() == 'L'
        && let Some(second_end) = scan_ascii_digits(token, end + 2)
    {
        end = second_end;
    }
    if end < token.len() && !matches!(token[end].ch(), '.' | '!') {
        return None;
    }
    let fragment = slice_to_string(&token[l_idx..end]);
    Some((end, fragment))
}

fn scan_ascii_digits<T: ScanChar>(token: &[T], start: usize) -> Option<usize> {
    let mut idx = start;
    while idx < token.len() && token[idx].ch().is_ascii_digit() {
        idx += 1;
    }
    (idx > start).then_some(idx)
}

fn trim_trailing_punct<T: ScanChar>(token: &[T], start: usize, mut end: usize) -> usize {
    while end > start && matches!(token[end - 1].ch(), '.' | '!') {
        end -= 1;
    }
    end
}

fn slice_to_string<T: ScanChar>(slice: &[T]) -> String {
    slice
        .iter()
        .map(|cell| cell.ch())
        .filter(|ch| *ch != '\0')
        .collect()
}

fn contains_scheme_separator<T: ScanChar>(slice: &[T]) -> bool {
    slice
        .windows(3)
        .any(|win| win[0].ch() == ':' && win[1].ch() == '/' && win[2].ch() == '/')
}

fn starts_with_blocked_uri_scheme<T: ScanChar>(slice: &[T]) -> bool {
    BLOCKED_PROSE_URI_SCHEMES
        .iter()
        .any(|scheme| matches_ascii_literal(slice, 0, scheme))
}

fn is_path_candidate(path: &str) -> bool {
    if path.len() < 2
        || path.len() > MAX_CHECK_PATH_BYTES
        || path.ends_with('/')
        || path.contains("//")
        || path.chars().any(char::is_control)
    {
        return false;
    }
    if let Some(rest) = path
        .strip_prefix('/')
        .or_else(|| path.strip_prefix("~/"))
        .or_else(|| path.strip_prefix("./"))
        .or_else(|| path.strip_prefix("../"))
    {
        return !rest.is_empty() && !matches!(rest, "." | "..");
    }
    let Some((first, tail)) = path.split_once('/') else {
        return false;
    };
    if first.is_empty() || tail.is_empty() {
        return false;
    }
    let last = tail.rsplit_once('/').map_or(tail, |(_, name)| name);
    if last.is_empty() || matches!(last, "." | "..") {
        return false;
    }
    let all_numeric_segments = path
        .split('/')
        .all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()));
    !all_numeric_segments
}

fn is_prose_file_path(path: &str, has_location: bool) -> bool {
    if !path.contains('/') {
        return has_location && is_bare_file_name(path);
    }
    if !is_path_candidate(path) || path.starts_with("~/") || path.starts_with("../") {
        return false;
    }
    let body = path
        .strip_prefix('/')
        .or_else(|| path.strip_prefix("./"))
        .unwrap_or(path);
    if body
        .split('/')
        .any(|seg| seg == ".." || (seg != "." && seg.ends_with('.')))
    {
        return false;
    }
    if path.starts_with('/') || path.starts_with("./") {
        return true;
    }
    let Some((first, tail)) = path.split_once('/') else {
        return false;
    };
    if is_bare_domain_segment(first) {
        return false;
    }
    let filename = tail.rsplit_once('/').map_or(tail, |(_, name)| name);
    has_file_extension(filename) || is_named_dotfile(filename) || is_well_known_filename(filename)
}

fn is_bare_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHECK_PATH_BYTES
        && !name.contains(['/', ':', '#'])
        && !name
            .chars()
            .any(|ch| ch.is_control() || is_hard_delimiter(ch, ScanSurface::Prose))
        && (has_recognized_bare_extension(name) || is_well_known_filename(name))
}

fn is_bare_domain_segment(segment: &str) -> bool {
    if segment.starts_with('.') {
        return false;
    }
    if segment.eq_ignore_ascii_case("docs.rs") {
        return true;
    }
    let Some((label, tld)) = segment.rsplit_once('.') else {
        return false;
    };
    !label.is_empty()
        && !label.ends_with('.')
        && COMMON_DOMAIN_TLDS
            .iter()
            .any(|known| tld.eq_ignore_ascii_case(known))
}

fn split_file_extension(filename: &str) -> Option<(&str, &str)> {
    let (stem, ext) = filename.rsplit_once('.')?;
    if stem.is_empty()
        || stem.starts_with('.')
        || stem.ends_with('.')
        || stem.contains("..")
        || !stem.chars().any(char::is_alphanumeric)
    {
        return None;
    }
    let ext_bytes = ext.as_bytes();
    let valid_ext = !ext_bytes.is_empty()
        && ext_bytes[0].is_ascii_alphabetic()
        && ext_bytes.iter().all(u8::is_ascii_alphanumeric);
    valid_ext.then_some((stem, ext))
}

fn has_file_extension(filename: &str) -> bool {
    split_file_extension(filename).is_some()
}

fn has_recognized_bare_extension(filename: &str) -> bool {
    split_file_extension(filename).is_some_and(|(_, ext)| {
        RECOGNIZED_BARE_FILE_EXTENSIONS
            .iter()
            .any(|known| ext.eq_ignore_ascii_case(known))
    })
}

fn is_well_known_filename(filename: &str) -> bool {
    WELL_KNOWN_FILENAMES.contains(&filename)
}

fn is_named_dotfile(filename: &str) -> bool {
    let Some(rest) = filename.strip_prefix('.') else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_alphabetic() && chars.all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

pub(super) const fn is_box_border_char(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}')
}

const fn is_unicode_quote_or_cjk_punct(ch: char) -> bool {
    matches!(
        ch,
        '‘' | '’'
            | '“'
            | '”'
            | '„'
            | '«'
            | '»'
            | '…'
            | '、'
            | '。'
            | '〈'
            | '〉'
            | '《'
            | '》'
            | '「'
            | '」'
            | '『'
            | '』'
            | '【'
            | '】'
            | '！'
            | '（'
            | '）'
            | '，'
            | '．'
            | '：'
            | '；'
            | '？'
    )
}

fn is_uri_run_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(ch, '"' | '\'' | '`')
        || is_unicode_quote_or_cjk_punct(ch)
}

fn is_hard_delimiter(ch: char, surface: ScanSurface) -> bool {
    if ch == '\0' {
        return false;
    }
    ch.is_whitespace()
        || ch.is_control()
        || is_box_border_char(ch)
        || (surface == ScanSurface::Prose && is_unicode_quote_or_cjk_punct(ch))
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '|'
                | '*'
                | '?'
                | ';'
                | ','
                | '='
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
        )
}
