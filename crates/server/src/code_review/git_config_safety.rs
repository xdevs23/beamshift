// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};

use super::diff::DiffInspectError;

const MAX_GIT_CONFIG_BYTES: usize = 512 * 1024;
const MAX_GIT_DIR_WALK_DEPTH: usize = 32;
const MAX_GIT_DIR_WALK_ENTRIES: usize = 100_000;
const GIT_CRITICAL_FILES: &[&str] = &[
    "HEAD",
    "index",
    "packed-refs",
    "config",
    "config.worktree",
    "shallow",
];
const GIT_CRITICAL_DIRS: &[&str] = &["objects", "refs", "logs", "info"];
const GIT_FORBIDDEN_ALTERNATES: &[&str] = &["alternates", "http-alternates"];

struct DirWalkState {
    visited_dirs: HashSet<(u64, u64)>,
    visited_entries: usize,
}

impl DirWalkState {
    fn new(root_path: &Path) -> Result<Self, DiffInspectError> {
        let mut visited_dirs = HashSet::new();
        let meta =
            fs::symlink_metadata(root_path).map_err(|_| DiffInspectError::UnsafeGitConfig {
                path: root_path.to_path_buf(),
            })?;
        visited_dirs.extend([(meta.dev(), meta.ino())]);
        Ok(Self {
            visited_dirs,
            visited_entries: 0,
        })
    }

    fn enter_dir(&mut self, path: &Path, depth: usize) -> Result<(), DiffInspectError> {
        if depth > MAX_GIT_DIR_WALK_DEPTH {
            return Err(DiffInspectError::UnsafeGitConfig {
                path: path.to_path_buf(),
            });
        }
        let meta = fs::symlink_metadata(path).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: path.to_path_buf(),
        })?;
        if !self.visited_dirs.insert((meta.dev(), meta.ino())) {
            return Err(DiffInspectError::UnsafeGitConfig {
                path: path.to_path_buf(),
            });
        }
        Ok(())
    }

    fn record_entry(&mut self, path: &Path) -> Result<(), DiffInspectError> {
        self.visited_entries = self.visited_entries.saturating_add(1);
        if self.visited_entries > MAX_GIT_DIR_WALK_ENTRIES {
            return Err(DiffInspectError::UnsafeGitConfig {
                path: path.to_path_buf(),
            });
        }
        Ok(())
    }
}

pub(super) fn verify_git_dir_internals(
    git_dir: &ConfinedDir,
    expected_worktree: Option<&Path>,
    confinement_root: &Path,
    allowed_repo_symlink_root: Option<&Path>,
) -> Result<(), DiffInspectError> {
    let mut walk_state = DirWalkState::new(git_dir.as_path())?;
    for &name in GIT_CRITICAL_FILES {
        let entry_path = git_dir.as_path().join(name);
        match git_dir.verify_regular_file_nofollow(OsStr::new(name)) {
            Ok(()) | Err(ConfinedPathError::NotFound) => {}
            Err(ConfinedPathError::Symlink) => {
                if !is_confined_repo_symlink_regular_file(&entry_path, allowed_repo_symlink_root) {
                    return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
                }
            }
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
            }
        }
    }
    for &name in GIT_CRITICAL_DIRS {
        let entry_path = git_dir.as_path().join(name);
        match git_dir.open_subdir_nofollow(OsStr::new(name)) {
            Ok(subdir) => {
                if name == "objects" {
                    verify_git_objects_alternates(&subdir)?;
                }
                verify_dir_tree_no_symlinks(
                    &subdir,
                    allowed_repo_symlink_root,
                    1,
                    &mut walk_state,
                )?;
            }
            Err(ConfinedPathError::NotFound) => {}
            Err(ConfinedPathError::Symlink) => {
                let Some(subdir) =
                    open_confined_repo_symlink_dir(&entry_path, allowed_repo_symlink_root)
                else {
                    return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
                };
                if name == "objects" {
                    verify_git_objects_alternates(&subdir)?;
                }
                verify_dir_tree_no_symlinks(
                    &subdir,
                    allowed_repo_symlink_root,
                    1,
                    &mut walk_state,
                )?;
            }
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
            }
        }
    }
    verify_optional_git_config_file(
        git_dir,
        OsStr::new("config"),
        expected_worktree,
        confinement_root,
        allowed_repo_symlink_root,
    )?;
    verify_optional_git_config_file(
        git_dir,
        OsStr::new("config.worktree"),
        expected_worktree,
        confinement_root,
        allowed_repo_symlink_root,
    )?;
    Ok(())
}

