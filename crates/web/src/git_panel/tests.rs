// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitChangedFileDto, GitDiffHunkDto, GitDiffLineDto, GitDiffLineKindWire, GitFileChangeKindWire,
    GitFileDiffResponse, GitFileGroupWire, GitHeadState, GitRepoSnapshot, GitRepoStatus,
    GitStatusResponse, GitSyncAction, WorkspaceGitRepoDto, WorkspaceVcsTopologyWire,
};

use super::model::{
    DiffPayloadUpdate, DiffResponseUpdate, GitBannerTone, GitFileKey, GitTriggerTone,
    GitTriggerVisibility, TargetChangeKind, agent_activity_needs_status_refresh,
    branch_display_label, can_open_git_drawer, change_kind_code, classify_target_change,
    compute_sync_controls, dirty_summary_label, filter_files, filter_repos,
    format_changed_files_summary, format_repo_count_label, group_label, group_row_tone,
    is_invalid_git_repo_error, is_multi_repo_partial_clean, last_sync_label, replace_if_changed,
    resolve_diff_response, should_highlight_conflict_marker, should_show_file_filter,
    split_dir_and_name, status_find_file, sync_action_label, topology_badge_label,
    trigger_branch_label, trigger_status_tone, trigger_summary_label, trigger_tone,
    trigger_visibility,
};
use crate::api::{
    ClientApiError, project_git_diff_url, project_git_status_url, project_git_sync_url,
};
use crate::styles::RimTone;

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

fn clean_repo_snapshot() -> GitRepoSnapshot {
    GitRepoSnapshot {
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
    }
}

fn clean_git_status() -> GitStatusResponse {
    GitStatusResponse {
        is_primary_worktree: true,
        repo: GitRepoStatus::Repo(clean_repo_snapshot()),
        topology: WorkspaceVcsTopologyWire::SingleGit,
        selected_repo: None,
        repos: Vec::new(),
        repos_truncated: false,
    }
}

#[test]
fn formats_branch_and_dirty_summaries_for_normal_detached_unborn_and_non_git() {
    let mut repo = clean_repo_snapshot();
    assert_eq!(branch_display_label(&repo, false), "main");
    assert_eq!(dirty_summary_label(&repo), "Clean");
    assert_eq!(trigger_tone(&repo, None), GitTriggerTone::Done);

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
    assert_eq!(dirty_summary_label(&repo), "2 changed");
    assert_eq!(trigger_tone(&repo, None), GitTriggerTone::Info);

    repo.conflicts.push(sample_file(
        "Cargo.toml",
        GitFileGroupWire::Conflict,
        GitFileChangeKindWire::Conflict,
    ));
    assert_eq!(dirty_summary_label(&repo), "1 conflict");
    assert_eq!(trigger_tone(&repo, None), GitTriggerTone::Failed);

    let detached = GitRepoSnapshot {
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
    };
    assert_eq!(branch_display_label(&detached, false), "detached @ 7a9c12e");
    assert_eq!(branch_display_label(&detached, true), "7a9c12e");
    assert_eq!(trigger_tone(&detached, None), GitTriggerTone::Warn);

    let unborn = GitRepoSnapshot {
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
    };
    assert_eq!(branch_display_label(&unborn, false), "main");
    assert_eq!(dirty_summary_label(&unborn), "2 untracked");

    let non_git = GitStatusResponse::not_a_git_repo(false);
    assert!(!non_git.is_git_repo());
    assert!(non_git.as_repo().is_none());

    assert_eq!(group_label(GitFileGroupWire::Conflict), "Merge conflicts");
    assert_eq!(group_row_tone(GitFileGroupWire::Conflict), RimTone::Failed);
    assert_eq!(group_row_tone(GitFileGroupWire::Staged), RimTone::Done);
    assert_eq!(group_row_tone(GitFileGroupWire::Unstaged), RimTone::Info);
    assert_eq!(
        group_row_tone(GitFileGroupWire::Untracked),
        RimTone::Neutral
    );
    assert_eq!(format_changed_files_summary(1), "1 changed file");
    assert_eq!(format_changed_files_summary(3), "3 changed files");
    assert_eq!(
        last_sync_label(GitSyncAction::Fetch, 10_000, 10_000),
        "Fetched just now"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Pull, 10_000, 10_000),
        "Pulled just now"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Push, 10_000, 10_000),
        "Pushed just now"
    );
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
            None,
            "new.rs",
            Some("old.rs"),
            GitFileGroupWire::Staged
        ),
        "/api/projects/proj-1/git/diff?path=new.rs&group=staged&worktree_id=wt-1&old_path=old.rs"
    );
    assert_eq!(
        project_git_diff_url(
            "proj-1",
            None,
            Some("frameworks/base"),
            "core/Main.java",
            None,
            GitFileGroupWire::Unstaged
        ),
        "/api/projects/proj-1/git/diff?path=core%2FMain.java&group=unstaged&repo=frameworks%2Fbase"
    );
    assert_eq!(
        project_git_status_url("proj-1", None, Some("frameworks/base")),
        "/api/projects/proj-1/git/status?repo=frameworks%2Fbase"
    );
    assert_eq!(
        project_git_sync_url("proj-1", GitSyncAction::Pull),
        "/api/projects/proj-1/git/pull"
    );
}

