// SPDX-License-Identifier: AGPL-3.0-only

mod fixture;
mod multi_repo_tests;
mod security_and_pagination_tests;

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{SubagentAttenuation, SubagentId};
use beamshift_harness::READ_ONLY_BEAMSHIFT_MCP_TOOLS;
use serde_json::json;

use crate::mcp_tools::{BoardTool, list_tools};

use fixture::{GitDiffRes, GitLogRes, GitMcpFixture, GitShowRes, GitStatusRes, run_isolated_git};

#[test]
fn read_only_allowlist_matches_all_tools_visible_to_read_only_reviewer()
-> Result<(), Box<dyn Error>> {
    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        ProjectId::new("proj-allowlist"),
        McpRole::ProjectManager,
        String::from("PM"),
    );
    let read_only_perms: BTreeSet<McpPermission> = pm
        .permissions
        .iter()
        .copied()
        .filter(|perm| perm.is_read_only_for_subagent())
        .collect();
    let reviewer = pm.attenuate_for_subagent(
        String::from("jti-rev"),
        SubagentId::new(1),
        "Reviewer",
        &SubagentAttenuation {
            allowed_permissions: Some(read_only_perms),
            allow_nested_subagents: false,
            ..SubagentAttenuation::default()
        },
    )?;
    let visible: BTreeSet<&str> = list_tools(&reviewer).into_iter().map(|t| t.name).collect();
    let allowlisted: BTreeSet<&str> = READ_ONLY_BEAMSHIFT_MCP_TOOLS.iter().copied().collect();
    assert_eq!(visible, allowlisted);
    Ok(())
}

#[tokio::test]
async fn git_tools_require_git_read_permission_and_fail_closed() -> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-perm").await?;
    run_isolated_git(&fx.workspace, &["init"])?;
    let no_git =
        fx.make_subagent_principal("", Some(BTreeSet::from([McpPermission::BoardTasksRead])))?;
    let visible: Vec<&str> = list_tools(&no_git).into_iter().map(|t| t.name).collect();
    for tool in [
        BoardTool::GitStatus,
        BoardTool::GitDiff,
        BoardTool::GitLog,
        BoardTool::GitShow,
    ] {
        assert!(!visible.contains(&tool.as_str()));
        let err = fx.call_err(&no_git, tool, json!({})).await?;
        assert!(err.contains("Permission denied"));
    }
    fx.finish().await;
    Ok(())
}

fn seed_two_commit_repo_with_dirty_changes(fx: &GitMcpFixture) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir_all(fx.workspace.join("src"))?;
    run_isolated_git(&fx.workspace, &["init"])?;
    fs::write(fx.workspace.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n")?;
    run_isolated_git(&fx.workspace, &["add", "src/lib.rs"])?;
    run_isolated_git(
        &fx.workspace,
        &["commit", "--no-gpg-sign", "-m", "First commit"],
    )?;

    fs::write(fx.workspace.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n")?;
    run_isolated_git(&fx.workspace, &["add", "src/lib.rs"])?;
    run_isolated_git(
        &fx.workspace,
        &["commit", "--no-gpg-sign", "-m", "Second commit"],
    )?;

    fs::write(fx.workspace.join("src/staged.rs"), "pub fn staged() {}\n")?;
    run_isolated_git(&fx.workspace, &["add", "src/staged.rs"])?;
    fs::write(
        fx.workspace.join("src/lib.rs"),
        "pub fn line() -> u32 { 42 }\n".repeat(400),
    )?;
    fs::write(fx.workspace.join("src/untracked.rs"), "pub fn u() {}\n")?;

    let marker = fx.dir.0.join("fsmonitor-pwned");
    let hook = fx.dir.0.join("evil-hook.sh");
    fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display()))?;
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
    run_isolated_git(
        &fx.workspace,
        &[
            "config",
            "core.fsmonitor",
            hook.to_str().ok_or("utf8 hook")?,
        ],
    )?;
    Ok(marker)
}

