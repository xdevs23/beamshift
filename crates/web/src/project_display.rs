// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ProjectRecord, ProjectSourceKindWire, ProjectWorktreeRecord, RunningVmSummary, TabSummary,
    VmCatalogResponse,
};
use leptos::prelude::*;

use crate::icons::IconGitBranch;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectSubtitle {
    RemoteSlug(String),
    ManagedGit,
    LocalPath(String),
}

impl ProjectSubtitle {
    pub fn as_str(&self) -> &str {
        match self {
            Self::RemoteSlug(value) | Self::LocalPath(value) => value,
            Self::ManagedGit => "Managed Git",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchPillStyle {
    TabActive,
    TabInactive,
    SessionRow,
}

pub const fn is_managed_git(project: &ProjectRecord) -> bool {
    matches!(project.source_kind, ProjectSourceKindWire::ManagedGit)
}

pub const fn supports_managed_worktrees(project: &ProjectRecord) -> bool {
    project.git_backed || is_managed_git(project)
}

pub fn is_non_shell_entrypoint(id: &str) -> bool {
    id != "shell"
}

pub fn host_shell_label(catalog: Option<&VmCatalogResponse>) -> String {
    catalog
        .and_then(|info| info.host_shell.as_deref())
        .filter(|shell| !shell.is_empty())
        .map_or_else(|| String::from("host shell"), str::to_owned)
}

pub fn remote_repo_slug(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let raw_path = if let Some((_, after_scheme)) = without_git.split_once("://") {
        after_scheme.split_once('/')?.1
    } else if let Some((_, after_colon)) = without_git.split_once(':') {
        after_colon
    } else {
        return None;
    };
    let cleaned = raw_path.trim_matches('/');
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

pub fn derive_repo_name(remote_url: &str) -> String {
    let trimmed = remote_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let segment = without_git.rsplit(['/', ':']).next().unwrap_or(without_git);
    segment
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        .collect()
}

pub fn looks_like_git_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    for prefix in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return !rest.is_empty() && rest.contains('/');
        }
    }
    if let Some((user_host, path)) = trimmed.split_once(':')
        && let Some((user, host)) = user_host.split_once('@')
    {
        return !user.is_empty() && !host.is_empty() && !path.trim_matches('/').is_empty();
    }
    false
}

pub fn project_subtitle(project: &ProjectRecord) -> ProjectSubtitle {
    if is_managed_git(project) {
        project
            .remote_url
            .as_deref()
            .and_then(remote_repo_slug)
            .map_or(ProjectSubtitle::ManagedGit, ProjectSubtitle::RemoteSlug)
    } else {
        ProjectSubtitle::LocalPath(project.root_path.clone())
    }
}

pub fn project_hover_title(project: &ProjectRecord) -> String {
    if is_managed_git(project) {
        project
            .remote_url
            .as_deref()
            .map(str::trim)
            .filter(|remote| !remote.is_empty())
            .map_or_else(|| String::from("Managed Git repository"), str::to_owned)
    } else {
        project.root_path.clone()
    }
}

pub fn worktree_branch_label(worktree: &ProjectWorktreeRecord) -> &str {
    worktree
        .current_branch
        .as_deref()
        .filter(|branch| !branch.is_empty())
        .or_else(|| {
            worktree
                .branch
                .as_deref()
                .filter(|branch| !branch.is_empty())
        })
        .unwrap_or(&worktree.name)
}

pub fn find_worktree_for_path<'a>(
    worktrees: &'a [ProjectWorktreeRecord],
    path: &str,
) -> Option<&'a ProjectWorktreeRecord> {
    let needle = path.trim().trim_end_matches('/');
    if needle.is_empty() {
        return None;
    }
    worktrees
        .iter()
        .find(|worktree| worktree.path.trim().trim_end_matches('/') == needle)
}

pub fn find_tab_worktree<'a>(
    tab: &TabSummary,
    running_vms: &[RunningVmSummary],
    worktrees: &'a [ProjectWorktreeRecord],
) -> Option<&'a ProjectWorktreeRecord> {
    if worktrees.is_empty() {
        return None;
    }
    let workdir = tab.workdir.as_deref().or_else(|| {
        tab.vm_id.as_deref().and_then(|vm_id| {
            running_vms
                .iter()
                .find(|vm| vm.id == vm_id)
                .and_then(|vm| vm.project_path.as_deref())
        })
    })?;
    find_worktree_for_path(worktrees, workdir)
}

pub fn find_tab_worktree_branch(
    tab: &TabSummary,
    running_vms: &[RunningVmSummary],
    worktrees: &[ProjectWorktreeRecord],
) -> Option<String> {
    find_tab_worktree(tab, running_vms, worktrees)
        .map(worktree_branch_label)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
}