#[test]
fn multi_repo_visibility_filtering_and_labels_support_repo_manifest_workspaces() {
    let repos = vec![
        WorkspaceGitRepoDto {
            rel_path: String::from("frameworks/base"),
            name: Some(String::from("platform/frameworks/base")),
            revision: Some(String::from("main")),
        },
        WorkspaceGitRepoDto {
            rel_path: String::from("packages/apps/Settings"),
            name: Some(String::from("platform/packages/apps/Settings")),
            revision: Some(String::from("main")),
        },
    ];
    let unselected = GitStatusResponse {
        is_primary_worktree: false,
        repo: GitRepoStatus::NotGitRepo,
        topology: WorkspaceVcsTopologyWire::RepoManifest,
        selected_repo: None,
        repos: repos.clone(),
        repos_truncated: false,
    };
    assert!(unselected.has_git_workspace());
    assert!(unselected.is_multi_repo());
    assert_eq!(
        trigger_visibility(Some(&unselected), None),
        GitTriggerVisibility::Repo
    );
    assert!(can_open_git_drawer(Some(&unselected), None));
    assert_eq!(
        topology_badge_label(WorkspaceVcsTopologyWire::RepoManifest),
        ".repo manifest"
    );
    assert_eq!(format_repo_count_label(1, false), "1 repository");
    assert_eq!(format_repo_count_label(256, true), "256+ repositories");

    let unselected_sync = compute_sync_controls(Some(&unselected), false, None);
    assert!(!unselected_sync.fetch.enabled);
    assert_eq!(
        unselected_sync.fetch.disabled_reason,
        Some("Select a repository first")
    );

    let selected_clean_multi = GitStatusResponse {
        is_primary_worktree: false,
        repo: GitRepoStatus::Repo(clean_repo_snapshot()),
        topology: WorkspaceVcsTopologyWire::RepoManifest,
        selected_repo: Some(String::from("frameworks/base")),
        repos: repos.clone(),
        repos_truncated: false,
    };
    assert!(is_multi_repo_partial_clean(&selected_clean_multi));
    assert_eq!(
        trigger_branch_label(&selected_clean_multi, false),
        "frameworks/base · main"
    );
    assert_eq!(trigger_branch_label(&selected_clean_multi, true), "base");
    assert_eq!(
        trigger_summary_label(&selected_clean_multi),
        "2 repositories"
    );
    assert_eq!(
        trigger_status_tone(&selected_clean_multi, None),
        GitTriggerTone::Info
    );

    let invalid_err = ClientApiError::Server {
        status: 400,
        code: Some(String::from("invalid_git_repo")),
        message: String::from("Requested repository is not part of this workspace."),
        details: None,
    };
    assert!(is_invalid_git_repo_error(&invalid_err, true));
    assert!(!is_invalid_git_repo_error(&invalid_err, false));

    let (filtered, total) = filter_repos(&repos, "settings");
    assert_eq!(total, 1);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].rel_path, "packages/apps/Settings");
}