fn verify_git_objects_alternates(objects_dir: &ConfinedDir) -> Result<(), DiffInspectError> {
    match objects_dir.open_subdir_nofollow(OsStr::new("info")) {
        Ok(info_dir) => {
            for &name in GIT_FORBIDDEN_ALTERNATES {
                if !matches!(
                    info_dir.verify_regular_file_nofollow(OsStr::new(name)),
                    Err(ConfinedPathError::NotFound)
                ) {
                    return Err(DiffInspectError::UnsafeGitConfig {
                        path: info_dir.as_path().join(name),
                    });
                }
            }
            Ok(())
        }
        Err(ConfinedPathError::NotFound) => Ok(()),
        Err(_) => Err(DiffInspectError::UnsafeGitConfig {
            path: objects_dir.as_path().join("info"),
        }),
    }
}

fn verify_dir_tree_no_symlinks(
    dir: &ConfinedDir,
    allowed_repo_symlink_root: Option<&Path>,
    depth: usize,
    walk_state: &mut DirWalkState,
) -> Result<(), DiffInspectError> {
    walk_state.enter_dir(dir.as_path(), depth)?;
    let names = dir
        .list_entry_names()
        .map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: dir.as_path().to_path_buf(),
        })?;
    for name in names {
        let entry_path = dir.as_path().join(&name);
        walk_state.record_entry(&entry_path)?;
        match dir.open_subdir_nofollow(&name) {
            Ok(child_dir) => verify_dir_tree_no_symlinks(
                &child_dir,
                allowed_repo_symlink_root,
                depth + 1,
                walk_state,
            )?,
            Err(ConfinedPathError::NotDirectory(_)) => {
                match dir.verify_regular_file_nofollow(&name) {
                    Ok(()) | Err(ConfinedPathError::NotFound) => {}
                    Err(_) => {
                        return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
                    }
                }
            }
            Err(ConfinedPathError::Symlink) => {
                if let Some(child_dir) =
                    open_confined_repo_symlink_dir(&entry_path, allowed_repo_symlink_root)
                {
                    verify_dir_tree_no_symlinks(
                        &child_dir,
                        allowed_repo_symlink_root,
                        depth + 1,
                        walk_state,
                    )?;
                } else if !is_confined_repo_symlink_regular_file(
                    &entry_path,
                    allowed_repo_symlink_root,
                ) {
                    return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
                }
            }
            Err(ConfinedPathError::NotFound) => {}
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig { path: entry_path });
            }
        }
    }
    Ok(())
}

fn verify_optional_git_config_file(
    git_dir: &ConfinedDir,
    name: &OsStr,
    expected_worktree: Option<&Path>,
    confinement_root: &Path,
    allowed_repo_symlink_root: Option<&Path>,
) -> Result<(), DiffInspectError> {
    let path = git_dir.as_path().join(name);
    let file = match git_dir.verify_regular_file_nofollow(name) {
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Ok(()) => git_dir
            .open_regular_file_nofollow(name)
            .map_err(|_| DiffInspectError::UnsafeGitConfig { path: path.clone() })?
            .ok_or_else(|| DiffInspectError::UnsafeGitConfig { path: path.clone() })?,
        Err(ConfinedPathError::Symlink) => {
            let Some(resolved) =
                resolve_confined_repo_symlink_regular_file(&path, allowed_repo_symlink_root)
            else {
                return Err(DiffInspectError::UnsafeGitConfig { path });
            };
            File::open(&resolved)
                .map_err(|_| DiffInspectError::UnsafeGitConfig { path: path.clone() })?
        }
        Err(_) => return Err(DiffInspectError::UnsafeGitConfig { path }),
    };
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_GIT_CONFIG_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|_| DiffInspectError::UnsafeGitConfig { path: path.clone() })?;
    if read_len > MAX_GIT_CONFIG_BYTES || bytes.contains(&0) {
        return Err(DiffInspectError::UnsafeGitConfig { path });
    }
    let text = String::from_utf8_lossy(&bytes);
    if !is_safe_git_config_text(
        &text,
        git_dir.as_path(),
        expected_worktree,
        confinement_root,
    ) {
        return Err(DiffInspectError::UnsafeGitConfig { path });
    }
    Ok(())
}

fn resolve_confined_repo_symlink_regular_file(
    path: &Path,
    allowed_repo_symlink_root: Option<&Path>,
) -> Option<PathBuf> {
    let repo_root = allowed_repo_symlink_root?;
    let canonical = fs::canonicalize(path).ok()?;
    if !canonical.starts_with(repo_root) {
        return None;
    }
    let meta = fs::symlink_metadata(&canonical).ok()?;
    (!meta.file_type().is_symlink() && meta.file_type().is_file()).then_some(canonical)
}