pub fn default_project_worktree(
    worktrees: &[ProjectWorktreeRecord],
) -> Option<&ProjectWorktreeRecord> {
    worktrees
        .iter()
        .filter(|worktree| worktree.exists && worktree.task_id.is_none())
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| left.is_primary.cmp(&right.is_primary))
                .then_with(|| right.id.cmp(&left.id))
        })
}

pub fn format_worktree_count(count: usize) -> String {
    if count == 1 {
        String::from("1 worktree")
    } else {
        format!("{count} worktrees")
    }
}

#[component]
pub fn ProjectSubtitleRow(
    subtitle: ProjectSubtitle,
    #[prop(optional)] worktree_count: Option<Signal<Option<usize>>>,
) -> impl IntoView {
    match subtitle {
        ProjectSubtitle::RemoteSlug(slug) => view! {
            <ManagedSubtitleRow text=slug mono=true worktree_count=worktree_count />
        }
        .into_any(),
        ProjectSubtitle::ManagedGit => view! {
            <ManagedSubtitleRow
                text=String::from("Managed Git")
                mono=false
                worktree_count=worktree_count
            />
        }
        .into_any(),
        ProjectSubtitle::LocalPath(path) => view! {
            <span class="font-mono text-[11px] leading-[15px] text-text-muted truncate">
                {path}
            </span>
        }
        .into_any(),
    }
}

#[component]
fn ManagedSubtitleRow(
    text: String,
    mono: bool,
    worktree_count: Option<Signal<Option<usize>>>,
) -> impl IntoView {
    let text_cls = if mono {
        "font-mono truncate"
    } else {
        "truncate"
    };
    view! {
        <span class="flex items-center gap-[5px] min-w-0 text-[11px] leading-[15px] text-text-muted">
            <IconGitBranch class="!w-3 !h-3 flex-none text-text-faint" />
            <span class=text_cls>{text}</span>
            {worktree_count.map(|count_signal| {
                move || {
                    count_signal.get().filter(|&count| count > 0).map(|count| {
                        view! {
                            <>
                                <span class="text-text-faint flex-none" aria-hidden="true">"·"</span>
                                <span class="flex-none text-text-faint tabular-nums whitespace-nowrap">
                                    {format_worktree_count(count)}
                                </span>
                            </>
                        }
                    })
                }
            })}
        </span>
    }
}

#[component]
pub fn BranchPill(branch: String, style: BranchPillStyle) -> impl IntoView {
    let extra = match style {
        BranchPillStyle::TabActive => {
            "max-w-[124px] max-md:max-w-[92px] h-5 px-1.5 bg-well shadow-[inset_0_0_0_1px_var(--border)] text-text"
        }
        BranchPillStyle::TabInactive => {
            "max-w-[124px] max-md:max-w-[92px] h-5 px-1.5 bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-text-muted"
        }
        BranchPillStyle::SessionRow => "max-w-[132px] h-[18px] px-[5px] bg-hover text-text-muted",
    };
    let cls = format!(
        "inline-flex items-center gap-[3px] rounded-[5px] font-mono text-[11px] min-w-0 {extra}"
    );
    view! {
        <span class=cls>
            <IconGitBranch class="!w-3 !h-3 flex-none" />
            <span class="truncate">{branch}</span>
        </span>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ProjectWorktreeRecord;

    use super::default_project_worktree;

    fn sample_worktree(
        id: &str,
        branch: &str,
        is_primary: bool,
        exists: bool,
        updated_at: i64,
    ) -> ProjectWorktreeRecord {
        ProjectWorktreeRecord {
            id: id.to_owned(),
            project_id: String::from("proj-1"),
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            current_branch: Some(branch.to_owned()),
            dirty: false,
            exists,
            path: format!("/srv/wt/{id}"),
            is_primary,
            task_id: None,
            moved_aside_path: None,
            created_at: 1,
            updated_at,
        }
    }

    #[test]
    fn default_project_worktree_skips_missing_and_prefers_recent_then_primary() {
        let missing_newer = sample_worktree("wt-missing", "feat/gone", false, false, 500);
        let primary = sample_worktree("wt-primary", "main", true, true, 100);
        let feature_same_age = sample_worktree("wt-feat", "feat/same", false, true, 100);
        let feature_newer = sample_worktree("wt-newer", "feat/newer", false, true, 200);

        assert_eq!(default_project_worktree(&[missing_newer.clone()]), None);
        assert_eq!(
            default_project_worktree(&[missing_newer.clone(), feature_same_age, primary.clone()])
                .map(|wt| wt.id.as_str()),
            Some("wt-primary")
        );
        let mut task_wt = sample_worktree("wt-task", "task/10-demo", false, true, 999);
        task_wt.task_id = Some(10);
        assert_eq!(
            default_project_worktree(&[missing_newer, primary, feature_newer, task_wt])
                .map(|wt| wt.id.as_str()),
            Some("wt-newer")
        );
    }
}
