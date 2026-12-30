// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;
use std::fs;

use beamshift_skills::all_review_lenses;
use serde_json::json;

use crate::code_review::diff::inspect_workspace_diff;
use crate::code_review::prompt::{ReviewerPromptInputs, build_reviewer_prompt};
use crate::mcp_tools::BoardTool;
use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;

use super::fixture::{
    GitDiffRes, GitLogRes, GitMcpFixture, GitShowRes, run_isolated_git, run_isolated_git_stdout,
};

#[tokio::test]
async fn git_show_and_git_diff_reject_tree_and_blob_object_revisions() -> Result<(), Box<dyn Error>>
{
    let fx = GitMcpFixture::new("beamshift-git-mcp-obj-rev").await?;
    fs::create_dir_all(fx.workspace.join("crates/server/src"))?;
    fs::create_dir_all(fx.workspace.join("crates/secret"))?;
    run_isolated_git(&fx.workspace, &["init"])?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub fn ok() {}\n",
    )?;
    fs::write(
        fx.workspace.join("crates/secret/key.txt"),
        "OUT_OF_SCOPE_TOP_SECRET\n",
    )?;
    run_isolated_git(&fx.workspace, &["add", "."])?;
    run_isolated_git(&fx.workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;

    let secret_blob_oid =
        run_isolated_git_stdout(&fx.workspace, &["rev-parse", "HEAD:crates/secret/key.txt"])?;
    let root_tree_oid = run_isolated_git_stdout(&fx.workspace, &["rev-parse", "HEAD^{tree}"])?;

    let scoped = fx.make_subagent_principal("crates/server", None)?;
    for (tool, args) in [
        (BoardTool::GitShow, json!({ "rev": "HEAD^{tree}" })),
        (BoardTool::GitShow, json!({ "rev": root_tree_oid })),
        (BoardTool::GitShow, json!({ "rev": secret_blob_oid })),
        (
            BoardTool::GitShow,
            json!({ "rev": "HEAD^{tree}", "path": "src/lib.rs", "file_content": true }),
        ),
        (
            BoardTool::GitShow,
            json!({ "rev": secret_blob_oid, "path": "src/lib.rs", "file_content": true }),
        ),
        (BoardTool::GitDiff, json!({ "base_ref": "HEAD^{tree}" })),
        (BoardTool::GitDiff, json!({ "base_ref": root_tree_oid })),
        (BoardTool::GitDiff, json!({ "base_ref": secret_blob_oid })),
        (
            BoardTool::GitDiff,
            json!({ "base_ref": format!("{secret_blob_oid}..HEAD") }),
        ),
        (BoardTool::GitLog, json!({ "rev": "HEAD^{tree}" })),
        (BoardTool::GitLog, json!({ "rev": secret_blob_oid })),
    ] {
        let err = fx.call_err(&scoped, tool, args.clone()).await?;
        assert!(
            !err.is_empty(),
            "expected rejection for {} {args}",
            tool.as_str()
        );
        assert!(!err.contains("OUT_OF_SCOPE_TOP_SECRET"));
    }

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn confined_subagent_prompt_touched_path_resolves_directly_in_git_diff_and_show()
-> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-prompt-align").await?;
    fs::create_dir_all(fx.workspace.join("crates/server/src"))?;
    run_isolated_git(&fx.workspace, &["init"])?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub fn version() -> u32 { 1 }\n",
    )?;
    run_isolated_git(&fx.workspace, &["add", "."])?;
    run_isolated_git(&fx.workspace, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub fn version() -> u32 { 2 }\n",
    )?;

    let snapshot = inspect_workspace_diff(&fx.workspace, "crates/server", None)?;
    let lens = all_review_lenses()
        .first()
        .ok_or("expected at least one review lens")?;
    let built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens,
        selection_reason: "always active",
        language_skills: &[],
        diff: &snapshot,
        board_task: None,
        author_model: None,
        author_model_guidance: &[],
        focus: None,
        author_summary: None,
        previous_findings: None,
    });
    let touched_path = extract_first_touched_file(&built.user_prompt)
        .ok_or("expected touched file entry in reviewer prompt")?;
    assert_eq!(touched_path, "src/lib.rs");

    let scoped = fx.make_subagent_principal("crates/server", None)?;
    let diff: GitDiffRes = fx
        .call_ok(&scoped, BoardTool::GitDiff, json!({ "path": touched_path }))
        .await?;
    assert!(diff.output.contains("+pub fn version() -> u32 { 2 }"));

    let show: GitShowRes = fx
        .call_ok(
            &scoped,
            BoardTool::GitShow,
            json!({ "rev": "HEAD", "path": touched_path, "file_content": true }),
        )
        .await?;
    assert_eq!(show.output, "pub fn version() -> u32 { 1 }\n");

    let nested_fx = GitMcpFixture::new("beamshift-git-mcp-nested-prompt").await?;
    let nested_repo = nested_fx.workspace.join("packages/apps/app-alpha");
    fs::create_dir_all(nested_repo.join("src"))?;
    run_isolated_git(&nested_repo, &["init"])?;
    fs::write(
        nested_repo.join("src/lib.rs"),
        "pub fn nested() -> u32 { 1 }\n",
    )?;
    run_isolated_git(&nested_repo, &["add", "."])?;
    run_isolated_git(&nested_repo, &["commit", "--no-gpg-sign", "-m", "Init"])?;
    fs::write(
        nested_repo.join("src/lib.rs"),
        "pub fn nested() -> u32 { 7 }\n",
    )?;

    let nested_snap =
        inspect_workspace_diff(&nested_fx.workspace, "packages/apps/app-alpha/src", None)?;
    let nested_built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens,
        selection_reason: "always active",
        language_skills: &[],
        diff: &nested_snap,
        board_task: None,
        author_model: None,
        author_model_guidance: &[],
        focus: None,
        author_summary: None,
        previous_findings: None,
    });
    let nested_touched = extract_first_touched_file(&nested_built.user_prompt)
        .ok_or("expected touched file entry in nested reviewer prompt")?;
    assert_eq!(nested_touched, "lib.rs");

    let nested_scoped = nested_fx.make_subagent_principal("packages/apps/app-alpha/src", None)?;
    let nested_diff: GitDiffRes = nested_fx
        .call_ok(
            &nested_scoped,
            BoardTool::GitDiff,
            json!({ "path": nested_touched }),
        )
        .await?;
    assert!(nested_diff.output.contains("+pub fn nested() -> u32 { 7 }"));

    fx.finish().await;
    nested_fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn git_tools_paginate_large_utf8_and_invalid_utf8_without_exceeding_max_bytes()
