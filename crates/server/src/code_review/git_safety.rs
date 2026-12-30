// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};

use super::diff::DiffInspectError;

const MAX_AGENTS_MD_BYTES: usize = 64 * 1024;
const MAX_GIT_POINTER_BYTES: usize = 4096;
const MAX_GIT_CONFIG_BYTES: usize = 512 * 1024;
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
const GIT_REFS_SUBDIRS: &[&str] = &["heads", "tags", "remotes"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceGitState {
    NotAGitRepo,
    GitRepo,
}

pub(crate) fn open_confined_workspace(
    workspace_root: &Path,
    normalized_subdir: &str,
) -> Result<(ConfinedDir, Option<ConfinedDir>), DiffInspectError> {
    let root_dir = ConfinedDir::open_nofollow(workspace_root).map_err(|source| {
        DiffInspectError::WorkspaceSubdirUnavailable {
            path: workspace_root.to_path_buf(),
            source,
        }
    })?;
    if normalized_subdir.is_empty() {
        return Ok((root_dir, None));
    }
    let mut segments = normalized_subdir.split('/').filter(|seg| !seg.is_empty());
    let Some(first) = segments.next() else {
        return Ok((root_dir, None));
    };
    let mut subdir = root_dir
        .open_subdir_nofollow(OsStr::new(first))
        .map_err(|source| DiffInspectError::WorkspaceSubdirUnavailable {
            path: root_dir.as_path().join(first),
            source,
        })?;
    for segment in segments {
        let next_path = subdir.as_path().join(segment);
        subdir = subdir
            .open_subdir_nofollow(OsStr::new(segment))
            .map_err(|source| DiffInspectError::WorkspaceSubdirUnavailable {
                path: next_path,
                source,
            })?;
    }
    Ok((root_dir, Some(subdir)))
}

pub(crate) fn verify_workspace_git_entry(
    root_dir: &ConfinedDir,
) -> Result<WorkspaceGitState, DiffInspectError> {
    let root_path = root_dir.as_path();
    let dot_git_path = root_path.join(".git");
    match root_dir.open_subdir_nofollow(OsStr::new(".git")) {
        Ok(git_dir) => {
            verify_git_dir_internals(&git_dir)?;
            if let Some(common_dir) = verify_optional_confined_commondir(&git_dir, root_path)? {
                verify_git_dir_internals(&common_dir)?;
            }
            Ok(WorkspaceGitState::GitRepo)
        }
        Err(ConfinedPathError::NotFound) => Ok(WorkspaceGitState::NotAGitRepo),
        Err(ConfinedPathError::NotDirectory(_)) => {
            verify_confined_gitfile(root_dir, &dot_git_path)?;
            Ok(WorkspaceGitState::GitRepo)
        }
        Err(_) => Err(DiffInspectError::UnsafeGitConfig { path: dot_git_path }),
    }
}

pub(crate) fn read_confined_agents_md(
    dir: &ConfinedDir,
) -> Result<Option<String>, DiffInspectError> {
    let path = dir.as_path().join("AGENTS.md");
    let Some(file) = dir
        .open_regular_file_nofollow(OsStr::new("AGENTS.md"))
        .map_err(|source| DiffInspectError::ReadAgentsMd {
            path: path.clone(),
            source,
        })?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_AGENTS_MD_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|source| DiffInspectError::ReadAgentsMd { path, source })?;
    let truncated = read_len > MAX_AGENTS_MD_BYTES;
    if truncated {
        bytes.truncate(MAX_AGENTS_MD_BYTES);
    }
    let content = decode_bounded_text(&bytes, truncated);
    Ok((!content.is_empty()).then_some(content))
}

#[must_use]
pub(crate) fn decode_bounded_text(bytes: &[u8], truncated: bool) -> String {
    let text = String::from_utf8_lossy(bytes);
    if truncated && let Some((complete, _)) = text.rsplit_once('\n') {
        return complete.trim_end().to_owned();
    }
    text.trim_end().to_owned()
}

