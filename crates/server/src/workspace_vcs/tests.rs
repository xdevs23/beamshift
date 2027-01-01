// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use beamshift_confined_fs::ConfinedDir;
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use uuid::Uuid;

use crate::code_review::diff::{DiffInspectError, inspect_workspace_diff};
use crate::code_review::git_safety::{open_confined_workspace_chain, resolve_confined_git_repo};

use super::cache::WorkspaceVcsCache;
use super::discovery::{DiscoveryLimits, discover_multi_git_with_limits};
use super::repo_manifest::{RepoManifestError, parse_repo_manifest};
use super::repo_worktrees::{
    create_repo_worktree, inspect_repo_worktree, materialize_repo_in_worktree, remove_repo_worktree,
};
use super::scan::{DirtyScanOptions, scan_dirty_repos_async};
use super::{WorkspaceVcsKind, WorkspaceVcsTopology, format_agent_topology_summary};

mod security_tests;

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        if self.0.exists() {
            drop(fs::remove_dir_all(&self.0));
        }
    }
}

fn git_cmd(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

fn init_committed_repo(dir: &Path, file: &str, content: &str) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    git_cmd(dir, &["init", "-b", "main"])?;
    git_cmd(dir, &["config", "user.name", "Test"])?;
    git_cmd(dir, &["config", "user.email", "test@example.com"])?;
    fs::write(dir.join(file), content)?;
    git_cmd(dir, &["add", file])?;
    git_cmd(dir, &["commit", "--no-gpg-sign", "-m", "init"])?;
    Ok(())
}

#[test]
fn parses_repo_manifest_includes_local_manifests_extends_and_removes() -> Result<(), Box<dyn Error>>
{
    let ws = TempWorkspace::new("beamshift-repo-manifest")?;
    let repo_dir = ws.0.join(".repo");
    fs::create_dir_all(repo_dir.join("manifests/sub"))?;
    fs::create_dir_all(repo_dir.join("local_manifests"))?;

    fs::write(
        repo_dir.join("manifests/default.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <remote name="aosp" fetch="https://example.invalid/" />
  <default remote="aosp" revision="refs/tags/android-15" />
  <include name="sub/extra.xml" />
  <project name="platform/frameworks/base" path="frameworks/base" groups="pdk,cw-f-dev" />
  <project name="platform/remove-me" path="obsolete/repo" />
  <project name="tools/default-path" />
</manifest>
"#,
    )?;
    fs::write(
        repo_dir.join("manifests/sub/extra.xml"),
        r#"<manifest>
  <project name="platform/packages/Settings" path="packages/apps/Settings" revision="dev" />
</manifest>"#,
    )?;
    symlink("manifests/default.xml", repo_dir.join("manifest.xml"))?;

    fs::write(repo_dir.join("local_manifests/ignore.txt"), "not xml")?;
    fs::write(
        repo_dir.join("local_manifests/10-overrides.xml"),
        r#"<manifest>
  <remove-project name="platform/remove-me" />
  <extend-project name="platform/frameworks/base" revision="custom-main" groups="custom,-cw-f-dev" />
  <project name="vendor/overlay" path="vendor/overlay" remote="custom" revision="main" />
</manifest>"#,
    )?;

    let confined_repo = ConfinedDir::open_nofollow(&repo_dir)?;
    let parsed = parse_repo_manifest(&confined_repo)?;
    assert_eq!(parsed.manifest_file, "manifests/default.xml");
    assert_eq!(
        parsed.local_manifests,
        vec![String::from("local_manifests/10-overrides.xml")]
    );
    assert_eq!(parsed.default_remote.as_deref(), Some("aosp"));
    assert_eq!(
        parsed.default_revision.as_deref(),
        Some("refs/tags/android-15")
    );

    let paths: Vec<&str> = parsed.repos.iter().map(|r| r.rel_path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "frameworks/base",
            "packages/apps/Settings",
            "tools/default-path",
            "vendor/overlay",
        ]
    );
    let fw = &parsed.repos[0];
    assert_eq!(fw.revision.as_deref(), Some("custom-main"));
    assert_eq!(fw.groups, vec![String::from("pdk"), String::from("custom")]);

    let topology = WorkspaceVcsTopology::RepoManifest {
        manifest_file: parsed.manifest_file,
        local_manifests: parsed.local_manifests,
        default_remote: parsed.default_remote,
        default_revision: parsed.default_revision,
        repos: parsed.repos,
        parse_error: None,
    };
    assert_eq!(
        topology
            .resolve_repo_for_path("frameworks/base/core/Main.java")
            .map(|r| r.rel_path.as_str()),
        Some("frameworks/base")
    );
    assert_eq!(
        topology.resolve_repo_for_path("frameworks/base-extra/file.java"),
        None
    );
    let summary = format_agent_topology_summary(&topology);
    assert!(summary.contains("RepoManifest") && summary.contains("4 repositories"));
    Ok(())
}