#[test]
fn sync_button_enablement_enforces_in_flight_upstream_and_remote_rules() {
    let normal = clean_git_status();
    let ready = compute_sync_controls(Some(&normal), false, None);
    assert!(ready.fetch.enabled);
    assert!(ready.pull.enabled);
    assert!(ready.push.enabled);

    let syncing = compute_sync_controls(Some(&normal), false, Some(GitSyncAction::Fetch));
    assert!(!syncing.fetch.enabled);
    assert!(!syncing.pull.enabled);
    assert!(!syncing.push.enabled);
    assert_eq!(sync_action_label(GitSyncAction::Fetch, true), "Fetching…");
    assert_eq!(sync_action_label(GitSyncAction::Pull, true), "Pulling…");
    assert_eq!(sync_action_label(GitSyncAction::Push, true), "Pushing…");

    let loading_state = compute_sync_controls(None, true, None);
    assert!(!loading_state.fetch.enabled);
    assert_eq!(
        loading_state.fetch.disabled_reason,
        Some("Loading Git status")
    );

    let unavailable_state = compute_sync_controls(None, false, None);
    assert!(!unavailable_state.fetch.enabled);
    assert_eq!(
        unavailable_state.fetch.disabled_reason,
        Some("Git status unavailable")
    );

    let no_upstream = GitStatusResponse {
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
        topology: WorkspaceVcsTopologyWire::SingleGit,
        selected_repo: None,
        repos: Vec::new(),
        repos_truncated: false,
    };
    let no_upstream_state = compute_sync_controls(Some(&no_upstream), false, None);
    assert!(no_upstream_state.fetch.enabled);
    assert!(!no_upstream_state.pull.enabled);
    assert_eq!(
        no_upstream_state.pull.disabled_reason,
        Some("No upstream branch configured")
    );
    assert!(no_upstream_state.push.enabled);
    assert_eq!(no_upstream_state.push.disabled_reason, None);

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
    let no_remote_state = compute_sync_controls(Some(&no_remote), false, None);
    assert!(!no_remote_state.fetch.enabled);
    assert!(!no_remote_state.pull.enabled);
    assert!(!no_remote_state.push.enabled);
}

