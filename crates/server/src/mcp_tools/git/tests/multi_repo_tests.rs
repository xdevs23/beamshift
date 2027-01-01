// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;

use serde_json::{Value, json};

use crate::mcp_tools::BoardTool;

use super::fixture::{GitDiffRes, GitMcpFixture, run_isolated_git};

#[tokio::test]
async fn mcp_git_tools_support_repo_manifest_multi_git_and_plain_directory()
-> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-repo-manifest").await?;
    let repo_meta = fx.workspace.join(".repo");
    fs::create_dir_all(repo_meta.join("manifests"))?;
    fs::write(
        repo_meta.join("manifests/default.xml"),
        r#"<manifest>
  <project name="p/core" path="frameworks/core" />
  <project name="p/app" path="packages/app" />
</manifest>"#,
    )?;
    symlink("manifests/default.xml", repo_meta.join("manifest.xml"))?;

    let core_dir = fx.workspace.join("frameworks/core");
    fs::create_dir_all(&core_dir)?;
    run_isolated_git(&core_dir, &["init", "-b", "main"])?;
    fs::write(core_dir.join("core.rs"), "pub fn v() -> u32 { 1 }\n")?;
    run_isolated_git(&core_dir, &["add", "core.rs"])?;
    run_isolated_git(&core_dir, &["commit", "--no-gpg-sign", "-m", "core init"])?;
    let core_git_store = repo_meta.join("projects/frameworks/core.git");
    fs::create_dir_all(core_git_store.parent().ok_or("parent")?)?;
    fs::rename(core_dir.join(".git"), &core_git_store)?;
    symlink(
        "../../.repo/projects/frameworks/core.git",
        core_dir.join(".git"),
    )?;
    fs::write(core_dir.join("core.rs"), "pub fn v() -> u32 { 2 }\n")?;

    let app_dir = fx.workspace.join("packages/app");
    fs::create_dir_all(&app_dir)?;
    run_isolated_git(&app_dir, &["init", "-b", "main"])?;
    fs::write(app_dir.join("app.rs"), "pub fn app() {}\n")?;
    run_isolated_git(&app_dir, &["add", "app.rs"])?;
    run_isolated_git(&app_dir, &["commit", "--no-gpg-sign", "-m", "app init"])?;

    let reviewer = fx.make_subagent_principal("", None)?;

    let root_status: Value = fx
        .call_ok(&reviewer, BoardTool::GitStatus, json!({}))
        .await?;
    assert_eq!(root_status["workspace_topology"], "repo-manifest");
    assert_eq!(root_status["total_repos"], 2);
    assert!(
        root_status["output"]
            .as_str()
            .is_some_and(|text| text.contains("frameworks/core"))
    );

    let root_diff: Value = fx.call_ok(&reviewer, BoardTool::GitDiff, json!({})).await?;
    assert_eq!(root_diff["workspace_topology"], "repo-manifest");
    assert!(root_diff["output"].as_str().is_some_and(
        |text| text.contains("frameworks/core") && text.contains("pub fn v() -> u32 { 2 }")
    ));

    let base_ref_err = fx
        .call_err(&reviewer, BoardTool::GitDiff, json!({ "base_ref": "HEAD" }))
        .await?;
    assert!(base_ref_err.contains("repo-manifest") && base_ref_err.contains("frameworks/core"));

    let root_log: Value = fx.call_ok(&reviewer, BoardTool::GitLog, json!({})).await?;
    assert_eq!(root_log["workspace_topology"], "repo-manifest");
    assert!(
        root_log["output"]
            .as_str()
            .is_some_and(|text| text.contains("frameworks/core") && text.contains("packages/app"))
    );

    let targeted_diff: GitDiffRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitDiff,
            json!({ "path": "frameworks/core" }),
        )
        .await?;
    assert_eq!(targeted_diff.git_root, "frameworks/core");
    assert!(targeted_diff.output.contains("+pub fn v() -> u32 { 2 }"));

    fx.finish().await;

    let plain_fx = GitMcpFixture::new("beamshift-git-mcp-plain").await?;
    let plain_rev = plain_fx.make_subagent_principal("", None)?;
    let plain_status: Value = plain_fx
        .call_ok(&plain_rev, BoardTool::GitStatus, json!({}))
        .await?;
    assert_eq!(plain_status["workspace_topology"], "plain-directory");
    plain_fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn subagent_confined_subdir_never_widens_to_sibling_repos_and_reports_manifest_error()
-> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-scope-narrow").await?;
    let repo_meta = fx.workspace.join(".repo");
    fs::create_dir_all(repo_meta.join("manifests"))?;
    fs::create_dir_all(fx.workspace.join("docs"))?;
    fs::write(
        repo_meta.join("manifests/default.xml"),
        r#"<manifest>
  <project name="p/secret" path="services/secret" />
</manifest>"#,
    )?;
    symlink("manifests/default.xml", repo_meta.join("manifest.xml"))?;

    let secret_dir = fx.workspace.join("services/secret");
    fs::create_dir_all(&secret_dir)?;
    run_isolated_git(&secret_dir, &["init", "-b", "main"])?;
    fs::write(secret_dir.join("key.txt"), "initial\n")?;
    run_isolated_git(&secret_dir, &["add", "key.txt"])?;
    run_isolated_git(&secret_dir, &["commit", "--no-gpg-sign", "-m", "init"])?;
    fs::write(secret_dir.join("key.txt"), "dirty-secret\n")?;

    let docs_subagent = fx.make_subagent_principal("docs", None)?;
    let status: Value = fx
        .call_ok(&docs_subagent, BoardTool::GitStatus, json!({}))
        .await?;
    assert_eq!(status["total_repos"], 0);
    assert!(
        status["output"]
            .as_str()
            .is_some_and(|text| !text.contains("services/secret") && !text.contains("key.txt"))
    );
    assert!(status.get("dirty_repos").is_none());
    assert!(status.get("sample_repos").is_none());

    let diff: Value = fx
        .call_ok(&docs_subagent, BoardTool::GitDiff, json!({}))
        .await?;
    assert_eq!(diff["total_repos"], 0);
    assert!(
        diff["output"]
            .as_str()
            .is_some_and(|text| !text.contains("services/secret") && !text.contains("dirty-secret"))
    );

    fs::write(repo_meta.join("manifests/default.xml"), "<manifest><broken")?;
    let root_reviewer = fx.make_subagent_principal("", None)?;
    let broken_status: Value = fx
        .call_ok(&root_reviewer, BoardTool::GitStatus, json!({}))
        .await?;
    assert!(broken_status.get("manifest_error").is_some());
    assert!(broken_status["output"].as_str().is_some_and(|text| {
        text.contains("failed to parse .repo manifest")
            && !text.contains("All scanned repositories are clean.")
    }));

    fx.finish().await;
    Ok(())
}