#[test]
fn rejects_manifest_cycles_escaping_includes_and_unsafe_project_paths() -> Result<(), Box<dyn Error>>
{
    let ws = TempWorkspace::new("beamshift-repo-manifest-sec")?;
    let repo_dir = ws.0.join(".repo");
    fs::create_dir_all(repo_dir.join("manifests"))?;

    fs::write(
        repo_dir.join("manifests/a.xml"),
        r#"<manifest><include name="b.xml" /></manifest>"#,
    )?;
    fs::write(
        repo_dir.join("manifests/b.xml"),
        r#"<manifest><include name="a.xml" /></manifest>"#,
    )?;
    symlink("manifests/a.xml", repo_dir.join("manifest.xml"))?;
    let confined = ConfinedDir::open_nofollow(&repo_dir)?;
    assert!(matches!(
        parse_repo_manifest(&confined),
        Err(RepoManifestError::IncludeCycle { .. })
    ));

    fs::write(
        repo_dir.join("manifests/a.xml"),
        r#"<manifest><project name="bad" path="../escape" /></manifest>"#,
    )?;
    assert!(matches!(
        parse_repo_manifest(&confined),
        Err(RepoManifestError::UnsafeProjectPath { .. })
    ));

    fs::write(
        repo_dir.join("manifests/a.xml"),
        r#"<manifest><project name="bad" path="/etc/passwd" /></manifest>"#,
    )?;
    assert!(matches!(
        parse_repo_manifest(&confined),
        Err(RepoManifestError::UnsafeProjectPath { .. })
    ));

    fs::write(
        repo_dir.join("manifests/a.xml"),
        r#"<manifest><include name="../../outside.xml" /></manifest>"#,
    )?;
    assert!(matches!(
        parse_repo_manifest(&confined),
        Err(RepoManifestError::OutsideRepoRoot { .. })
    ));
    Ok(())
}

#[test]
fn bounded_multi_git_discovery_skips_heavy_dirs_symlinks_and_stops_at_git_roots()
-> Result<(), Box<dyn Error>> {
    let ws = TempWorkspace::new("beamshift-multi-git")?;
    let outside = TempWorkspace::new("beamshift-multi-git-outside")?;
    init_committed_repo(&outside.0.join("secret-repo"), "s.txt", "secret\n")?;

    init_committed_repo(&ws.0.join("services/api"), "a.txt", "1\n")?;
    init_committed_repo(
        &ws.0.join("services/api/nested-inside-repo"),
        "b.txt",
        "2\n",
    )?;
    init_committed_repo(&ws.0.join("libs/core"), "c.txt", "3\n")?;
    init_committed_repo(&ws.0.join("node_modules/ignored-repo"), "d.txt", "4\n")?;
    init_committed_repo(&ws.0.join("target/ignored-repo"), "e.txt", "5\n")?;
    symlink(&outside.0, ws.0.join("linked-outside"))?;

    let root = ConfinedDir::open_nofollow(&ws.0)?;
    let full = discover_multi_git_with_limits(&root, DiscoveryLimits::default());
    assert!(!full.truncated);
    let paths: Vec<&str> = full.repos.iter().map(|r| r.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["libs/core", "services/api"]);

    let capped = discover_multi_git_with_limits(
        &root,
        DiscoveryLimits {
            max_repos: 1,
            ..DiscoveryLimits::default()
        },
    );
    assert!(capped.truncated);
    assert_eq!(capped.repos.len(), 1);
    Ok(())
}

