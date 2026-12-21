// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitChangedFileDto, GitFileChangeKindWire, GitFileGroupWire, GitHeadState, GitRepoSnapshot,
    GitRepoStatus, GitStatusResponse, GitSyncAction,
};

use super::model::{
    GitFileKey, GitTriggerTone, branch_display_label, change_kind_code, compute_sync_controls,
    dirty_summary_label, drawer_heading_label, filter_files, format_changed_files_summary,
    group_label, last_sync_label, should_highlight_conflict_marker, should_show_file_filter,
    split_dir_and_name, status_find_file, sync_action_label, trigger_tone,
};
use crate::api::{project_git_diff_url, project_git_sync_url};

fn sample_file(
    path: &str,
    group: GitFileGroupWire,
    kind: GitFileChangeKindWire,
) -> GitChangedFileDto {
    GitChangedFileDto {
        path: path.to_owned(),
        old_path: None,
        group,
        kind,
        additions: Some(4),
        deletions: Some(1),
        binary: false,
    }
}

fn clean_git_status() -> GitStatusResponse {
    GitStatusResponse {
        repo_path_display: String::from("/home/user/repo"),
        is_primary_worktree: true,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Branch {
                name: String::from("main"),
                upstream: Some(String::from("origin/main")),
                ahead: 0,
                behind: 0,
            },
            has_remote: true,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            total_additions: 0,
            total_deletions: 0,
        }),
    }
}

#[test]
fn formats_branch_and_dirty_summaries_for_normal_detached_unborn_and_non_git() {
    let mut status = clean_git_status();
    assert_eq!(branch_display_label(&status, false), "main");
    assert_eq!(dirty_summary_label(&status).as_deref(), Some("Clean"));
    assert_eq!(trigger_tone(&status, None), GitTriggerTone::Done);

    if let GitRepoStatus::Repo(repo) = &mut status.repo {
        repo.staged.push(sample_file(
            "crates/server/src/session_git.rs",
            GitFileGroupWire::Staged,
            GitFileChangeKindWire::Added,
        ));
        repo.unstaged.push(sample_file(
            "crates/web/src/lib.rs",
            GitFileGroupWire::Unstaged,
            GitFileChangeKindWire::Modified,
        ));
    }
    assert_eq!(dirty_summary_label(&status).as_deref(), Some("2 changed"));
    assert_eq!(trigger_tone(&status, None), GitTriggerTone::Info);

    if let GitRepoStatus::Repo(repo) = &mut status.repo {
        repo.conflicts.push(sample_file(
            "Cargo.toml",
            GitFileGroupWire::Conflict,
            GitFileChangeKindWire::Conflict,
        ));
    }
    assert_eq!(dirty_summary_label(&status).as_deref(), Some("1 conflict"));
    assert_eq!(trigger_tone(&status, None), GitTriggerTone::Failed);

    let detached = GitStatusResponse {
        repo_path_display: String::from("/home/user/repo"),
        is_primary_worktree: false,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Detached {
                short_sha: String::from("7a9c12e"),
            },
            has_remote: true,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            total_additions: 0,
            total_deletions: 0,
        }),
    };
    assert_eq!(branch_display_label(&detached, false), "detached @ 7a9c12e");
    assert_eq!(branch_display_label(&detached, true), "7a9c12e");
    assert_eq!(trigger_tone(&detached, None), GitTriggerTone::Warn);

    let unborn = GitStatusResponse {
        repo_path_display: String::from("/home/user/new-repo"),
        is_primary_worktree: false,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Unborn {
                branch: Some(String::from("main")),
            },
            has_remote: false,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: vec![
                sample_file(
                    "README.md",
                    GitFileGroupWire::Untracked,
                    GitFileChangeKindWire::Untracked,
                ),
                sample_file(
                    "src/main.rs",
                    GitFileGroupWire::Untracked,
                    GitFileChangeKindWire::Untracked,
                ),
            ],
            total_additions: 0,
            total_deletions: 0,
        }),
    };
    assert_eq!(branch_display_label(&unborn, false), "main");
    assert_eq!(dirty_summary_label(&unborn).as_deref(), Some("2 untracked"));

    let non_git = GitStatusResponse::not_a_git_repo(String::from("/tmp/plain"), false);
    assert_eq!(branch_display_label(&non_git, false), "Not a Git repo");
    assert_eq!(branch_display_label(&non_git, true), "No Git");
    assert_eq!(drawer_heading_label(&non_git), "Not a Git repository");
    assert_eq!(dirty_summary_label(&non_git), None);
    assert_eq!(trigger_tone(&non_git, None), GitTriggerTone::Neutral);

    assert_eq!(group_label(GitFileGroupWire::Conflict), "Merge conflicts");
    assert_eq!(format_changed_files_summary(1), "1 changed file");
    assert_eq!(format_changed_files_summary(3), "3 changed files");
    assert_eq!(last_sync_label(GitSyncAction::Fetch), "Fetched just now");
    assert_eq!(last_sync_label(GitSyncAction::Pull), "Pulled just now");
    assert_eq!(last_sync_label(GitSyncAction::Push), "Pushed just now");
}