-> Result<(), Box<dyn Error>> {
    let fx = GitMcpFixture::new("beamshift-git-mcp-paginate").await?;
    run_isolated_git(&fx.workspace, &["init"])?;

    let mut large_utf8 = String::new();
    let mut line_idx = 0_usize;
    while large_utf8.len() <= MAX_MCP_TEXT_BYTES + 1024 {
        writeln!(large_utf8, "line-{line_idx:05}-🚀-é-end")?;
        line_idx += 1;
    }
    large_utf8.push_str("trailing-blank-lines\n\n  \n");
    assert!(large_utf8.len() > MAX_MCP_TEXT_BYTES);
    fs::write(fx.workspace.join("large.txt"), &large_utf8)?;

    let raw_invalid_utf8: Vec<u8> = b"ab\xff\xfe\xF0\x9F\x9A\x80cd\xff\n".to_vec();
    fs::write(fx.workspace.join("lossy.bin"), &raw_invalid_utf8)?;

    run_isolated_git(&fx.workspace, &["add", "."])?;
    run_isolated_git(
        &fx.workspace,
        &["commit", "--no-gpg-sign", "-m", "Add files"],
    )?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let (assembled, pages) =
        collect_all_git_show_pages(&fx, &reviewer, "large.txt", None, MAX_MCP_TEXT_BYTES).await?;
    assert!(pages >= 2);
    assert_eq!(assembled, large_utf8);

    let at_eof: GitShowRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitShow,
            json!({
                "rev": "HEAD",
                "path": "large.txt",
                "file_content": true,
                "offset_bytes": large_utf8.len()
            }),
        )
        .await?;
    assert!(at_eof.output.is_empty() && !at_eof.truncated && at_eof.next_offset_bytes.is_none());

    let past_eof_err = fx
        .call_err(
            &reviewer,
            BoardTool::GitShow,
            json!({
                "rev": "HEAD",
                "path": "large.txt",
                "file_content": true,
                "offset_bytes": large_utf8.len() + 10
            }),
        )
        .await?;
    assert!(past_eof_err.contains("offset_bytes"));

    let (lossy_assembled, _) =
        collect_all_git_show_pages(&fx, &reviewer, "lossy.bin", Some(5), 5).await?;
    assert_eq!(
        lossy_assembled,
        String::from_utf8_lossy(&raw_invalid_utf8).as_ref()
    );

    let big_ctx_diff: GitDiffRes = fx
        .call_ok(
            &reviewer,
            BoardTool::GitDiff,
            json!({ "context_lines": 25 }),
        )
        .await?;
    assert!(!big_ctx_diff.truncated);

    let big_limit_log: GitLogRes = fx
        .call_ok(&reviewer, BoardTool::GitLog, json!({ "limit": 150 }))
        .await?;
    assert_eq!(big_limit_log.limit, Some(150));
    assert!(!big_limit_log.truncated);

    fx.finish().await;
    Ok(())
}

async fn collect_all_git_show_pages(
    fx: &GitMcpFixture,
    principal: &beamshift_core::mcp_auth::McpPrincipal,
    path: &str,
    max_bytes_arg: Option<usize>,
    max_bytes_limit: usize,
) -> Result<(String, usize), Box<dyn Error>> {
    let mut assembled = String::new();
    let mut offset = 0_usize;
    let mut pages = 0_usize;
    loop {
        let args = match max_bytes_arg {
            Some(max_bytes) => json!({
                "rev": "HEAD",
                "path": path,
                "file_content": true,
                "offset_bytes": offset,
                "max_bytes": max_bytes
            }),
            None => json!({
                "rev": "HEAD",
                "path": path,
                "file_content": true,
                "offset_bytes": offset
            }),
        };
        let page: GitShowRes = fx.call_ok(principal, BoardTool::GitShow, args).await?;
        assert_eq!(page.offset_bytes, offset);
        assert!(page.output.len() <= max_bytes_limit);
        assembled.push_str(&page.output);
        pages += 1;
        if let Some(next) = page.next_offset_bytes {
            assert!(page.truncated);
            assert!(next > offset);
            offset = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    Ok((assembled, pages))
}

fn extract_first_touched_file(prompt: &str) -> Option<&str> {
    let (_, after_heading) = prompt.split_once("## Touched Files")?;
    for line in after_heading.lines() {
        let trimmed = line.trim();
        if let Some(inner) = trimmed
            .strip_prefix("- `")
            .and_then(|rest| rest.strip_suffix('`'))
        {
            return Some(inner);
        }
    }
    None
}