#[tokio::test]
async fn topology_cache_coalesces_concurrent_requests_and_invalidates_on_manifest_edit()
-> Result<(), Box<dyn Error>> {
    let ws = TempWorkspace::new("beamshift-vcs-cache")?;
    let repo_dir = ws.0.join(".repo");
    fs::create_dir_all(repo_dir.join("manifests"))?;
    fs::create_dir_all(repo_dir.join("local_manifests"))?;
    fs::write(
        repo_dir.join("manifests/default.xml"),
        r#"<manifest><project name="p/one" path="apps/one" /></manifest>"#,
    )?;
    symlink("manifests/default.xml", repo_dir.join("manifest.xml"))?;

    let cache = Arc::new(WorkspaceVcsCache::new());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = Arc::clone(&cache);
        let p = ws.0.clone();
        handles.push(tokio::spawn(async move { c.inspect_async(&p).await }));
    }
    for handle in handles {
        let topo = handle.await?;
        assert_eq!(topo.kind(), WorkspaceVcsKind::RepoManifest);
        assert_eq!(topo.repos().len(), 1);
    }

    fs::write(
        repo_dir.join("local_manifests/extra.xml"),
        r#"<manifest><project name="p/two" path="apps/two" /></manifest>"#,
    )?;
    let refreshed = cache.inspect_async(&ws.0).await;
    assert_eq!(refreshed.repos().len(), 2);
    Ok(())
}