fn verify_confined_gitfile(
    root_dir: &ConfinedDir,
    dot_git_path: &Path,
) -> Result<(), DiffInspectError> {
    let raw_pointer = read_required_pointer_file(root_dir, OsStr::new(".git"), dot_git_path)?;
    let Some(raw_target) = raw_pointer
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
    else {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        });
    };
    let candidate = resolve_relative_path(root_dir.as_path(), Path::new(raw_target));
    let git_dir =
        ConfinedDir::open_nofollow(&candidate).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        })?;
    if git_dir.as_path().starts_with(root_dir.as_path()) {
        verify_git_dir_internals(&git_dir)?;
        if let Some(common_dir) = verify_optional_confined_commondir(&git_dir, root_dir.as_path())?
        {
            verify_git_dir_internals(&common_dir)?;
        }
        return Ok(());
    }
    if let Some(common_dir) = open_verified_linked_worktree_common_dir(&git_dir, root_dir.as_path())
    {
        verify_git_dir_internals(&git_dir)?;
        verify_git_dir_internals(&common_dir)?;
        return Ok(());
    }
    Err(DiffInspectError::UnsafeGitConfig {
        path: dot_git_path.to_path_buf(),
    })
}

fn verify_optional_confined_commondir(
    git_dir: &ConfinedDir,
    root_path: &Path,
) -> Result<Option<ConfinedDir>, DiffInspectError> {
    let commondir_path = git_dir.as_path().join("commondir");
    match git_dir.verify_regular_file_nofollow(OsStr::new("commondir")) {
        Err(ConfinedPathError::NotFound) => return Ok(None),
        Ok(()) => {}
        Err(_) => {
            return Err(DiffInspectError::UnsafeGitConfig {
                path: commondir_path,
            });
        }
    }
    let raw_common = read_required_pointer_file(git_dir, OsStr::new("commondir"), &commondir_path)?;
    let trimmed = raw_common.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: commondir_path,
        });
    }
    let candidate = resolve_relative_path(git_dir.as_path(), Path::new(trimmed));
    let common_dir =
        ConfinedDir::open_nofollow(&candidate).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: commondir_path.clone(),
        })?;
    if !common_dir.as_path().starts_with(root_path) {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: commondir_path,
        });
    }
    Ok(Some(common_dir))
}

fn open_verified_linked_worktree_common_dir(
    git_dir: &ConfinedDir,
    root_path: &Path,
) -> Option<ConfinedDir> {
    let git_dir_path = git_dir.as_path();
    let worktrees_dir = git_dir_path.parent()?;
    if worktrees_dir.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    let expected_common = worktrees_dir.parent()?;
    let back_ptr_path = git_dir_path.join("gitdir");
    let raw_back_ptr =
        read_required_pointer_file(git_dir, OsStr::new("gitdir"), &back_ptr_path).ok()?;
    let trimmed_back_ptr = raw_back_ptr.trim();
    if trimmed_back_ptr.is_empty() || trimmed_back_ptr.chars().any(char::is_control) {
        return None;
    }
    let back_ptr = Path::new(trimmed_back_ptr);
    if back_ptr.file_name() != Some(OsStr::new(".git")) {
        return None;
    }
    let back_parent = back_ptr.parent()?;
    let opened_parent = ConfinedDir::open_nofollow(back_parent).ok()?;
    if opened_parent.as_path() != root_path {
        return None;
    }
    let commondir_path = git_dir_path.join("commondir");
    let raw_common =
        read_required_pointer_file(git_dir, OsStr::new("commondir"), &commondir_path).ok()?;
    let trimmed_common = raw_common.trim();
    if trimmed_common.is_empty() || trimmed_common.chars().any(char::is_control) {
        return None;
    }
    let common_candidate = resolve_relative_path(git_dir_path, Path::new(trimmed_common));
    let opened_common = ConfinedDir::open_nofollow(&common_candidate).ok()?;
    (opened_common.as_path() == expected_common).then_some(opened_common)
}