#[test]
fn sync_button_enablement_enforces_detached_unborn_unknown_conflict_and_non_git_rules() {
    let mut detached = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut detached.repo {
        repo.head = GitHeadState::Detached {
            short_sha: String::from("7a9c12e"),
        };
    }
    let detached_state = compute_sync_controls(Some(&detached), false, None);
    assert!(detached_state.fetch.enabled);
    assert!(!detached_state.pull.enabled);
    assert!(!detached_state.push.enabled);

    let mut unborn = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut unborn.repo {
        repo.head = GitHeadState::Unborn {
            branch: Some(String::from("main")),
        };
    }
    let unborn_state = compute_sync_controls(Some(&unborn), false, None);
    assert!(unborn_state.fetch.enabled);
    assert!(!unborn_state.pull.enabled);
    assert_eq!(
        unborn_state.pull.disabled_reason,
        Some("No upstream branch configured")
    );
    assert!(!unborn_state.push.enabled);

    let mut unknown = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut unknown.repo {
        repo.head = GitHeadState::Unknown;
    }
    let unknown_state = compute_sync_controls(Some(&unknown), false, None);
    assert!(unknown_state.fetch.enabled);
    assert!(!unknown_state.pull.enabled);
    assert!(!unknown_state.push.enabled);

    let mut conflicted = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut conflicted.repo {
        repo.head = GitHeadState::Branch {
            name: String::from("feat/conflicted"),
            upstream: None,
            ahead: 0,
            behind: 0,
        };
        repo.conflicts.push(sample_file(
            "src/main.rs",
            GitFileGroupWire::Conflict,
            GitFileChangeKindWire::Conflict,
        ));
    }
    let conflicted_state = compute_sync_controls(Some(&conflicted), false, None);
    assert!(conflicted_state.fetch.enabled);
    assert!(!conflicted_state.pull.enabled);
    assert!(!conflicted_state.push.enabled);

    let non_git = GitStatusResponse::not_a_git_repo(false);
    let non_git_state = compute_sync_controls(Some(&non_git), false, None);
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

fn sample_diff(path: &str, line: &str) -> GitFileDiffResponse {
    GitFileDiffResponse {
        path: path.to_owned(),
        group: GitFileGroupWire::Unstaged,
        is_binary: false,
        truncated: false,
        additions: 1,
        deletions: 0,
        hunks: vec![GitDiffHunkDto {
            header: String::from("@@ -1,1 +1,2 @@"),
            lines: vec![GitDiffLineDto {
                kind: GitDiffLineKindWire::Addition,
                old_line: None,
                new_line: Some(2),
                content: line.to_owned(),
            }],
        }],
    }
}

#[test]
fn silent_diff_refresh_superseding_initial_load_clears_loading_state() {
    let mut diff_loading = true;
    let mut diff: Option<GitFileDiffResponse> = None;
    let mut diff_error: Option<String> = None;
    let stale_payload = sample_diff("src/lib.rs", "let old = 1;");
    let fresh_payload = sample_diff("src/lib.rs", "let fresh = 2;");

    assert_eq!(resolve_diff_response(2, 1, false, Ok(stale_payload)), None);

    let update = resolve_diff_response(2, 2, true, Ok(fresh_payload.clone()));
    assert_eq!(
        update,
        Some(DiffResponseUpdate {
            clear_loading: true,
            payload: DiffPayloadUpdate::Set(fresh_payload.clone()),
            next_error: None,
        })
    );
    if let Some(applied) = update {
        if applied.clear_loading {
            assert!(replace_if_changed(&mut diff_loading, false));
        }
        if let DiffPayloadUpdate::Set(loaded) = applied.payload {
            assert!(replace_if_changed(&mut diff, Some(loaded)));
        }
        assert!(!replace_if_changed(&mut diff_error, applied.next_error));
    }
    assert!(!diff_loading);
    assert_eq!(diff.as_ref(), Some(&fresh_payload));
    assert_eq!(diff_error, None);

    let mut error_loading = true;
    let failed_silent = resolve_diff_response(4, 4, true, Err(String::from("git diff timed out")));
    assert_eq!(
        failed_silent,
        Some(DiffResponseUpdate {
            clear_loading: true,
            payload: DiffPayloadUpdate::Keep,
            next_error: Some(String::from("git diff timed out")),
        })
    );
    if let Some(applied) = failed_silent
        && applied.clear_loading
    {
        assert!(replace_if_changed(&mut error_loading, false));
    }
    assert!(!error_loading);
}

#[test]
fn equality_guarded_updates_skip_unchanged_status_and_diff_payloads() {
    let mut status = Some(clean_git_status());
    assert!(!replace_if_changed(&mut status, Some(clean_git_status())));

    let mut modified_status = clean_git_status();
    if let GitRepoStatus::Repo(repo) = &mut modified_status.repo {
        repo.unstaged.push(sample_file(
            "src/lib.rs",
            GitFileGroupWire::Unstaged,
            GitFileChangeKindWire::Modified,
        ));
    }
    assert!(replace_if_changed(
        &mut status,
        Some(modified_status.clone())
    ));
    assert!(!replace_if_changed(&mut status, Some(modified_status)));

    let payload = sample_diff("src/lib.rs", "let unchanged = true;");
    let mut diff = Some(payload.clone());
    let mut diff_error: Option<String> = None;
    let mut diff_loading = false;

    let refresh = resolve_diff_response(3, 3, true, Ok(payload));
    assert!(refresh.is_some());
    if let Some(applied) = refresh {
        assert!(!replace_if_changed(
            &mut diff_loading,
            !applied.clear_loading
        ));
        if let DiffPayloadUpdate::Set(loaded) = applied.payload {
            assert!(!replace_if_changed(&mut diff, Some(loaded)));
        }
        assert!(!replace_if_changed(&mut diff_error, applied.next_error));
    }

    let changed_payload = sample_diff("src/lib.rs", "let updated = true;");
    assert!(replace_if_changed(&mut diff, Some(changed_payload)));
}

#[test]
fn dirty_summary_distinguishes_unborn_staged_mixed_and_untracked_files() {
    let staged_only = GitRepoSnapshot {
        head: GitHeadState::Unborn {
            branch: Some(String::from("main")),
        },
        has_remote: false,
        conflicts: Vec::new(),
        staged: vec![
            sample_file(
                "Cargo.toml",
                GitFileGroupWire::Staged,
                GitFileChangeKindWire::Added,
            ),
            sample_file(
                "src/main.rs",
                GitFileGroupWire::Staged,
                GitFileChangeKindWire::Added,
            ),
        ],
        unstaged: Vec::new(),
        untracked: Vec::new(),
        total_additions: 12,
        total_deletions: 0,
    };
    assert_eq!(dirty_summary_label(&staged_only), "2 staged");

    let mixed_unborn = GitRepoSnapshot {
        head: GitHeadState::Unborn {
            branch: Some(String::from("main")),
        },
        has_remote: false,
        conflicts: Vec::new(),
        staged: vec![sample_file(
            "Cargo.toml",
            GitFileGroupWire::Staged,
            GitFileChangeKindWire::Added,
        )],
        unstaged: Vec::new(),
        untracked: vec![sample_file(
            "README.md",
            GitFileGroupWire::Untracked,
            GitFileChangeKindWire::Untracked,
        )],
        total_additions: 4,
        total_deletions: 0,
    };
    assert_eq!(dirty_summary_label(&mixed_unborn), "2 changed");

    let untracked_only = GitRepoSnapshot {
        head: GitHeadState::Unborn {
            branch: Some(String::from("main")),
        },
        has_remote: false,
        conflicts: Vec::new(),
        staged: Vec::new(),
        unstaged: Vec::new(),
        untracked: vec![sample_file(
            "README.md",
            GitFileGroupWire::Untracked,
            GitFileChangeKindWire::Untracked,
        )],
        total_additions: 0,
        total_deletions: 0,
    };
    assert_eq!(dirty_summary_label(&untracked_only), "1 untracked");
}

#[test]
fn trigger_visibility_handles_non_git_initial_errors_and_worktree_switches() {
    assert_eq!(trigger_visibility(None, None), GitTriggerVisibility::Hidden);
    assert!(!can_open_git_drawer(None, None));

    let non_git = GitStatusResponse::not_a_git_repo(false);
    assert_eq!(
        trigger_visibility(Some(&non_git), None),
        GitTriggerVisibility::Hidden
    );
    assert!(!can_open_git_drawer(Some(&non_git), None));

    assert_eq!(
        trigger_visibility(None, Some("HTTP 502 Bad Gateway")),
        GitTriggerVisibility::Error
    );
    assert!(can_open_git_drawer(None, Some("HTTP 502 Bad Gateway")));

    let repo = clean_git_status();
    assert_eq!(
        trigger_visibility(Some(&repo), None),
        GitTriggerVisibility::Repo
    );
    assert!(can_open_git_drawer(Some(&repo), None));
    assert_eq!(
        trigger_visibility(Some(&repo), Some("refresh failed")),
        GitTriggerVisibility::Repo
    );
    assert!(can_open_git_drawer(Some(&repo), Some("refresh failed")));

    let p1 = Some("proj-1");
    let p2 = Some("proj-2");
    let wt1 = Some("wt-1");
    let wt2 = Some("wt-2");

    assert_eq!(
        classify_target_change(None, p1, wt1, true),
        TargetChangeKind::ProjectOrStage
    );
    assert_eq!(
        classify_target_change(Some((p1, wt1, true)), p1, wt1, true),
        TargetChangeKind::None
    );
    assert_eq!(
        classify_target_change(Some((p1, wt1, true)), p1, wt2, true),
        TargetChangeKind::WorktreeOnly
    );
    assert_eq!(
        classify_target_change(Some((p1, wt1, true)), p2, wt2, true),
        TargetChangeKind::ProjectOrStage
    );
    assert_eq!(
        classify_target_change(Some((p1, wt1, true)), p1, wt1, false),
        TargetChangeKind::ProjectOrStage
    );
    assert_eq!(
        classify_target_change(Some((p1, wt1, false)), p1, wt1, true),
        TargetChangeKind::ProjectOrStage
    );
}

#[test]
fn formats_relative_last_sync_elapsed_and_banner_aria_roles() {
    let base = 1_700_000_000_000_i64;
    assert_eq!(
        last_sync_label(GitSyncAction::Fetch, base, base - 5_000),
        "Fetched just now"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Fetch, base, base + 59_999),
        "Fetched just now"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Fetch, base, base + 60_000),
        "Fetched 1m ago"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Pull, base, base + 2 * 60_000),
        "Pulled 2m ago"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Push, base, base + 3 * 3_600_000),
        "Pushed 3h ago"
    );
    assert_eq!(
        last_sync_label(GitSyncAction::Fetch, base, base + 2 * 86_400_000),
        "Fetched 2d ago"
    );

    assert_eq!(GitBannerTone::Failed.aria_role(), "alert");
    assert_eq!(GitBannerTone::Warn.aria_role(), "status");
    assert_eq!(GitBannerTone::Done.aria_role(), "status");
}

#[test]
fn closed_drawer_refreshes_status_only_when_a_turn_finishes() {
    let drawer_open = true;
    let drawer_closed = false;
    assert!(agent_activity_needs_status_refresh(
        true,
        false,
        drawer_closed
    ));
    assert!(!agent_activity_needs_status_refresh(
        false,
        true,
        drawer_closed
    ));
    assert!(agent_activity_needs_status_refresh(
        false,
        true,
        drawer_open
    ));
    assert!(!agent_activity_needs_status_refresh(
        false,
        false,
        drawer_open
    ));
}