#[test]
fn confined_git_safety_accepts_repo_symlinks_and_rejects_escapes() -> Result<(), Box<dyn Error>> {
    let ws = TempWorkspace::new("beamshift-repo-git-safety")?;
    let outside = TempWorkspace::new("beamshift-repo-git-outside")?;
    init_committed_repo(&outside.0.join("escaped-repo"), "s.txt", "secret\n")?;

    let repo_dir = ws.0.join(".repo");
    let project_git = repo_dir.join("projects/frameworks/base.git");
    let checkout = ws.0.join("frameworks/base");
    init_committed_repo(&checkout, "Main.java", "class Main {}\n")?;

    fs::create_dir_all(project_git.parent().ok_or("missing parent")?)?;
    fs::rename(checkout.join(".git"), &project_git)?;
    symlink(
        "../../.repo/projects/frameworks/base.git",
        checkout.join(".git"),
    )?;
    fs::write(checkout.join("Main.java"), "class Main { int x = 1; }\n")?;

    let chain = open_confined_workspace_chain(&ws.0, "frameworks/base")?;
    let resolved = resolve_confined_git_repo(chain, "frameworks/base")?
        .ok_or("expected confined .repo project to resolve")?;
    assert_eq!(resolved.git_root_rel_to_workspace, "frameworks/base");

    let diff = inspect_workspace_diff(&ws.0, "frameworks/base", None)?;
    assert!(diff.is_git_repo);
    assert!(diff.diff_excerpt.contains("int x = 1"));

    let evil_checkout = ws.0.join("evil/escaped");
    fs::create_dir_all(&evil_checkout)?;
    symlink(
        outside.0.join("escaped-repo/.git"),
        evil_checkout.join(".git"),
    )?;
    let evil_chain = open_confined_workspace_chain(&ws.0, "evil/escaped")?;
    assert!(matches!(
        resolve_confined_git_repo(evil_chain, "evil/escaped"),
        Err(DiffInspectError::UnsafeGitConfig { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn repo_worktree_lifecycle_shares_objects_and_cleans_up() -> Result<(), Box<dyn Error>> {
    let ws = TempWorkspace::new("beamshift-repo-wt-primary")?;
    let data = TempWorkspace::new("beamshift-repo-wt-data")?;
    let repo_dir = ws.0.join(".repo");
    fs::create_dir_all(repo_dir.join("manifests"))?;
    fs::write(
        repo_dir.join("manifests/default.xml"),
        r#"<manifest>
  <project name="p/alpha" path="apps/alpha" />
  <project name="p/beta" path="apps/beta" />
</manifest>"#,
    )?;
    symlink("manifests/default.xml", repo_dir.join("manifest.xml"))?;

    let alpha_checkout = ws.0.join("apps/alpha");
    init_committed_repo(&alpha_checkout, "a.txt", "alpha\n")?;
    let alpha_git = repo_dir.join("projects/apps/alpha.git");
    fs::create_dir_all(alpha_git.parent().ok_or("parent")?)?;
    fs::rename(alpha_checkout.join(".git"), &alpha_git)?;
    symlink(
        "../../.repo/projects/apps/alpha.git",
        alpha_checkout.join(".git"),
    )?;

    let beta_checkout = ws.0.join("apps/beta");
    init_committed_repo(&beta_checkout, "b.txt", "beta\n")?;
    let beta_git = repo_dir.join("projects/apps/beta.git");
    fs::create_dir_all(beta_git.parent().ok_or("parent")?)?;
    fs::rename(beta_checkout.join(".git"), &beta_git)?;
    symlink(
        "../../.repo/projects/apps/beta.git",
        beta_checkout.join(".git"),
    )?;

    let project_id = ProjectId::new("proj-repo");
    let wt_id = WorktreeId::new("wt-repo-1");
    let created = create_repo_worktree(
        &data.0,
        &ws.0,
        &project_id,
        &wt_id,
        "feature/wt-test",
        &[String::from("apps/alpha")],
    )?;
    assert!(created.path.join("apps/alpha/a.txt").is_file());
    assert!(!created.path.join("apps/beta").exists());
    let local_manifest = fs::read_to_string(
        created
            .path
            .join(".repo/local_manifests/beamshift-worktree.xml"),
    )?;
    assert!(local_manifest.contains("apps/alpha") && local_manifest.contains("feature/wt-test"));

    let clean_state = inspect_repo_worktree(&created.path);
    assert!(clean_state.exists && !clean_state.dirty);
    assert_eq!(
        clean_state.current_branch.as_deref(),
        Some("feature/wt-test")
    );

    fs::write(created.path.join("apps/alpha/a.txt"), "dirty\n")?;
    let dirty_state = inspect_repo_worktree(&created.path);
    assert!(dirty_state.dirty);

    let (materialized_beta, _) = materialize_repo_in_worktree(&ws.0, &created.path, "apps/beta")?;
    assert!(materialized_beta.join("b.txt").is_file());

    let scan = scan_dirty_repos_async(
        created.path.clone(),
        vec![String::from("apps/alpha"), String::from("apps/beta")],
        DirtyScanOptions {
            per_repo_timeout: Duration::from_secs(5),
            total_budget: Duration::from_secs(10),
            ..DirtyScanOptions::default()
        },
    )
    .await;
    assert_eq!(scan.dirty_repos.len(), 1);
    assert_eq!(scan.dirty_repos[0].rel_path, "apps/alpha");

    assert!(
        remove_repo_worktree(&data.0, &ws.0, &project_id, &wt_id, &created.path, false).is_err()
    );
    remove_repo_worktree(&data.0, &ws.0, &project_id, &wt_id, &created.path, true)?;
    assert!(!created.path.exists());
    Ok(())
}