#[tokio::test]
async fn git_tools_inspect_status_diff_log_show_and_bound_output() -> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-ops").await?;
    let marker = seed_two_commit_repo_with_dirty_changes(&fx)?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let status: GitStatusRes = fx
        .call_ok(&reviewer, BoardTool::GitStatus, json!({}))
        .await?;
    assert!(
        !marker.exists()
            && !status.truncated
            && status.offset_bytes == 0
            && status.next_offset_bytes.is_none()
    );
    assert_eq!(
        (status.git_root.as_str(), status.scope_path.as_str()),
        ("", ".")
    );
    assert!(status.output.contains("src/lib.rs") && status.output.contains("src/staged.rs"));
    assert!(status.output.contains("src/untracked.rs"));

    let no_untracked: GitStatusRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitStatus,
            json!({ "include_untracked": false }),
        )
        .await?;
    assert!(!no_untracked.output.contains("src/untracked.rs"));

    let staged_diff: GitDiffRes = fx
        .call_ok(&reviewer, BoardTool::GitDiff, json!({ "staged": true }))
        .await?;
    assert!(staged_diff.staged && staged_diff.output.contains("+pub fn staged() {}"));
    assert!(!staged_diff.output.contains("pub fn line()"));

    let bounded: GitDiffRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitDiff,
            json!({ "path": "src/lib.rs", "max_bytes": 256, "context_lines": 1 }),
        )
        .await?;
    assert!(
        bounded.truncated
            && bounded.offset_bytes == 0
            && bounded.output.len() <= 256
            && bounded.next_offset_bytes == Some(bounded.output.len())
    );
    let next_diff_page: GitDiffRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitDiff,
            json!({
                "path": "src/lib.rs",
                "offset_bytes": bounded.next_offset_bytes,
                "max_bytes": 256,
                "context_lines": 1
            }),
        )
        .await?;
    assert_eq!(next_diff_page.offset_bytes, bounded.output.len());
    assert!(!next_diff_page.output.is_empty());

    let range_stat: GitDiffRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitDiff,
            json!({ "base_ref": "HEAD~1..HEAD", "stat_only": true }),
        )
        .await?;
    assert_eq!(range_stat.base_ref.as_deref(), Some("HEAD~1..HEAD"));
    assert!(range_stat.stat_only && range_stat.output.contains("src/lib.rs"));

    verify_git_log_and_show_ops(&fx, &reviewer).await?;
    assert!(!marker.exists());
    fx.finish().await;
    Ok(())
}

async fn verify_git_log_and_show_ops(
    fx: &GitMcpFixture,
    reviewer: &McpPrincipal,
) -> Result<(), Box<dyn Error>> {
    let log: GitLogRes = fx
        .call_ok(
            reviewer,
            BoardTool::GitLog,
            json!({ "limit": 1, "stat": true }),
        )
        .await?;
    assert_eq!(
        (
            log.git_root.as_str(),
            log.scope_path.as_str(),
            log.rev.as_str(),
            log.limit
        ),
        ("", ".", "HEAD", Some(1))
    );
    assert!(
        log.truncated
            && log.offset_bytes == 0
            && log.next_offset_bytes.is_none()
            && log.output.contains("Second commit")
            && !log.output.contains("First commit")
    );

    let full_log: GitLogRes = fx.call_ok(reviewer, BoardTool::GitLog, json!({})).await?;
    assert_eq!(full_log.limit, None);
    assert!(!full_log.truncated);
    assert!(full_log.output.contains("First commit") && full_log.output.contains("Second commit"));

    let show_commit: GitShowRes = fx
        .call_ok(
            reviewer,
            BoardTool::GitShow,
            json!({ "rev": "HEAD", "stat_only": true }),
        )
        .await?;
    assert_eq!(
        (show_commit.git_root.as_str(), show_commit.rev.as_str()),
        ("", "HEAD")
    );
    assert!(show_commit.stat_only && !show_commit.file_content && !show_commit.truncated);
    assert!(show_commit.output.contains("Second commit"));

    let show_blob: GitShowRes = fx
        .call_ok(
            reviewer,
            BoardTool::GitShow,
            json!({ "rev": "HEAD~1", "path": "src/lib.rs", "file_content": true }),
        )
        .await?;
    assert!(show_blob.file_content && show_blob.output == "pub fn v() -> u32 { 1 }\n");
    Ok(())
}