#[test]
fn filters_and_locates_files_across_groups_and_renames() {
    let mut renamed = sample_file(
        "crates/web/src/git_panel/drawer.rs",
        GitFileGroupWire::Staged,
        GitFileChangeKindWire::Renamed,
    );
    renamed.old_path = Some(String::from("crates/web/src/old_git.rs"));

    let untracked = sample_file(
        "README.md",
        GitFileGroupWire::Untracked,
        GitFileChangeKindWire::Untracked,
    );

    let files = vec![renamed.clone(), untracked.clone()];
    assert_eq!(filter_files(&files, "").len(), 2);
    assert_eq!(filter_files(&files, "DRAWER").len(), 1);
    assert_eq!(filter_files(&files, "old_git").len(), 1);
    assert!(filter_files(&files, "nonexistent").is_empty());

    assert!(!should_show_file_filter(0));
    assert!(!should_show_file_filter(3));
    assert!(should_show_file_filter(4));

    assert_eq!(
        split_dir_and_name("crates/web/src/git_panel/drawer.rs"),
        (Some("crates/web/src/git_panel"), "drawer.rs")
    );
    assert_eq!(split_dir_and_name("README.md"), (None, "README.md"));
    assert_eq!(change_kind_code(GitFileChangeKindWire::Modified), "M");
    assert_eq!(change_kind_code(GitFileChangeKindWire::Untracked), "?");
    assert_eq!(change_kind_code(GitFileChangeKindWire::Conflict), "U");

    let mut status = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut status.repo {
        repo.staged.push(renamed);
        repo.untracked.push(untracked);
    }
    assert!(
        status_find_file(
            &status,
            &GitFileKey {
                group: GitFileGroupWire::Staged,
                path: String::from("crates/web/src/git_panel/drawer.rs"),
                old_path: Some(String::from("crates/web/src/old_git.rs")),
            }
        )
        .is_some()
    );
    assert!(
        status_find_file(
            &status,
            &GitFileKey {
                group: GitFileGroupWire::Unstaged,
                path: String::from("crates/web/src/git_panel/drawer.rs"),
                old_path: None,
            }
        )
        .is_none()
    );

    assert_eq!(
        project_git_diff_url(
            "proj-1",
            Some("wt-1"),
            "new.rs",
            Some("old.rs"),
            GitFileGroupWire::Staged
        ),
        "/api/projects/proj-1/git/diff?path=new.rs&group=staged&worktree_id=wt-1&old_path=old.rs"
    );
    assert_eq!(
        project_git_sync_url("proj-1", GitSyncAction::Pull),
        "/api/projects/proj-1/git/pull"
    );
}

