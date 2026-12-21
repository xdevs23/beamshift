// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitChangedFileDto, GitFileChangeKindWire, GitFileGroupWire, GitHeadState, GitRepoStatus,
    GitStatusResponse, GitSyncAction,
};

pub const FILE_FILTER_MIN_COUNT: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GitFileKey {
    pub group: GitFileGroupWire,
    pub path: String,
    pub old_path: Option<String>,
}

impl GitFileKey {
    #[must_use]
    pub fn from_file(file: &GitChangedFileDto) -> Self {
        Self {
            group: file.group,
            path: file.path.clone(),
            old_path: file.old_path.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitBannerTone {
    Done,
    Warn,
    Failed,
}

impl GitBannerTone {
    #[must_use]
    pub const fn data_tone(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Warn => "warn",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitBanner {
    pub tone: GitBannerTone,
    pub title: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitTriggerTone {
    Info,
    Done,
    Warn,
    Failed,
    Neutral,
}

impl GitTriggerTone {
    #[must_use]
    pub const fn data_tone(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Done => "done",
            Self::Warn => "warn",
            Self::Failed => "failed",
            Self::Neutral => "neutral",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncActionAvailability {
    pub enabled: bool,
    pub disabled_reason: Option<&'static str>,
}

impl SyncActionAvailability {
    #[must_use]
    pub const fn enabled() -> Self {
        Self {
            enabled: true,
            disabled_reason: None,
        }
    }

    #[must_use]
    pub const fn disabled(reason: &'static str) -> Self {
        Self {
            enabled: false,
            disabled_reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncControlsState {
    pub fetch: SyncActionAvailability,
    pub pull: SyncActionAvailability,
    pub push: SyncActionAvailability,
}

impl SyncControlsState {
    const fn all_disabled(reason: &'static str) -> Self {
        let blocked = SyncActionAvailability::disabled(reason);
        Self {
            fetch: blocked,
            pull: blocked,
            push: blocked,
        }
    }
}

#[must_use]
pub fn branch_display_label(status: &GitStatusResponse, mobile: bool) -> String {
    match &status.repo {
        GitRepoStatus::NotGitRepo | GitRepoStatus::Unknown => {
            if mobile {
                String::from("No Git")
            } else {
                String::from("Not a Git repo")
            }
        }
        GitRepoStatus::Repo(repo) => match &repo.head {
            GitHeadState::Branch { name, .. } => {
                if name.is_empty() {
                    String::from("HEAD")
                } else {
                    name.clone()
                }
            }
            GitHeadState::Detached { short_sha } => {
                if short_sha.is_empty() {
                    String::from("detached")
                } else if mobile {
                    short_sha.clone()
                } else {
                    format!("detached @ {short_sha}")
                }
            }
            GitHeadState::Unborn { branch } => branch
                .as_deref()
                .filter(|value| !value.is_empty())
                .map_or_else(|| String::from("unborn"), str::to_owned),
            GitHeadState::Unknown => String::from("HEAD"),
        },
    }
}

#[must_use]
pub fn drawer_heading_label(status: &GitStatusResponse) -> String {
    match &status.repo {
        GitRepoStatus::NotGitRepo | GitRepoStatus::Unknown => String::from("Not a Git repository"),
        GitRepoStatus::Repo(_) => branch_display_label(status, false),
    }
}

#[must_use]
pub fn dirty_summary_label(status: &GitStatusResponse) -> Option<String> {
    let repo = status.as_repo()?;
    if !repo.conflicts.is_empty() {
        let count = repo.conflicts.len();
        return Some(if count == 1 {
            String::from("1 conflict")
        } else {
            format!("{count} conflicts")
        });
    }
    let total = repo.total_changed_files();
    if total == 0 {
        return Some(String::from("Clean"));
    }
    if matches!(repo.head, GitHeadState::Unborn { .. }) {
        return Some(format!("{total} untracked"));
    }
    Some(format!("{total} changed"))
}

#[must_use]
pub fn trigger_tone(
    status: &GitStatusResponse,
    sync_in_flight: Option<GitSyncAction>,
) -> GitTriggerTone {
    let Some(repo) = status.as_repo() else {
        return GitTriggerTone::Neutral;
    };
    if sync_in_flight.is_some() {
        return GitTriggerTone::Info;
    }
    if !repo.conflicts.is_empty() {
        return GitTriggerTone::Failed;
    }
    if matches!(repo.head, GitHeadState::Detached { .. }) || repo.head.behind() > 0 {
        return GitTriggerTone::Warn;
    }
    if repo.total_changed_files() > 0 || repo.head.ahead() > 0 {
        return GitTriggerTone::Info;
    }
    GitTriggerTone::Done
}

#[must_use]
pub fn split_dir_and_name(path: &str) -> (Option<&str>, &str) {
    match path.rsplit_once('/') {
        Some((dir, name)) if !dir.is_empty() => (Some(dir), name),
        _ => (None, path),
    }
}

#[must_use]
pub const fn change_kind_code(kind: GitFileChangeKindWire) -> &'static str {
    match kind {
        GitFileChangeKindWire::Modified => "M",
        GitFileChangeKindWire::Added => "A",
        GitFileChangeKindWire::Deleted => "D",
        GitFileChangeKindWire::Renamed => "R",
        GitFileChangeKindWire::Copied => "C",
        GitFileChangeKindWire::Untracked => "?",
        GitFileChangeKindWire::Conflict => "U",
        GitFileChangeKindWire::Unknown => "•",
    }
}

#[must_use]
pub const fn change_kind_color_class(kind: GitFileChangeKindWire) -> &'static str {
    match kind {
        GitFileChangeKindWire::Modified
        | GitFileChangeKindWire::Renamed
        | GitFileChangeKindWire::Copied => "text-info",
        GitFileChangeKindWire::Added => "text-done",
        GitFileChangeKindWire::Deleted | GitFileChangeKindWire::Conflict => "text-danger-text",
        GitFileChangeKindWire::Untracked | GitFileChangeKindWire::Unknown => "text-text-muted",
    }
}

#[must_use]
pub const fn group_label(group: GitFileGroupWire) -> &'static str {
    match group {
        GitFileGroupWire::Conflict => "Merge conflicts",
        GitFileGroupWire::Staged => "Staged",
        GitFileGroupWire::Unstaged => "Unstaged",
        GitFileGroupWire::Untracked => "Untracked",
        GitFileGroupWire::Unknown => "Other",
    }
}

#[must_use]
pub const fn diff_group_label(group: GitFileGroupWire) -> &'static str {
    match group {
        GitFileGroupWire::Conflict => "Conflict",
        GitFileGroupWire::Staged => "Staged",
        GitFileGroupWire::Unstaged => "Unstaged",
        GitFileGroupWire::Untracked => "Untracked",
        GitFileGroupWire::Unknown => "Other",
    }
}

#[must_use]
pub const fn group_row_tone(group: GitFileGroupWire) -> &'static str {
    match group {
        GitFileGroupWire::Conflict => "failed",
        GitFileGroupWire::Staged => "done",
        GitFileGroupWire::Unstaged => "info",
        GitFileGroupWire::Untracked | GitFileGroupWire::Unknown => "neutral",
    }
}

#[must_use]
pub const fn sync_action_label(action: GitSyncAction, in_flight: bool) -> &'static str {
    match (action, in_flight) {
        (GitSyncAction::Fetch, false) => "Fetch",
        (GitSyncAction::Fetch, true) => "Fetching…",
        (GitSyncAction::Pull, false) => "Pull",
        (GitSyncAction::Pull, true) => "Pulling…",
        (GitSyncAction::Push, false) => "Push",
        (GitSyncAction::Push, true) => "Pushing…",
    }
}

#[must_use]
pub const fn last_sync_label(action: GitSyncAction) -> &'static str {
    match action {
        GitSyncAction::Fetch => "Fetched just now",
        GitSyncAction::Pull => "Pulled just now",
        GitSyncAction::Push => "Pushed just now",
    }
}

#[must_use]
pub fn filter_files<'a>(files: &'a [GitChangedFileDto], query: &str) -> Vec<&'a GitChangedFileDto> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return files.iter().collect();
    }
    files
        .iter()
        .filter(|file| {
            file.path.to_ascii_lowercase().contains(&needle)
                || file
                    .old_path
                    .as_deref()
                    .is_some_and(|old| old.to_ascii_lowercase().contains(&needle))
        })
        .collect()
}

#[must_use]
pub fn status_find_file<'a>(
    status: &'a GitStatusResponse,
    key: &GitFileKey,
) -> Option<&'a GitChangedFileDto> {
    let repo = status.as_repo()?;
    let list = match key.group {
        GitFileGroupWire::Conflict => repo.conflicts.as_slice(),
        GitFileGroupWire::Staged => repo.staged.as_slice(),
        GitFileGroupWire::Unstaged => repo.unstaged.as_slice(),
        GitFileGroupWire::Untracked => repo.untracked.as_slice(),
        GitFileGroupWire::Unknown => &[],
    };
    list.iter().find(|item| item.path == key.path)
}