#[tokio::test]
async fn git_tools_confine_subagent_to_subdir_and_detect_nested_repo() -> Result<(), Box<dyn Error>>
{
    let fx = GitMcpFixture::new("beamshift-git-mcp-confine").await?;
    let outside = fx.dir.0.join("outside");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), "OUTSIDE\n")?;

    fs::create_dir_all(fx.workspace.join("crates/server/src"))?;
    fs::create_dir_all(fx.workspace.join("crates/secret"))?;
    run_isolated_git(&fx.workspace, &["init"])?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub fn ok() {}\n",
    )?;
    fs::write(fx.workspace.join("crates/secret/key.txt"), "SECRET_KEY\n")?;
    run_isolated_git(&fx.workspace, &["add", "."])?;
    run_isolated_git(&fx.workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub fn ok() { /*2*/ }\n",
    )?;
    fs::write(fx.workspace.join("crates/secret/key.txt"), "SECRET_KEY_2\n")?;
    symlink(&outside, fx.workspace.join("crates/server/linked_out"))?;

    let scoped = fx.make_subagent_principal("crates/server", None)?;
    let status: GitStatusRes = fx.call_ok(&scoped, BoardTool::GitStatus, json!({})).await?;
    assert_eq!(status.workspace_subdir, "crates/server");
    assert_eq!(status.scope_path, "crates/server");
    assert!(
        status.output.contains("crates/server/src/lib.rs") && !status.output.contains("key.txt")
    );

    let diff: GitDiffRes = fx.call_ok(&scoped, BoardTool::GitDiff, json!({})).await?;
    assert!(
        diff.output.contains("crates/server/src/lib.rs") && !diff.output.contains("SECRET_KEY")
    );

    let show_ok: GitShowRes = fx
        .call_ok(
            &scoped,
            BoardTool::GitShow,
            json!({ "rev": "HEAD", "path": "src/lib.rs", "file_content": true }),
        )
        .await?;
    assert_eq!(
        (show_ok.scope_path.as_str(), show_ok.output.as_str()),
        ("crates/server/src/lib.rs", "pub fn ok() {}\n")
    );

    for (tool, args) in [
        (BoardTool::GitDiff, json!({ "path": "../secret/key.txt" })),
        (BoardTool::GitDiff, json!({ "path": "/etc/passwd" })),
        (BoardTool::GitDiff, json!({ "path": "linked_out" })),
        (
            BoardTool::GitShow,
            json!({ "rev": "HEAD:crates/secret/key.txt" }),
        ),
    ] {
        assert!(!fx.call_err(&scoped, tool, args).await?.is_empty());
    }

    let nested_fx = GitMcpFixture::new("beamshift-git-mcp-nested").await?;
    let nested_repo = nested_fx.workspace.join("packages/apps/app-alpha");
    fs::create_dir_all(nested_repo.join("src"))?;
    run_isolated_git(&nested_repo, &["init"])?;
    fs::write(
        nested_repo.join("src/main.rs"),
        "fn main() { println!(\"1\"); }\n",
    )?;
    run_isolated_git(&nested_repo, &["add", "src/main.rs"])?;
    run_isolated_git(
        &nested_repo,
        &["commit", "--no-gpg-sign", "-m", "Nested init"],
    )?;
    fs::write(
        nested_repo.join("src/main.rs"),
        "fn main() { println!(\"2\"); }\n",
    )?;

    let nested_rev = nested_fx.make_subagent_principal("packages/apps/app-alpha", None)?;
    let nested_diff: GitDiffRes = nested_fx
        .call_ok(&nested_rev, BoardTool::GitDiff, json!({}))
        .await?;
    assert_eq!(
        (
            nested_diff.git_root.as_str(),
            nested_diff.scope_path.as_str()
        ),
        ("packages/apps/app-alpha", ".")
    );
    assert!(nested_diff.output.contains("println!(\"2\")"));

    let parent_rev = nested_fx.make_subagent_principal("", None)?;
    let via_path: GitDiffRes = nested_fx
        .call_ok(
            &parent_rev,
            BoardTool::GitDiff,
            json!({ "path": "packages/apps/app-alpha/src/main.rs" }),
        )
        .await?;
    assert_eq!(
        (via_path.git_root.as_str(), via_path.scope_path.as_str()),
        ("packages/apps/app-alpha", "src/main.rs")
    );
    assert!(via_path.output.contains("println!(\"2\")"));

    fx.finish().await;
    nested_fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn git_tools_reject_flag_ref_range_and_pathspec_injection() -> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-inject").await?;
    run_isolated_git(&fx.workspace, &["init"])?;
    fs::write(fx.workspace.join("a.txt"), "a\n")?;
    run_isolated_git(&fx.workspace, &["add", "a.txt"])?;
    run_isolated_git(&fx.workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    let reviewer = fx.make_subagent_principal("", None)?;

    let rejected = [
        (
            BoardTool::GitDiff,
            json!({ "base_ref": "--output=/tmp/pwn" }),
        ),
        (BoardTool::GitDiff, json!({ "base_ref": "-u" })),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD --stat" })),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD:a.txt" })),
        (
            BoardTool::GitDiff,
            json!({ "staged": true, "base_ref": "HEAD" }),
        ),
        (BoardTool::GitDiff, json!({ "path": ":!a.txt" })),
        (BoardTool::GitDiff, json!({ "path": "-a.txt" })),
        (BoardTool::GitDiff, json!({ "max_bytes": 0 })),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD^!" })),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD^-" })),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD^@" })),
        (BoardTool::GitLog, json!({ "rev": "--all" })),
        (BoardTool::GitLog, json!({ "rev": "HEAD^!" })),
        (BoardTool::GitLog, json!({ "limit": 0 })),
        (BoardTool::GitShow, json!({ "rev": "HEAD~1..HEAD" })),
        (BoardTool::GitShow, json!({ "rev": "HEAD:a.txt" })),
        (BoardTool::GitShow, json!({ "rev": "HEAD^!" })),
        (BoardTool::GitShow, json!({ "file_content": true })),
        (
            BoardTool::GitShow,
            json!({ "file_content": true, "path": "a.txt", "stat_only": true }),
        ),
    ];
    for (tool, args) in rejected {
        assert!(
            !fx.call_err(&reviewer, tool, args.clone()).await?.is_empty(),
            "expected rejection for {} {args}",
            tool.as_str()
        );
    }
    fx.finish().await;
    Ok(())
}