#[test]
fn sync_button_enablement_enforces_in_flight_upstream_and_remote_rules() {
    let normal = clean_git_status();
    let ready = compute_sync_controls(Some(&normal), None);
    assert!(ready.fetch.enabled);
    assert!(ready.pull.enabled);
    assert!(ready.push.enabled);

    let syncing = compute_sync_controls(Some(&normal), Some(GitSyncAction::Fetch));
    assert!(!syncing.fetch.enabled);
    assert!(!syncing.pull.enabled);
    assert!(!syncing.push.enabled);
    assert_eq!(sync_action_label(GitSyncAction::Fetch, true), "Fetching…");
    assert_eq!(sync_action_label(GitSyncAction::Pull, true), "Pulling…");
    assert_eq!(sync_action_label(GitSyncAction::Push, true), "Pushing…");

    let no_upstream = GitStatusResponse {
        repo_path_display: String::from("/home/user/repo"),
        is_primary_worktree: false,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Branch {
                name: String::from("feature/local"),
                upstream: None,
                ahead: 0,
                behind: 0,
            },
            has_remote: true,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            total_additions: 0,
            total_deletions: 0,
        }),
    };
    let no_upstream_state = compute_sync_controls(Some(&no_upstream), None);
    assert!(no_upstream_state.fetch.enabled);
    assert!(!no_upstream_state.pull.enabled);
    assert_eq!(
        no_upstream_state.pull.disabled_reason,
        Some("No upstream branch configured")
    );
    assert!(!no_upstream_state.push.enabled);
    assert_eq!(
        no_upstream_state.push.disabled_reason,
        Some("No upstream branch configured")
    );

    let mut no_remote = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut no_remote.repo {
        repo.has_remote = false;
        repo.head = GitHeadState::Branch {
            name: String::from("main"),
            upstream: None,
            ahead: 0,
            behind: 0,
        };
    }
    let no_remote_state = compute_sync_controls(Some(&no_remote), None);
    assert!(!no_remote_state.fetch.enabled);
    assert!(!no_remote_state.pull.enabled);
    assert!(!no_remote_state.push.enabled);
}

#[test]
fn sync_button_enablement_enforces_detached_unborn_conflict_and_non_git_rules() {
    let mut detached = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut detached.repo {
        repo.head = GitHeadState::Detached {
            short_sha: String::from("7a9c12e"),
        };
    }
    let detached_state = compute_sync_controls(Some(&detached), None);
    assert!(detached_state.fetch.enabled);
    assert!(!detached_state.pull.enabled);
    assert!(!detached_state.push.enabled);

    let mut unborn = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut unborn.repo {
        repo.head = GitHeadState::Unborn {
            branch: Some(String::from("main")),
        };
    }
    let unborn_state = compute_sync_controls(Some(&unborn), None);
    assert!(unborn_state.fetch.enabled);
    assert!(!unborn_state.pull.enabled);
    assert_eq!(
        unborn_state.pull.disabled_reason,
        Some("No upstream branch configured")
    );
    assert!(!unborn_state.push.enabled);

    let mut conflicted = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut conflicted.repo {
        repo.conflicts.push(sample_file(
            "src/main.rs",
            GitFileGroupWire::Conflict,
            GitFileChangeKindWire::Conflict,
        ));
    }
    let conflicted_state = compute_sync_controls(Some(&conflicted), None);
    assert!(conflicted_state.fetch.enabled);
    assert!(!conflicted_state.pull.enabled);
    assert!(!conflicted_state.push.enabled);

    let non_git = GitStatusResponse::not_a_git_repo(String::from("/tmp/plain"), false);
    let non_git_state = compute_sync_controls(Some(&non_git), None);
    assert!(!non_git_state.fetch.enabled);
    assert!(!non_git_state.pull.enabled);
    assert!(!non_git_state.push.enabled);
}

#[test]
fn conflict_marker_highlighting_applies_only_to_conflict_group() {
    assert!(should_highlight_conflict_marker(
        GitFileGroupWire::Conflict,
        "<<<<<<< HEAD"
    ));
    assert!(should_highlight_conflict_marker(
        GitFileGroupWire::Conflict,
        "======="
    ));
    assert!(should_highlight_conflict_marker(
        GitFileGroupWire::Conflict,
        ">>>>>>> origin/main"
    ));
    assert!(!should_highlight_conflict_marker(
        GitFileGroupWire::Conflict,
        "let x = 1;"
    ));
    assert!(!should_highlight_conflict_marker(
        GitFileGroupWire::Unstaged,
        "======="
    ));
    assert!(!should_highlight_conflict_marker(
        GitFileGroupWire::Staged,
        "<<<<<<< HEAD"
    ));
    assert!(!should_highlight_conflict_marker(
        GitFileGroupWire::Untracked,
        ">>>>>>> branch"
    ));
}