fn is_confined_repo_symlink_regular_file(
    path: &Path,
    allowed_repo_symlink_root: Option<&Path>,
) -> bool {
    resolve_confined_repo_symlink_regular_file(path, allowed_repo_symlink_root).is_some()
}

fn open_confined_repo_symlink_dir(
    path: &Path,
    allowed_repo_symlink_root: Option<&Path>,
) -> Option<ConfinedDir> {
    let repo_root = allowed_repo_symlink_root?;
    let canonical = fs::canonicalize(path).ok()?;
    if !canonical.starts_with(repo_root) {
        return None;
    }
    let dir = ConfinedDir::open_nofollow(&canonical).ok()?;
    dir.as_path().starts_with(repo_root).then_some(dir)
}

fn is_safe_git_config_text(
    text: &str,
    git_dir_path: &Path,
    expected_worktree: Option<&Path>,
    confinement_root: &Path,
) -> bool {
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(logical_lines) = unfold_git_config_logical_lines(content) else {
        return false;
    };
    let mut in_core_section = false;
    for raw_line in &logical_lines {
        let mut rest = raw_line.trim_start();
        if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
            continue;
        }
        while rest.starts_with('[') {
            let Some((section_name, after_header)) = parse_git_config_section_header(rest) else {
                return false;
            };
            if section_name.eq_ignore_ascii_case("include")
                || section_name.eq_ignore_ascii_case("includeif")
            {
                return false;
            }
            in_core_section = section_name.eq_ignore_ascii_case("core");
            rest = after_header.trim_start();
        }
        if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
            continue;
        }
        if in_core_section
            && is_worktree_config_key(rest)
            && !is_safe_core_worktree_entry(rest, git_dir_path, expected_worktree, confinement_root)
        {
            return false;
        }
    }
    true
}

fn unfold_git_config_logical_lines(content: &str) -> Option<Vec<String>> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_comment = false;
    let mut escaped = false;
    let mut chars = content.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_comment {
            if ch == '\n' {
                in_comment = false;
                lines.push(std::mem::take(&mut current));
            }
            continue;
        }
        if escaped {
            escaped = false;
            if ch == '\n' {
                continue;
            }
            if ch == '\r' && chars.next_if_eq(&'\n').is_some() {
                continue;
            }
            current.push('\\');
            current.push(ch);
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '#' | ';' if !in_quotes => in_comment = true,
            '\n' => {
                if in_quotes {
                    return None;
                }
                lines.push(std::mem::take(&mut current));
            }
            '\r' if chars.next_if_eq(&'\n').is_some() => {
                if in_quotes {
                    return None;
                }
                lines.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    if in_quotes || escaped {
        return None;
    }
    if !current.is_empty() {
        lines.push(current);
    }
    Some(lines)
}

fn is_safe_core_worktree_entry(
    rest: &str,
    git_dir_path: &Path,
    expected_worktree: Option<&Path>,
    confinement_root: &Path,
) -> bool {
    let Some(target_worktree) = expected_worktree else {
        return false;
    };
    let Some(raw_value) = parse_config_entry_value(rest) else {
        return false;
    };
    if raw_value.is_empty() || raw_value.chars().any(char::is_control) {
        return false;
    }
    let candidate = resolve_relative_path(git_dir_path, Path::new(&raw_value));
    let Ok(opened) = ConfinedDir::open_nofollow(&candidate) else {
        return false;
    };
    opened.as_path() == target_worktree && opened.as_path().starts_with(confinement_root)
}

fn parse_config_entry_value(rest: &str) -> Option<String> {
    let (_, rhs) = rest.split_once('=')?;
    let trimmed = rhs.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            match ch {
                '\\' | '"' => out.push(ch),
                _ => return None,
            }
            escaped = false;
        } else if in_quotes {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            } else {
                out.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '#' || ch == ';' {
            break;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if in_quotes || escaped {
        return None;
    }
    let value = out.trim_end().to_owned();
    (!value.is_empty()).then_some(value)
}

fn parse_git_config_section_header(input: &str) -> Option<(&str, &str)> {
    let after_open = input.strip_prefix('[')?;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in after_open.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ']' {
            let header = &after_open[..idx];
            let rest = &after_open[idx + 1..];
            let section_name = header
                .trim_start()
                .split(|c: char| c.is_ascii_whitespace() || c == '"' || c == '.')
                .next()
                .unwrap_or("");
            return Some((section_name, rest));
        }
    }
    None
}

fn is_worktree_config_key(rest: &str) -> bool {
    let key = rest
        .split(|c: char| c == '=' || c.is_whitespace() || c == '#' || c == ';')
        .next()
        .unwrap_or("");
    key.eq_ignore_ascii_case("worktree")
}

fn resolve_relative_path(base: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    }
}
