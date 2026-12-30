// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

use beamshift_confined_fs::ConfinedPathError;

use super::super::diff::{DiffInspectError, inspect_workspace_diff, validate_base_ref};
use super::fixture::{TempDirGuard, run_isolated_git};

#[test]
fn base_ref_validation_accepts_git_revs_and_rejects_flag_or_control_injection()
-> Result<(), DiffInspectError> {
    for valid in [
        "HEAD",
        "HEAD~1",
        "HEAD~1..HEAD",
        "main...HEAD",
        "origin/main",
        "v1.2.3",
        "HEAD^2",
        "@{upstream}",
    ] {
        assert_eq!(validate_base_ref(valid)?, valid);
    }

    for invalid in [
        "",
        " ",
        "-u",
        "--output=/tmp/pwn",
        "--exec=sh",
        "HEAD --stat",
        "main\n--all",
        "main\rHEAD",
        "main\tHEAD",
        "main\0HEAD",
        "HEAD:secret.txt",
    ] {
        assert!(
            matches!(
                validate_base_ref(invalid),
                Err(DiffInspectError::InvalidBaseRef { .. })
            ),
            "expected base_ref {invalid:?} to be rejected"
        );
    }
    Ok(())
}

#[test]
fn agents_md_rejects_symlinks_and_fifos_and_bounds_regular_files() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-agents")?;
    let workspace = dir.path.join("workspace");
    fs::create_dir_all(&workspace)?;

    let outside_secret = dir.path.join("outside-secret.md");
    fs::write(&outside_secret, "OUTSIDE_SECRET_DO_NOT_READ")?;

    let agents_path = workspace.join("AGENTS.md");
    symlink(&outside_secret, &agents_path)?;
    assert_eq!(
        inspect_workspace_diff(&workspace, "", None)?.agents_md,
        None
    );

    fs::remove_file(&agents_path)?;
    let mkfifo_out = Command::new("mkfifo").arg(&agents_path).output()?;
    assert!(mkfifo_out.status.success());
    assert_eq!(
        inspect_workspace_diff(&workspace, "", None)?.agents_md,
        None
    );

    fs::remove_file(&agents_path)?;
    let expected = "Only commit titles, no prose comments.";
    fs::write(&agents_path, format!("{expected}\n"))?;
    assert_eq!(
        inspect_workspace_diff(&workspace, "", None)?
            .agents_md
            .as_deref(),
        Some(expected)
    );

    let oversized = "rule line\n".repeat(10_000);
    fs::write(&agents_path, &oversized)?;
    let bounded = inspect_workspace_diff(&workspace, "", None)?
        .agents_md
        .ok_or("expected bounded AGENTS.md content")?;
    assert!(bounded.len() <= 64 * 1024);
    assert!(bounded.starts_with("rule line"));

    fs::remove_file(&agents_path)?;
    assert_eq!(
        inspect_workspace_diff(&workspace, "", None)?.agents_md,
        None
    );
    Ok(())
}

