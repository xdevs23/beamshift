// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::super::diff::{DiffInspectError, inspect_workspace_diff, validate_base_ref};
use super::fixture::{TempDirGuard, run_isolated_git};

#[test]
fn base_ref_validation_accepts_git_revs_and_rejects_flag_control_and_suffix_injection()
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
        "HEAD^!",
        "HEAD^-",
        "HEAD^-1",
        "HEAD^@",
        "..",
        "...",
        "HEAD....HEAD",
        "HEAD..HEAD..HEAD",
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
fn inspect_workspace_diff_rejects_nested_git_internal_symlinks_and_alternates()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-git-symlinks")?;
    let secret_repo = dir.path.join("secret-repo");
    fs::create_dir_all(&secret_repo)?;
    run_isolated_git(&secret_repo, &["init"])?;
    fs::write(secret_repo.join("secret.txt"), "OUTSIDE_SECRET\n")?;
    run_isolated_git(&secret_repo, &["add", "secret.txt"])?;
    run_isolated_git(&secret_repo, &["commit", "--no-gpg-sign", "-m", "Secret"])?;

    let sym_objects = dir.path.join("sym-objects");
    fs::create_dir_all(&sym_objects)?;
    run_isolated_git(&sym_objects, &["init"])?;
    fs::remove_dir_all(sym_objects.join(".git/objects"))?;
    symlink(
        secret_repo.join(".git/objects"),
        sym_objects.join(".git/objects"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_objects, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let sym_fanout = dir.path.join("sym-fanout");
    fs::create_dir_all(&sym_fanout)?;
    run_isolated_git(&sym_fanout, &["init"])?;
    symlink(
        secret_repo.join(".git/objects"),
        sym_fanout.join(".git/objects/00"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_fanout, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let sym_pack_file = dir.path.join("sym-pack-file");
    fs::create_dir_all(&sym_pack_file)?;
    run_isolated_git(&sym_pack_file, &["init"])?;
    fs::create_dir_all(sym_pack_file.join(".git/objects/pack"))?;
    symlink(
        secret_repo.join("secret.txt"),
        sym_pack_file.join(".git/objects/pack/fake.pack"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_pack_file, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let sym_loose_ref = dir.path.join("sym-loose-ref");
    fs::create_dir_all(&sym_loose_ref)?;
    run_isolated_git(&sym_loose_ref, &["init"])?;
    fs::create_dir_all(sym_loose_ref.join(".git/refs/heads"))?;
    symlink(
        secret_repo.join("secret.txt"),
        sym_loose_ref.join(".git/refs/heads/x"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_loose_ref, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let sym_log_file = dir.path.join("sym-log-file");
    fs::create_dir_all(&sym_log_file)?;
    run_isolated_git(&sym_log_file, &["init"])?;
    fs::create_dir_all(sym_log_file.join(".git/logs/refs/heads"))?;
    symlink(
        secret_repo.join("secret.txt"),
        sym_log_file.join(".git/logs/refs/heads/main"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_log_file, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let sym_packed_refs = dir.path.join("sym-packed-refs");
    fs::create_dir_all(&sym_packed_refs)?;
    run_isolated_git(&sym_packed_refs, &["init"])?;
    symlink(
        secret_repo.join("secret.txt"),
        sym_packed_refs.join(".git/packed-refs"),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&sym_packed_refs, "", None),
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
    Ok(())
}

#[test]
fn inspect_workspace_diff_rejects_git_config_includes_worktree_and_backslash_continuations()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-codereview-git-config")?;
    let outside = dir.path.join("outside");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), "OUTSIDE\n")?;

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
        format!("{wt_cfg}\n[core]\n\tworktree = {}\n", outside.display()),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&worktree_cfg_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let continuation_repo = dir.path.join("continuation-worktree");
    fs::create_dir_all(&continuation_repo)?;
    run_isolated_git(&continuation_repo, &["init"])?;
    let cont_cfg = fs::read_to_string(continuation_repo.join(".git/config"))?;
    fs::write(
        continuation_repo.join(".git/config"),
        format!(
            "{cont_cfg}\n[core]\n\tx = a \\\n[other]\n\tworktree = {}\n",
            outside.display()
        ),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&continuation_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let crlf_cont_repo = dir.path.join("crlf-continuation-worktree");
    fs::create_dir_all(&crlf_cont_repo)?;
    run_isolated_git(&crlf_cont_repo, &["init"])?;
    let crlf_cfg = fs::read_to_string(crlf_cont_repo.join(".git/config"))?;
    fs::write(
        crlf_cont_repo.join(".git/config"),
        format!(
            "{crlf_cfg}\r\n[core]\r\n\tx = \"a \\\r\n[other]\"\r\n\tworktree = {}\r\n",
            outside.display()
        ),
    )?;
    assert!(matches!(
        inspect_workspace_diff(&crlf_cont_repo, "", None),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));

    let escaped_backslash_repo = dir.path.join("escaped-backslash-safe");
    fs::create_dir_all(&escaped_backslash_repo)?;
    run_isolated_git(&escaped_backslash_repo, &["init"])?;
    let safe_cfg = fs::read_to_string(escaped_backslash_repo.join(".git/config"))?;
    fs::write(
        escaped_backslash_repo.join(".git/config"),
        format!(
            "{safe_cfg}\n[core]\n\tx = \"a\\\\\"\n[other]\n\tworktree = {}\n",
            outside.display()
        ),
    )?;
    let safe_snap = inspect_workspace_diff(&escaped_backslash_repo, "", None)?;
    assert!(safe_snap.is_git_repo);
    Ok(())
}