#[must_use]
pub const fn should_show_file_filter(total_files: usize) -> bool {
    total_files >= FILE_FILTER_MIN_COUNT
}

#[must_use]
pub fn compute_sync_controls(
    status: Option<&GitStatusResponse>,
    in_flight: Option<GitSyncAction>,
) -> SyncControlsState {
    if let Some(active) = in_flight {
        let reason = match active {
            GitSyncAction::Fetch => "Waiting for fetch to finish",
            GitSyncAction::Pull => "Waiting for pull to finish",
            GitSyncAction::Push => "Waiting for push to finish",
        };
        return SyncControlsState::all_disabled(reason);
    }

    let Some(status) = status else {
        return SyncControlsState::all_disabled("Loading Git status");
    };
    let Some(repo) = status.as_repo() else {
        return SyncControlsState::all_disabled("Directory is not a Git repository");
    };
    if !repo.has_remote {
        return SyncControlsState::all_disabled("No Git remote is configured");
    }

    let has_upstream = repo.head.upstream().is_some();
    let is_detached = matches!(repo.head, GitHeadState::Detached { .. });
    let is_unborn = matches!(repo.head, GitHeadState::Unborn { .. });

    let pull = if is_detached {
        SyncActionAvailability::disabled("Cannot pull on a detached HEAD")
    } else if !repo.conflicts.is_empty() {
        SyncActionAvailability::disabled("Resolve merge conflicts before pulling")
    } else if !has_upstream {
        SyncActionAvailability::disabled("No upstream branch configured")
    } else {
        SyncActionAvailability::enabled()
    };

    let push = if is_detached {
        SyncActionAvailability::disabled("Cannot push from a detached HEAD")
    } else if is_unborn {
        SyncActionAvailability::disabled("Create an initial commit before pushing")
    } else if !repo.conflicts.is_empty() {
        SyncActionAvailability::disabled("Resolve merge conflicts before pushing")
    } else if !has_upstream {
        SyncActionAvailability::disabled("No upstream branch configured")
    } else {
        SyncActionAvailability::enabled()
    };

    SyncControlsState {
        fetch: SyncActionAvailability::enabled(),
        pull,
        push,
    }
}

#[must_use]
pub fn is_conflict_marker_line(content: &str) -> bool {
    content.starts_with("<<<<<<<")
        || content.starts_with("=======")
        || content.starts_with(">>>>>>>")
}

#[must_use]
pub fn should_highlight_conflict_marker(group: GitFileGroupWire, content: &str) -> bool {
    group == GitFileGroupWire::Conflict && is_conflict_marker_line(content)
}

#[must_use]
pub fn format_changed_files_summary(count: usize) -> String {
    if count == 1 {
        String::from("1 changed file")
    } else {
        format!("{count} changed files")
    }
}