#[test]
fn inspect_workspace_diff_uses_hardened_git_and_derives_touched_extensions()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-diff")?;
    fs::create_dir_all(dir.path.join("src"))?;
    fs::create_dir_all(dir.path.join("web"))?;

    run_isolated_git(&dir.path, &["init"])?;
    fs::write(dir.path.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n")?;
    run_isolated_git(&dir.path, &["add", "src/lib.rs"])?;
    run_isolated_git(&dir.path, &["commit", "--no-gpg-sign", "-m", "Initial"])?;

    let marker = dir.path.join("fsmonitor-pwned");
    let hook = dir.path.join("evil-fsmonitor.sh");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    run_isolated_git(
        &dir.path,
        &[
            "config",
            "core.fsmonitor",
            hook.to_str().ok_or("utf8 hook path")?,
        ],
    )?;

    fs::write(dir.path.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n")?;
    fs::write(dir.path.join("web/app.css"), ".root { color: red; }\n")?;
    fs::write(dir.path.join("AGENTS.md"), "No prose comments.\n")?;

    let snapshot = inspect_workspace_diff(&dir.path, "", None)?;
    assert!(!marker.exists(), "core.fsmonitor must never execute");
    assert!(snapshot.is_git_repo);
    assert!(snapshot.touched_paths.iter().any(|p| p == "src/lib.rs"));
    assert!(snapshot.touched_paths.iter().any(|p| p == "web/app.css"));
    assert!(snapshot.extensions.contains(".rs"));
    assert!(snapshot.extensions.contains(".css"));
    assert!(snapshot.diff_stat.contains("src/lib.rs"));
    assert!(
        snapshot
            .diff_excerpt
            .contains("+pub fn value() -> u32 { 2 }")
    );
    assert_eq!(snapshot.agents_md.as_deref(), Some("No prose comments."));

    run_isolated_git(&dir.path, &["add", "src/lib.rs"])?;
    run_isolated_git(
        &dir.path,
        &["commit", "--no-gpg-sign", "-m", "Update value"],
    )?;
    let range_snapshot = inspect_workspace_diff(&dir.path, "", Some("HEAD~1..HEAD"))?;
    assert_eq!(range_snapshot.base_ref.as_deref(), Some("HEAD~1..HEAD"));
    assert_eq!(
        range_snapshot.touched_paths,
        vec![String::from("src/lib.rs")]
    );
    assert_eq!(
        range_snapshot.extensions,
        BTreeSet::from([String::from(".rs")])
    );
    Ok(())
}

#[test]
fn inspect_workspace_diff_subdir_uses_repo_root_coordinates_and_rejects_symlinks()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-subdir")?;
    let repo = dir.path.join("repo");
    let outside = dir.path.join("outside");
    fs::create_dir_all(repo.join("crates/server/src"))?;
    fs::create_dir_all(repo.join("crates/web/src"))?;
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.rs"), "pub fn secret() {}\n")?;

    run_isolated_git(&repo, &["init"])?;
    fs::write(
        repo.join("crates/server/src/lib.rs"),
        "pub fn one() -> u32 { 1 }\n",
    )?;
    fs::write(repo.join("crates/web/src/app.css"), ".a { color: red; }\n")?;
    run_isolated_git(&repo, &["add", "."])?;
    run_isolated_git(&repo, &["commit", "--no-gpg-sign", "-m", "Init"])?;

    fs::write(
        repo.join("crates/server/src/lib.rs"),
        "pub fn one() -> u32 { 2 }\n",
    )?;
    fs::write(
        repo.join("crates/server/src/extra.rs"),
        "pub fn two() -> u32 { 2 }\n",
    )?;
    fs::write(repo.join("crates/web/src/app.css"), ".a { color: blue; }\n")?;

    let snapshot = inspect_workspace_diff(&repo, "crates/server", None)?;
    assert!(snapshot.is_git_repo);
    assert_eq!(snapshot.workspace_subdir, "crates/server");
    assert!(
        snapshot
            .repo_paths
            .iter()
            .any(|p| p == "crates/server/src/lib.rs")
    );
    assert!(
        snapshot
            .repo_paths
            .iter()
            .any(|p| p == "crates/server/src/extra.rs")
    );
    assert!(!snapshot.repo_paths.iter().any(|p| p == "src/lib.rs"));
    assert!(!snapshot.repo_paths.iter().any(|p| p.contains("app.css")));
    assert_eq!(
        snapshot.touched_paths,
        vec![
            String::from("crates/server/src/extra.rs"),
            String::from("crates/server/src/lib.rs"),
        ]
    );
    assert_eq!(snapshot.extensions, BTreeSet::from([String::from(".rs")]));

    symlink(&outside, repo.join("linked_sub"))?;
    let sym_err = inspect_workspace_diff(&repo, "linked_sub", None);
    assert!(matches!(
        sym_err,
        Err(DiffInspectError::WorkspaceSubdirUnavailable {
            source: ConfinedPathError::Symlink,
            ..
        })
    ));

    let traversal_err = inspect_workspace_diff(&repo, "../outside", None);
    assert!(matches!(
        traversal_err,
        Err(DiffInspectError::InvalidWorkspaceSubdir(_))
    ));
    Ok(())
}