fn verify_git_dir_internals(git_dir: &ConfinedDir) -> Result<(), DiffInspectError> {
    for &name in GIT_CRITICAL_FILES {
        match git_dir.verify_regular_file_nofollow(OsStr::new(name)) {
            Ok(()) | Err(ConfinedPathError::NotFound) => {}
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig {
                    path: git_dir.as_path().join(name),
                });
            }
        }
    }
    for &name in GIT_CRITICAL_DIRS {
        match git_dir.open_subdir_nofollow(OsStr::new(name)) {
            Ok(subdir) => {
                if name == "objects" {
                    verify_git_objects_dir(&subdir)?;
                } else if name == "refs" {
                    verify_optional_subdirs_nofollow(&subdir, GIT_REFS_SUBDIRS)?;
                }
            }
            Err(ConfinedPathError::NotFound) => {}
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig {
                    path: git_dir.as_path().join(name),
                });
            }
        }
    }
    verify_optional_git_config_file(git_dir, OsStr::new("config"))?;
    verify_optional_git_config_file(git_dir, OsStr::new("config.worktree"))?;
    Ok(())
}

fn verify_git_objects_dir(objects_dir: &ConfinedDir) -> Result<(), DiffInspectError> {
    verify_optional_subdirs_nofollow(objects_dir, &["pack"])?;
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

fn verify_optional_subdirs_nofollow(
    dir: &ConfinedDir,
    names: &[&str],
) -> Result<(), DiffInspectError> {
    for &name in names {
        match dir.open_subdir_nofollow(OsStr::new(name)) {
            Ok(_) | Err(ConfinedPathError::NotFound) => {}
            Err(_) => {
                return Err(DiffInspectError::UnsafeGitConfig {
                    path: dir.as_path().join(name),
                });
            }
        }
    }
    Ok(())
}

fn verify_optional_git_config_file(
    git_dir: &ConfinedDir,
    name: &OsStr,
) -> Result<(), DiffInspectError> {
    let path = git_dir.as_path().join(name);
    match git_dir.verify_regular_file_nofollow(name) {
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Ok(()) => {}
        Err(_) => return Err(DiffInspectError::UnsafeGitConfig { path }),
    }
    let Some(file) = git_dir
        .open_regular_file_nofollow(name)
        .map_err(|_| DiffInspectError::UnsafeGitConfig { path: path.clone() })?
    else {
        return Err(DiffInspectError::UnsafeGitConfig { path });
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
    if !is_safe_git_config_text(&text) {
        return Err(DiffInspectError::UnsafeGitConfig { path });
    }
    Ok(())
}

fn is_safe_git_config_text(text: &str) -> bool {
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut in_core_section = false;
    for raw_line in content.lines() {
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
        if in_core_section && is_worktree_config_key(rest) {
            return false;
        }
    }
    true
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

fn read_required_pointer_file(
    dir: &ConfinedDir,
    name: &OsStr,
    error_path: &Path,
) -> Result<String, DiffInspectError> {
    dir.verify_regular_file_nofollow(name)
        .map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        })?;
    let Some(file) =
        dir.open_regular_file_nofollow(name)
            .map_err(|_| DiffInspectError::UnsafeGitConfig {
                path: error_path.to_path_buf(),
            })?
    else {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        });
    };
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_GIT_POINTER_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file.take(max_read).read_to_end(&mut bytes).map_err(|_| {
        DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        }
    })?;
    if read_len > MAX_GIT_POINTER_BYTES {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        });
    }
    String::from_utf8(bytes).map_err(|_| DiffInspectError::UnsafeGitConfig {
        path: error_path.to_path_buf(),
    })
}

fn resolve_relative_path(base: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    }
}
