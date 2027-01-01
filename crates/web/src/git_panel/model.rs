// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitChangedFileDto, GitFileChangeKindWire, GitFileDiffResponse, GitFileGroupWire, GitHeadState,
    GitRepoSnapshot, GitStatusResponse, GitSyncAction, WorkspaceGitRepoDto,
    WorkspaceVcsTopologyWire,
};

use crate::api::ClientApiError;
use crate::styles::RimTone;

pub const FILE_FILTER_MIN_COUNT: usize = 4;
const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_DAY: i64 = 86_400_000;

#[must_use]
pub fn replace_if_changed<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if *slot == next {
        return false;
    }
    *slot = next;
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffPayloadUpdate {
    Keep,
    Clear,
    Set(GitFileDiffResponse),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffResponseUpdate {
    pub clear_loading: bool,
    pub payload: DiffPayloadUpdate,
    pub next_error: Option<String>,
}

#[must_use]
pub fn resolve_diff_response(
    active_seq: u64,
    request_seq: u64,
    silent: bool,
    result: Result<GitFileDiffResponse, String>,
) -> Option<DiffResponseUpdate> {
    if active_seq != request_seq {
        return None;
    }
    match result {
        Ok(loaded) => Some(DiffResponseUpdate {
            clear_loading: true,
            payload: DiffPayloadUpdate::Set(loaded),
            next_error: None,
        }),
        Err(err) => Some(DiffResponseUpdate {
            clear_loading: true,
            payload: if silent {
                DiffPayloadUpdate::Keep
            } else {
                DiffPayloadUpdate::Clear
            },
            next_error: Some(err),
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitTriggerVisibility {
    Hidden,
    Repo,
    Error,
}

#[must_use]
pub fn trigger_visibility(
    status: Option<&GitStatusResponse>,
    status_error: Option<&str>,
) -> GitTriggerVisibility {
    match status {
        Some(response) if response.has_git_workspace() => GitTriggerVisibility::Repo,
        None if status_error.is_some() => GitTriggerVisibility::Error,
        Some(_) | None => GitTriggerVisibility::Hidden,
    }
}

pub const MAX_VISIBLE_REPOS: usize = 120;

#[must_use]
pub fn filter_repos<'a>(
    repos: &'a [WorkspaceGitRepoDto],
    query: &str,
) -> (Vec<&'a WorkspaceGitRepoDto>, usize) {
    let needle = query.trim().to_ascii_lowercase();
    let mut matched = Vec::new();
    let mut total_matched = 0_usize;
    for repo in repos {
        let is_match = needle.is_empty()
            || repo.rel_path.to_ascii_lowercase().contains(&needle)
            || repo
                .name
                .as_deref()
                .is_some_and(|name| name.to_ascii_lowercase().contains(&needle));
        if is_match {
            total_matched = total_matched.saturating_add(1);
            if matched.len() < MAX_VISIBLE_REPOS {
                matched.push(repo);
            }
        }
    }
    (matched, total_matched)
}

#[must_use]
pub fn format_repo_count_label(count: usize, truncated: bool) -> String {
    let suffix = if truncated { "+" } else { "" };
    if count == 1 && !truncated {
        String::from("1 repository")
    } else {
        format!("{count}{suffix} repositories")
    }
}

#[must_use]
pub fn is_multi_repo_partial_clean(status: &GitStatusResponse) -> bool {
    status.is_multi_repo() && (status.repos.len() > 1 || status.repos_truncated)
}

#[must_use]
pub fn trigger_branch_label(status: &GitStatusResponse, mobile: bool) -> String {
    if status.is_multi_repo() {
        if let Some(repo) = status.as_repo() {
            if let Some(selected) = status.selected_repo.as_deref() {
                if mobile {
                    let leaf = selected.rsplit('/').next().unwrap_or(selected);
                    return leaf.to_owned();
                }
                return format!("{selected} · {}", branch_display_label(repo, false));
            }
            return branch_display_label(repo, mobile);
        }
        return format_repo_count_label(status.repos.len(), status.repos_truncated);
    }
    status.as_repo().map_or_else(
        || String::from("Git"),
        |repo| branch_display_label(repo, mobile),
    )
}

#[must_use]
pub fn trigger_summary_label(status: &GitStatusResponse) -> String {
    match status.as_repo() {
        Some(repo) => {
            if !repo.conflicts.is_empty() || repo.total_changed_files() > 0 {
                dirty_summary_label(repo)
            } else if is_multi_repo_partial_clean(status) {
                format_repo_count_label(status.repos.len(), status.repos_truncated)
            } else {
                dirty_summary_label(repo)
            }
        }
        None if status.is_multi_repo() => String::from("Select repository"),
        None => String::from("Error"),
    }
}

#[must_use]
pub fn trigger_status_tone(
    status: &GitStatusResponse,
    sync_in_flight: Option<GitSyncAction>,
) -> GitTriggerTone {
    match status.as_repo() {
        Some(repo) => {
            let base = trigger_tone(repo, sync_in_flight);
            if base == GitTriggerTone::Done && is_multi_repo_partial_clean(status) {
                GitTriggerTone::Info
            } else {
                base
            }
        }
        None if status.is_multi_repo() => GitTriggerTone::Info,
        None => GitTriggerTone::Failed,
    }
}

#[must_use]
pub fn is_invalid_git_repo_error(err: &ClientApiError, has_selected_repo: bool) -> bool {
    has_selected_repo
        && (err.is_server_code(400, "invalid_git_repo")
            || err.is_server_code(404, "git_repo_missing_on_disk"))
}

#[must_use]
pub const fn topology_badge_label(topology: WorkspaceVcsTopologyWire) -> &'static str {
    match topology {
        WorkspaceVcsTopologyWire::RepoManifest => ".repo manifest",
        WorkspaceVcsTopologyWire::MultiGit => "Multi-repo",
        WorkspaceVcsTopologyWire::SingleGit
        | WorkspaceVcsTopologyWire::PlainDirectory
        | WorkspaceVcsTopologyWire::Unknown => "Git",
    }
}

#[must_use]
pub fn can_open_git_drawer(status: Option<&GitStatusResponse>, status_error: Option<&str>) -> bool {
    trigger_visibility(status, status_error) != GitTriggerVisibility::Hidden
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetChangeKind {
    None,
    WorktreeOnly,
    ProjectOrStage,
}

#[must_use]
pub fn classify_target_change(
    prev: Option<(Option<&str>, Option<&str>, bool)>,
    curr_pid: Option<&str>,
    curr_wt: Option<&str>,
    curr_in_sessions: bool,
) -> TargetChangeKind {
    if !curr_in_sessions || curr_pid.is_none() {
        return TargetChangeKind::ProjectOrStage;
    }
    let Some((prev_pid, prev_wt, prev_in_sessions)) = prev else {
        return TargetChangeKind::ProjectOrStage;
    };
    if !prev_in_sessions || prev_pid != curr_pid {
        return TargetChangeKind::ProjectOrStage;
    }
    if prev_wt != curr_wt {
        return TargetChangeKind::WorktreeOnly;
    }
    TargetChangeKind::None
}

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
    pub const fn rim_tone(self) -> RimTone {
        match self {
            Self::Done => RimTone::Done,
            Self::Warn => RimTone::Warn,
            Self::Failed => RimTone::Failed,
        }
    }

    #[must_use]
    pub const fn data_tone(self) -> &'static str {
        self.rim_tone().as_data_tone()
    }

    #[must_use]
    pub const fn aria_role(self) -> &'static str {
        match self {
            Self::Failed => "alert",
            Self::Done | Self::Warn => "status",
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
}

impl GitTriggerTone {
    #[must_use]
    pub const fn rim_tone(self) -> RimTone {
        match self {
            Self::Info => RimTone::Info,
            Self::Done => RimTone::Done,
            Self::Warn => RimTone::Warn,
            Self::Failed => RimTone::Failed,
        }
    }

    #[must_use]
    pub const fn data_tone(self) -> &'static str {
        self.rim_tone().as_data_tone()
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
pub fn branch_display_label(repo: &GitRepoSnapshot, mobile: bool) -> String {
    match &repo.head {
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
    }
}

#[must_use]
pub fn dirty_summary_label(repo: &GitRepoSnapshot) -> String {
    if !repo.conflicts.is_empty() {
        let count = repo.conflicts.len();
        return if count == 1 {
            String::from("1 conflict")
        } else {
            format!("{count} conflicts")
        };
    }
    let total = repo.total_changed_files();
    if total == 0 {
        return String::from("Clean");
    }
    if matches!(repo.head, GitHeadState::Unborn { .. }) {
        if repo.staged.is_empty() && repo.unstaged.is_empty() {
            return format!("{total} untracked");
        }
        if repo.unstaged.is_empty() && repo.untracked.is_empty() {
            return format!("{} staged", repo.staged.len());
        }
    }
    format!("{total} changed")
}

#[must_use]
pub fn trigger_tone(
    repo: &GitRepoSnapshot,
    sync_in_flight: Option<GitSyncAction>,
) -> GitTriggerTone {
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
pub const fn group_row_tone(group: GitFileGroupWire) -> RimTone {
    match group {
        GitFileGroupWire::Conflict => RimTone::Failed,
        GitFileGroupWire::Staged => RimTone::Done,
        GitFileGroupWire::Unstaged => RimTone::Info,
        GitFileGroupWire::Untracked | GitFileGroupWire::Unknown => RimTone::Neutral,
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
pub fn last_sync_label(action: GitSyncAction, synced_at_ms: i64, now_ms: i64) -> String {
    let verb = match action {
        GitSyncAction::Fetch => "Fetched",
        GitSyncAction::Pull => "Pulled",
        GitSyncAction::Push => "Pushed",
    };
    let elapsed_ms = now_ms.saturating_sub(synced_at_ms).max(0);
    if elapsed_ms < MS_PER_MINUTE {
        format!("{verb} just now")
    } else if elapsed_ms < MS_PER_HOUR {
        let minutes = elapsed_ms / MS_PER_MINUTE;
        format!("{verb} {minutes}m ago")
    } else if elapsed_ms < MS_PER_DAY {
        let hours = elapsed_ms / MS_PER_HOUR;
        format!("{verb} {hours}h ago")
    } else {
        let days = elapsed_ms / MS_PER_DAY;
        format!("{verb} {days}d ago")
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
    status_loading: bool,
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
        let reason = if status_loading {
            "Loading Git status"
        } else {
            "Git status unavailable"
        };
        return SyncControlsState::all_disabled(reason);
    };
    let Some(repo) = status.as_repo() else {
        let reason = if status.is_multi_repo() {
            "Select a repository first"
        } else {
            "Directory is not a Git repository"
        };
        return SyncControlsState::all_disabled(reason);
    };
    if !repo.has_remote {
        return SyncControlsState::all_disabled("No Git remote is configured");
    }

    let has_conflicts = !repo.conflicts.is_empty();

    let pull = match &repo.head {
        GitHeadState::Detached { .. } => {
            SyncActionAvailability::disabled("Cannot pull on a detached HEAD")
        }
        _ if has_conflicts => {
            SyncActionAvailability::disabled("Resolve merge conflicts before pulling")
        }
        GitHeadState::Branch {
            upstream: Some(_), ..
        } => SyncActionAvailability::enabled(),
        GitHeadState::Branch { upstream: None, .. }
        | GitHeadState::Unborn { .. }
        | GitHeadState::Unknown => {
            SyncActionAvailability::disabled("No upstream branch configured")
        }
    };

    let push = match &repo.head {
        GitHeadState::Detached { .. } => {
            SyncActionAvailability::disabled("Cannot push from a detached HEAD")
        }
        GitHeadState::Unborn { .. } => {
            SyncActionAvailability::disabled("Create an initial commit before pushing")
        }
        _ if has_conflicts => {
            SyncActionAvailability::disabled("Resolve merge conflicts before pushing")
        }
        GitHeadState::Branch { name, .. } if !name.is_empty() => SyncActionAvailability::enabled(),
        GitHeadState::Branch { .. } | GitHeadState::Unknown => {
            SyncActionAvailability::disabled("Cannot push without an active branch")
        }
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

#[must_use]
pub const fn agent_activity_needs_status_refresh(
    turn_finished: bool,
    ledger_changed_while_idle: bool,
    drawer_open: bool,
) -> bool {
    turn_finished || (ledger_changed_while_idle && drawer_open)
}