#[test]
fn inspect_workspace_diff_isolates_attacker_subdir_gitfile_and_rejects_escaping_root_gitfile()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-gitfile")?;
    let secret_repo = dir.path.join("secret-repo");
    let workspace = dir.path.join("workspace");
    fs::create_dir_all(&secret_repo)?;
    fs::create_dir_all(workspace.join("sub"))?;

    run_isolated_git(&secret_repo, &["init"])?;
    fs::write(secret_repo.join("secret.txt"), "TOP_SECRET_MARKER\n")?;
    run_isolated_git(&secret_repo, &["add", "secret.txt"])?;
    run_isolated_git(&secret_repo, &["commit", "--no-gpg-sign", "-m", "Secret"])?;

    run_isolated_git(&workspace, &["init"])?;
    fs::write(workspace.join("sub/lib.rs"), "pub fn v() -> u32 { 1 }\n")?;
    run_isolated_git(&workspace, &["add", "sub/lib.rs"])?;
    run_isolated_git(&workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;

    fs::write(
        workspace.join("sub/.git"),
        format!("gitdir: {}\n", secret_repo.join(".git").display()),
    )?;
    fs::write(workspace.join("sub/lib.rs"), "pub fn v() -> u32 { 2 }\n")?;

    let sub_err = inspect_workspace_diff(&workspace, "sub", None);
    assert!(matches!(
        sub_err,
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let snapshot = inspect_workspace_diff(&workspace, "", None)?;
    assert!(snapshot.is_git_repo);
    assert!(snapshot.repo_paths.iter().any(|p| p == "sub/lib.rs"));
    assert!(!snapshot.repo_paths.iter().any(|p| p.contains("secret.txt")));
    assert!(
        !snapshot
            .touched_paths
            .iter()
            .any(|p| p.contains("secret.txt"))
    );
    assert!(!snapshot.diff_stat.contains("secret.txt"));
    assert!(!snapshot.diff_excerpt.contains("TOP_SECRET_MARKER"));
    assert!(snapshot.diff_excerpt.contains("+pub fn v() -> u32 { 2 }"));

    let redirected = dir.path.join("redirected-root");
    fs::create_dir_all(&redirected)?;
    fs::write(
        redirected.join(".git"),
        format!("gitdir: {}\n", secret_repo.join(".git").display()),
    )?;
    let root_err = inspect_workspace_diff(&redirected, "", None);
    assert!(matches!(
        root_err,
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let bad_commondir = dir.path.join("bad-commondir");
    fs::create_dir_all(&bad_commondir)?;
    run_isolated_git(&bad_commondir, &["init"])?;
    fs::write(
        bad_commondir.join(".git/commondir"),
        format!("{}\n", secret_repo.join(".git").display()),
    )?;
    let common_err = inspect_workspace_diff(&bad_commondir, "", None);
    assert!(matches!(
        common_err,
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));
    Ok(())
}

#[test]
fn inspect_workspace_diff_accepts_linked_worktree_and_handles_unborn_head()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-wt-unborn")?;
    let unborn = dir.path.join("unborn");
    fs::create_dir_all(unborn.join("src"))?;
    run_isolated_git(&unborn, &["init"])?;
    fs::write(unborn.join("src/staged.rs"), "pub fn staged() {}\n")?;
    run_isolated_git(&unborn, &["add", "src/staged.rs"])?;
    fs::write(unborn.join("src/untracked.rs"), "pub fn untracked() {}\n")?;

    let unborn_snap = inspect_workspace_diff(&unborn, "", None)?;
    assert!(unborn_snap.is_git_repo);
    assert!(
        unborn_snap
            .touched_paths
            .iter()
            .any(|p| p == "src/staged.rs")
    );
    assert!(
        unborn_snap
            .touched_paths
            .iter()
            .any(|p| p == "src/untracked.rs")
    );
    assert!(unborn_snap.diff_excerpt.contains("+pub fn staged() {}"));

    let main_repo = dir.path.join("main-repo");
    let wt_dir = dir.path.join("linked-wt");
    fs::create_dir_all(main_repo.join("src"))?;
    run_isolated_git(&main_repo, &["init"])?;
    fs::write(main_repo.join("src/lib.rs"), "pub fn a() -> u32 { 1 }\n")?;
    run_isolated_git(&main_repo, &["add", "src/lib.rs"])?;
    run_isolated_git(&main_repo, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    run_isolated_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat-wt",
            wt_dir.to_str().ok_or("utf8 wt path")?,
        ],
    )?;
    fs::write(wt_dir.join("src/lib.rs"), "pub fn a() -> u32 { 9 }\n")?;

    let wt_snap = inspect_workspace_diff(&wt_dir, "", None)?;
    assert!(wt_snap.is_git_repo);
    assert_eq!(wt_snap.touched_paths, vec![String::from("src/lib.rs")]);
    assert!(wt_snap.diff_excerpt.contains("+pub fn a() -> u32 { 9 }"));
    Ok(())
}

#[test]
fn inspect_workspace_diff_handles_non_git_workspace_without_climbing_to_outer_repo()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-nongit")?;
    let outer = dir.path.join("outer-repo");
    let inner = outer.join("non-git-child");
    fs::create_dir_all(inner.join("src"))?;

    run_isolated_git(&outer, &["init"])?;
    fs::write(outer.join("outer.py"), "OUTER_SECRET = 1\n")?;
    run_isolated_git(&outer, &["add", "outer.py"])?;
    run_isolated_git(&outer, &["commit", "--no-gpg-sign", "-m", "Outer"])?;

    fs::write(inner.join("src/main.rs"), "fn main() {}\n")?;

    let snap = inspect_workspace_diff(&inner, "", None)?;
    assert!(!snap.is_git_repo);
    assert!(snap.repo_paths.iter().any(|p| p == "src/main.rs"));
    assert!(!snap.repo_paths.iter().any(|p| p.contains("outer.py")));
    assert_eq!(snap.extensions, BTreeSet::from([String::from(".rs")]));

    let ref_err = inspect_workspace_diff(&inner, "", Some("HEAD"));
    assert!(matches!(ref_err, Err(DiffInspectError::NotAGitRepo)));
    Ok(())
}

#[test]
fn inspect_workspace_diff_rejects_git_internal_symlinks_alternates_includes_and_worktree()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-git-internals")?;
    let secret_repo = dir.path.join("secret-repo");
    fs::create_dir_all(&secret_repo)?;
    run_isolated_git(&secret_repo, &["init"])?;
    fs::write(secret_repo.join("secret.txt"), "OUTSIDE_SECRET\n")?;
    run_isolated_git(&secret_repo, &["add", "secret.txt"])?;
    run_isolated_git(&secret_repo, &["commit", "--no-gpg-sign", "-m", "Secret"])?;

    let sym_objects_repo = dir.path.join("sym-objects");
    fs::create_dir_all(&sym_objects_repo)?;
    run_isolated_git(&sym_objects_repo, &["init"])?;
    fs::remove_dir_all(sym_objects_repo.join(".git/objects"))?;
    symlink(
        secret_repo.join(".git/objects"),
        sym_objects_repo.join(".git/objects"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_objects_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let alternates_repo = dir.path.join("alternates");
    fs::create_dir_all(&alternates_repo)?;
    run_isolated_git(&alternates_repo, &["init"])?;
    fs::create_dir_all(alternates_repo.join(".git/objects/info"))?;
    fs::write(
        alternates_repo.join(".git/objects/info/alternates"),
        format!("{}\n", secret_repo.join(".git/objects").display()),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&alternates_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let include_repo = dir.path.join("include-config");
    fs::create_dir_all(&include_repo)?;
    run_isolated_git(&include_repo, &["init"])?;
    let mut include_cfg = fs::read_to_string(include_repo.join(".git/config"))?;
    include_cfg.push_str("\n[include]\n\tpath = /etc/gitconfig\n");
    fs::write(include_repo.join(".git/config"), include_cfg)?;
    assert!(matches!(
        inspect_workspace_diff(&include_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let include_if_repo = dir.path.join("include-if-config");
    fs::create_dir_all(&include_if_repo)?;
    run_isolated_git(&include_if_repo, &["init"])?;
    let mut include_if_cfg = fs::read_to_string(include_if_repo.join(".git/config"))?;
    include_if_cfg.push_str("\n[includeIf \"gitdir:/\"]\n\tpath = /etc/gitconfig\n");
    fs::write(include_if_repo.join(".git/config"), include_if_cfg)?;
    assert!(matches!(
        inspect_workspace_diff(&include_if_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let worktree_cfg_repo = dir.path.join("core-worktree");
    fs::create_dir_all(&worktree_cfg_repo)?;
    run_isolated_git(&worktree_cfg_repo, &["init"])?;
    let wt_cfg = fs::read_to_string(worktree_cfg_repo.join(".git/config"))?;
    fs::write(
        worktree_cfg_repo.join(".git/config"),
        format!("{wt_cfg}\n[core]\n\tworktree = {}\n", secret_repo.display()),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&worktree_cfg_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));
    Ok(())
}

#[test]
fn inspect_workspace_diff_detects_nested_git_repo_and_subdir_in_non_git_parent()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-nested-git")?;
    let ws = dir.path.join("aosp-workspace");
    let app = ws.join("packages/apps/librehup");
    fs::create_dir_all(app.join("src"))?;
    fs::create_dir_all(app.join("other"))?;

    run_isolated_git(&app, &["init"])?;
    fs::write(app.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n")?;
    fs::write(app.join("other/note.txt"), "one\n")?;
    run_isolated_git(&app, &["add", "."])?;
    run_isolated_git(&app, &["commit", "--no-gpg-sign", "-m", "Init app"])?;

    fs::write(app.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n")?;
    fs::write(app.join("src/added.rs"), "pub fn added() {}\n")?;
    fs::write(app.join("other/note.txt"), "two\n")?;
    fs::write(app.join("AGENTS.md"), "Nested app rule.\n")?;

    let app_snap = inspect_workspace_diff(&ws, "packages/apps/librehup", None)?;
    assert!(app_snap.is_git_repo);
    assert_eq!(app_snap.workspace_subdir, "packages/apps/librehup");
    assert!(app_snap.touched_paths.iter().any(|p| p == "src/lib.rs"));
    assert!(app_snap.touched_paths.iter().any(|p| p == "src/added.rs"));
    assert!(app_snap.touched_paths.iter().any(|p| p == "other/note.txt"));
    assert!(app_snap.diff_stat.contains("src/lib.rs"));
    assert!(app_snap.diff_excerpt.contains("+pub fn v() -> u32 { 2 }"));
    assert_eq!(app_snap.agents_md.as_deref(), Some("Nested app rule."));

    let sub_snap = inspect_workspace_diff(&ws, "packages/apps/librehup/src", None)?;
    assert!(sub_snap.is_git_repo);
    assert_eq!(sub_snap.workspace_subdir, "packages/apps/librehup/src");
    assert_eq!(
        sub_snap.touched_paths,
        vec![String::from("src/added.rs"), String::from("src/lib.rs")]
    );
    assert!(!sub_snap.diff_excerpt.contains("note.txt"));
    assert_eq!(sub_snap.agents_md.as_deref(), Some("Nested app rule."));
    Ok(())
}

#[test]
fn inspect_workspace_diff_detects_git_submodule_in_workspace_subdir() -> Result<(), Box<dyn Error>>
{
    let dir = TempDirGuard::new("beamshift-codereview-submodule")?;
    let upstream = dir.path.join("upstream-sub");
    let superproject = dir.path.join("superproject");
    fs::create_dir_all(upstream.join("src"))?;
    fs::create_dir_all(&superproject)?;

    run_isolated_git(&upstream, &["init"])?;
    fs::write(upstream.join("src/mod.rs"), "pub fn sub() -> u32 { 1 }\n")?;
    run_isolated_git(&upstream, &["add", "src/mod.rs"])?;
    run_isolated_git(&upstream, &["commit", "--no-gpg-sign", "-m", "Sub init"])?;

    run_isolated_git(&superproject, &["init"])?;
    fs::write(superproject.join("README.txt"), "root\n")?;
    run_isolated_git(&superproject, &["add", "README.txt"])?;
    run_isolated_git(
        &superproject,
        &["commit", "--no-gpg-sign", "-m", "Root init"],
    )?;
    run_isolated_git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            upstream.to_str().ok_or("utf8 upstream")?,
            "libs/sub",
        ],
    )?;
    run_isolated_git(
        &superproject,
        &["commit", "--no-gpg-sign", "-m", "Add submodule"],
    )?;

    let sub_root = superproject.join("libs/sub");
    fs::write(sub_root.join("src/mod.rs"), "pub fn sub() -> u32 { 9 }\n")?;
    fs::write(sub_root.join("src/extra.rs"), "pub fn extra() {}\n")?;

    let snap = inspect_workspace_diff(&superproject, "libs/sub", None)?;
    assert!(snap.is_git_repo);
    assert_eq!(snap.workspace_subdir, "libs/sub");
    assert_eq!(
        snap.touched_paths,
        vec![String::from("src/extra.rs"), String::from("src/mod.rs")]
    );
    assert!(snap.diff_stat.contains("src/mod.rs"));
    assert!(snap.diff_excerpt.contains("+pub fn sub() -> u32 { 9 }"));

    let nested_sub = inspect_workspace_diff(&superproject, "libs/sub/src", None)?;
    assert!(nested_sub.is_git_repo);
    assert_eq!(
        nested_sub.touched_paths,
        vec![String::from("src/extra.rs"), String::from("src/mod.rs")]
    );
    Ok(())
}
