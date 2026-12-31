// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;

use serde_json::json;

use crate::mcp_tools::BoardTool;

use super::fixture::{FsGlobRes, FsGrepRes, FsListDirRes, FsMcpFixture};

#[tokio::test]
async fn fs_tools_confine_to_workspace_subdir_and_reject_traversal_and_symlinks()
-> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-confine").await?;
    let outside = fx.dir.0.join("outside");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), "OUTSIDE_SECRET_TOKEN\n")?;

    fs::create_dir_all(fx.workspace.join("crates/server/src"))?;
    fs::create_dir_all(fx.workspace.join("crates/secret"))?;
    fs::create_dir_all(fx.workspace.join("crates/server/.git"))?;
    fs::write(
        fx.workspace.join("crates/server/src/lib.rs"),
        "pub const VISIBLE: &str = \"ok\";\n",
    )?;
    fs::write(
        fx.workspace.join("crates/secret/key.txt"),
        "SIBLING_SECRET_TOKEN\n",
    )?;
    fs::write(
        fx.workspace.join("crates/server/.git/config"),
        "GIT_INTERNAL_TOKEN\n",
    )?;
    symlink(&outside, fx.workspace.join("crates/server/linked_dir"))?;
    symlink(
        outside.join("secret.txt"),
        fx.workspace.join("crates/server/linked_file.txt"),
    )?;

    let scoped = fx.make_subagent_principal("crates/server", None)?;
    let listed: FsListDirRes = fx
        .call_ok(
            &scoped,
            BoardTool::FsListDir,
            json!({ "max_depth": 3, "include_hidden": true }),
        )
        .await?;
    assert_eq!(listed.workspace_subdir, "crates/server");
    let listed_paths: Vec<&str> = listed.entries.iter().map(|e| e.path.as_str()).collect();
    assert!(listed_paths.contains(&"src/lib.rs"));
    assert!(listed_paths.contains(&"linked_dir"));
    assert!(listed_paths.contains(&"linked_file.txt"));
    assert!(!listed_paths.iter().any(|p| p.contains("secret")));
    assert!(!listed_paths.iter().any(|p| p.contains(".git")));

    let globbed: FsGlobRes = fx
        .call_ok(
            &scoped,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*", "include_hidden": true }),
        )
        .await?;
    assert_eq!(globbed.workspace_subdir, "crates/server");
    assert_eq!(globbed.matches, vec!["src/lib.rs"]);

    let grepped: FsGrepRes = fx
        .call_ok(
            &scoped,
            BoardTool::FsGrep,
            json!({ "pattern": "SECRET_TOKEN", "include_hidden": true }),
        )
        .await?;
    assert_eq!(grepped.workspace_subdir, "crates/server");
    assert!(grepped.matches.is_empty());

    let git_grep: FsGrepRes = fx
        .call_ok(
            &scoped,
            BoardTool::FsGrep,
            json!({ "pattern": "GIT_INTERNAL_TOKEN", "include_hidden": true }),
        )
        .await?;
    assert!(git_grep.matches.is_empty());

    let host_root_str = fx.workspace.to_string_lossy().into_owned();
    let rejected = [
        (BoardTool::FsListDir, json!({ "path": "../secret" })),
        (BoardTool::FsListDir, json!({ "path": "/etc" })),
        (BoardTool::FsListDir, json!({ "path": "linked_dir" })),
        (BoardTool::FsListDir, json!({ "path": ".git" })),
        (BoardTool::FsGlob, json!({ "pattern": "../*.txt" })),
        (BoardTool::FsGlob, json!({ "pattern": "/etc/*" })),
        (
            BoardTool::FsGlob,
            json!({ "pattern": "**/*", "path": "linked_dir" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "OUTSIDE", "path": "linked_file.txt" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "OUTSIDE", "path": "linked_dir/secret.txt" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "GIT", "path": ".git/config" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "a", "path": "../secret/key.txt" }),
        ),
        (BoardTool::FsListDir, json!({ "path": "does_not_exist" })),
    ];
    for (tool, args) in rejected {
        let err = fx.call_err(&scoped, tool, args.clone()).await?;
        assert!(
            !err.is_empty(),
            "expected error for {} {args}",
            tool.as_str()
        );
        assert!(
            !err.contains(&host_root_str),
            "host path leaked in error for {} {args}: {err}",
            tool.as_str()
        );
    }

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_tools_enforce_argument_regex_output_and_depth_bounds() -> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-bounds").await?;
    let mut deep_dir = fx.workspace.clone();
    for idx in 0..70 {
        deep_dir = deep_dir.join(format!("d{idx:02}"));
    }
    fs::create_dir_all(&deep_dir)?;
    fs::write(deep_dir.join("leaf.txt"), "too deep\n")?;
    fs::write(fx.workspace.join("top.txt"), "x".repeat(4000))?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let glob_deep: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*.txt" }),
        )
        .await?;
    assert!(glob_deep.matches.contains(&String::from("top.txt")));
    assert!(!glob_deep.matches.iter().any(|p| p.ends_with("leaf.txt")));
    assert!(glob_deep.truncated);

    let grep_deep: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "pattern": "too deep" }),
        )
        .await?;
    assert!(grep_deep.matches.is_empty());
    assert!(grep_deep.truncated);

    let long_line: FsGrepRes = fx
        .call_ok(&reviewer, BoardTool::FsGrep, json!({ "pattern": "xxx" }))
        .await?;
    assert_eq!(long_line.matches.len(), 1);
    assert!(long_line.matches[0].line.ends_with("..."));
    assert!(long_line.matches[0].line.len() <= 2051);

    let invalid_cases = [
        (BoardTool::FsListDir, json!({ "max_depth": 0 })),
        (BoardTool::FsListDir, json!({ "max_depth": 6 })),
        (BoardTool::FsListDir, json!({ "max_entries": 0 })),
        (BoardTool::FsListDir, json!({ "max_entries": 1001 })),
        (BoardTool::FsListDir, json!({ "max_bytes": 0 })),
        (BoardTool::FsListDir, json!({ "max_bytes": 1 })),
        (BoardTool::FsGlob, json!({ "pattern": "" })),
        (
            BoardTool::FsGlob,
            json!({ "pattern": "*.rs", "max_results": 0 }),
        ),
        (BoardTool::FsGrep, json!({ "pattern": "" })),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "[unclosed", "regex": true }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "(a{1000}){1000}", "regex": true }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "pattern": "x", "max_matches": 0 }),
        ),
        (BoardTool::FsGrep, json!({ "pattern": "x", "max_bytes": 1 })),
    ];
    for (tool, args) in invalid_cases {
        let err = fx.call_err(&reviewer, tool, args.clone()).await?;
        assert!(
            !err.is_empty(),
            "expected error for {} {args}",
            tool.as_str()
        );
    }

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_gitignore_respects_root_and_nested_negation_rules() -> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-ignore").await?;
    fs::create_dir_all(fx.workspace.join("sub/nested"))?;
    fs::write(fx.workspace.join(".gitignore"), "/root_only.txt\n*.tmp\n")?;
    fs::write(fx.workspace.join("root_only.txt"), "ignored at root\n")?;
    fs::write(fx.workspace.join("sub/root_only.txt"), "kept in sub\n")?;
    fs::write(fx.workspace.join("sub/.gitignore"), "!important.tmp\n")?;
    fs::write(fx.workspace.join("sub/drop.tmp"), "dropped\n")?;
    fs::write(fx.workspace.join("sub/important.tmp"), "kept\n")?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let globbed: FsGlobRes = fx
        .call_ok(&reviewer, BoardTool::FsGlob, json!({ "pattern": "**/*" }))
        .await?;
    assert_eq!(
        globbed.matches,
        vec!["sub/important.tmp", "sub/root_only.txt"]
    );

    let sub_scoped = fx.make_subagent_principal("sub", None)?;
    let sub_glob: FsGlobRes = fx
        .call_ok(&sub_scoped, BoardTool::FsGlob, json!({ "pattern": "**/*" }))
        .await?;
    assert_eq!(sub_glob.matches, vec!["important.tmp", "root_only.txt"]);

    fx.finish().await;
    Ok(())
}
