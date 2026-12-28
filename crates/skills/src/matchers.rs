// SPDX-License-Identifier: AGPL-3.0-only

#[must_use]
pub(crate) fn tokenize_words(raw: &str) -> Vec<String> {
    raw.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|segment| !segment.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

#[must_use]
pub(crate) fn tokens_contain_phrase(tokens: &[String], term: &str) -> bool {
    let phrase = tokenize_words(term);
    if phrase.is_empty() || phrase.len() > tokens.len() {
        return false;
    }
    tokens
        .windows(phrase.len())
        .any(|window| window == phrase.as_slice())
}

#[must_use]
pub(crate) fn normalize_path(raw: &str) -> String {
    let mut normalized = raw.trim().replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_owned();
    }
    normalized.trim_start_matches('/').to_ascii_lowercase()
}

#[must_use]
pub(crate) fn normalized_path_matches_pattern(path: &str, raw_pattern: &str) -> bool {
    let pattern = normalize_path(raw_pattern);
    if path.is_empty() || pattern.is_empty() {
        return false;
    }

    if let Some(dir_prefix) = pattern.strip_suffix('/') {
        return path_has_dir_subpath(path, dir_prefix);
    }

    if pattern.contains('/') {
        if glob_match_segment(&pattern, path) {
            return true;
        }
        let mut cursor = path;
        while let Some((_, tail)) = cursor.split_once('/') {
            if glob_match_segment(&pattern, tail) {
                return true;
            }
            cursor = tail;
        }
        return false;
    }

    if pattern.contains('.') {
        let filename = path.rsplit('/').next().unwrap_or(path);
        return glob_match_segment(&pattern, filename);
    }

    path.split('/')
        .any(|segment| glob_match_segment(&pattern, segment))
}

fn path_has_dir_subpath(path: &str, dir_prefix: &str) -> bool {
    if path == dir_prefix {
        return true;
    }
    let with_slash = format!("{dir_prefix}/");
    if path.starts_with(&with_slash) {
        return true;
    }
    let inner = format!("/{dir_prefix}/");
    if path.contains(&inner) {
        return true;
    }
    let trailing = format!("/{dir_prefix}");
    path.ends_with(&trailing)
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pat_idx, mut text_idx) = (0usize, 0usize);
    let (mut star_pat_idx, mut star_text_idx) = (None, 0usize);

    while text_idx < t.len() {
        if pat_idx < p.len() && p[pat_idx] == t[text_idx] {
            pat_idx += 1;
            text_idx += 1;
        } else if pat_idx < p.len() && p[pat_idx] == b'*' {
            star_pat_idx = Some(pat_idx);
            pat_idx += 1;
            star_text_idx = text_idx;
        } else if let Some(saved_pat_idx) = star_pat_idx {
            star_text_idx += 1;
            text_idx = star_text_idx;
            pat_idx = saved_pat_idx + 1;
        } else {
            return false;
        }
    }

    while pat_idx < p.len() && p[pat_idx] == b'*' {
        pat_idx += 1;
    }
    pat_idx == p.len()
}
