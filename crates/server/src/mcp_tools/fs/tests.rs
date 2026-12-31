// SPDX-License-Identifier: AGPL-3.0-only

mod fixture;
mod polish_tests;
mod security_tests;
mod unit_tests;

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;

use beamshift_core::mcp_auth::McpPermission;
use serde_json::json;

use crate::mcp_tools::{BoardTool, list_tools};

use fixture::{FsGlobRes, FsGrepRes, FsListDirRes, FsMcpFixture};

#[tokio::test]
async fn fs_tools_require_files_read_permission_and_fail_closed() -> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-perm").await?;
    fs::write(fx.workspace.join("a.rs"), "fn a() {}\n")?;
    let no_files = fx.make_subagent_principal(
        "",
        Some(BTreeSet::from([
            McpPermission::BoardTasksRead,
            McpPermission::GitRead,
        ])),
    )?;
    let visible: Vec<&str> = list_tools(&no_files).into_iter().map(|t| t.name).collect();
    for tool in [BoardTool::FsListDir, BoardTool::FsGlob, BoardTool::FsGrep] {
        assert!(!visible.contains(&tool.as_str()));
        let err = fx.call_err(&no_files, tool, json!({})).await?;
        assert!(err.contains("Permission denied"));
    }
    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_list_dir_respects_depth_hidden_gitignore_and_pagination() -> Result<(), Box<dyn Error>>
{
    let fx = FsMcpFixture::new("beamshift-fs-mcp-list").await?;
    fs::create_dir_all(fx.workspace.join("src/nested"))?;
    fs::create_dir_all(fx.workspace.join("target/debug"))?;
    fs::create_dir_all(fx.workspace.join(".git/objects"))?;
    fs::create_dir_all(fx.workspace.join(".config"))?;
    fs::write(
        fx.workspace.join(".gitignore"),
        "# comment\ntarget/\n*.log\n!keep.log\n",
    )?;
    fs::write(fx.workspace.join("Cargo.toml"), "[package]\n")?;
    fs::write(fx.workspace.join("debug.log"), "ignored\n")?;
    fs::write(fx.workspace.join("keep.log"), "kept\n")?;
    fs::write(fx.workspace.join(".env.example"), "K=V\n")?;
    fs::write(fx.workspace.join(".config/settings.toml"), "a=1\n")?;
    fs::write(fx.workspace.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::write(fx.workspace.join("src/lib.rs"), "pub fn lib() {}\n")?;
    fs::write(fx.workspace.join("src/nested/mod.rs"), "pub fn m() {}\n")?;
    fs::write(fx.workspace.join("target/debug/bin"), "binary")?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let top: FsListDirRes = fx
        .call_ok(&reviewer, BoardTool::FsListDir, json!({}))
        .await?;
    assert_eq!(top.scope_path, ".");
    assert!(!top.truncated && top.next_offset.is_none());
    let top_paths: Vec<&str> = top.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(top_paths, vec!["Cargo.toml", "keep.log", "src"]);
    assert_eq!(top.entries[0].kind, "file");
    assert!(top.entries[0].size_bytes.is_some());
    assert_eq!(top.entries[2].kind, "dir");
    assert!(top.entries[2].size_bytes.is_none());

    let deep: FsListDirRes = fx
        .call_ok(&reviewer, BoardTool::FsListDir, json!({ "max_depth": 3 }))
        .await?;
    let deep_paths: Vec<&str> = deep.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        deep_paths,
        vec![
            "Cargo.toml",
            "keep.log",
            "src",
            "src/lib.rs",
            "src/nested",
            "src/nested/mod.rs",
        ]
    );

    let with_hidden_no_ignore: FsListDirRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsListDir,
            json!({
                "include_hidden": true,
                "respect_gitignore": false,
                "max_depth": 1
            }),
        )
        .await?;
    let all_top: Vec<&str> = with_hidden_no_ignore
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .collect();
    assert!(all_top.contains(&".config"));
    assert!(all_top.contains(&".env.example"));
    assert!(all_top.contains(&".gitignore"));
    assert!(all_top.contains(&"debug.log"));
    assert!(all_top.contains(&"target"));
    assert!(!all_top.contains(&".git"));

    let page1: FsListDirRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsListDir,
            json!({ "max_depth": 3, "max_entries": 2 }),
        )
        .await?;
    assert!(page1.truncated);
    assert_eq!(page1.offset, 0);
    assert_eq!(page1.next_offset, Some(2));
    assert_eq!(page1.entries.len(), 2);

    let page2: FsListDirRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsListDir,
            json!({ "max_depth": 3, "max_entries": 4, "offset": 2 }),
        )
        .await?;
    assert!(!page2.truncated);
    assert_eq!(page2.next_offset, None);
    let mut combined: Vec<String> = page1.entries.into_iter().map(|e| e.path).collect();
    combined.extend(page2.entries.into_iter().map(|e| e.path));
    assert_eq!(combined, deep_paths);

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_glob_matches_recursive_braces_subdirs_and_bounds_results() -> Result<(), Box<dyn Error>>
{
    let fx = FsMcpFixture::new("beamshift-fs-mcp-glob").await?;
    fs::create_dir_all(fx.workspace.join("crates/core/src"))?;
    fs::create_dir_all(fx.workspace.join("crates/server/src"))?;
    fs::create_dir_all(fx.workspace.join("crates/web/src"))?;
    fs::create_dir_all(fx.workspace.join("dist"))?;
    fs::write(fx.workspace.join(".gitignore"), "dist/\n")?;
    fs::write(fx.workspace.join("lib.rs"), "")?;
    fs::write(fx.workspace.join("crates/core/src/lib.rs"), "")?;
    fs::write(fx.workspace.join("crates/server/src/main.rs"), "")?;
    fs::write(fx.workspace.join("crates/web/src/app.ts"), "")?;
    fs::write(fx.workspace.join("dist/bundle.rs"), "")?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let all_rs: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*.rs" }),
        )
        .await?;
    assert_eq!(all_rs.pattern, "**/*.rs");
    assert_eq!(
        all_rs.matches,
        vec![
            "crates/core/src/lib.rs",
            "crates/server/src/main.rs",
            "lib.rs"
        ]
    );
    assert!(!all_rs.truncated);

    let braces: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "crates/{core,web}/src/*.{rs,ts}" }),
        )
        .await?;
    assert_eq!(
        braces.matches,
        vec!["crates/core/src/lib.rs", "crates/web/src/app.ts"]
    );

    let scoped_path: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "path": "crates/server", "pattern": "**/*.rs" }),
        )
        .await?;
    assert_eq!(scoped_path.scope_path, "crates/server");
    assert_eq!(scoped_path.matches, vec!["crates/server/src/main.rs"]);

    let capped: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*.rs", "max_results": 2 }),
        )
        .await?;
    assert!(capped.truncated);
    assert_eq!(capped.matches.len(), 2);

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_grep_searches_literal_regex_single_file_and_skips_binary_and_large_files()
-> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-grep").await?;
    fs::create_dir_all(fx.workspace.join("src"))?;
    fs::write(
        fx.workspace.join("src/a.rs"),
        "fn alpha_one() {}\nfn Beta_Two() {}\nfn literal_dot_a.b() {}\n",
    )?;
    fs::write(
        fx.workspace.join("src/b.txt"),
        "alpha_one in text\nother line\n",
    )?;
    fs::write(fx.workspace.join("src/bin.dat"), b"alpha_one\0binary\n")?;
    fs::write(fx.workspace.join("src/huge.rs"), "a".repeat(1_100_000))?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let lit: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "pattern": "a.b", "glob": "*.rs" }),
        )
        .await?;
    assert!(!lit.regex && !lit.truncated);
    assert_eq!(lit.pattern, "a.b");
    assert_eq!(lit.matches.len(), 1);
    assert_eq!(lit.matches[0].path, "src/a.rs");
    assert_eq!(lit.matches[0].line_number, 3);
    assert_eq!(lit.skipped_large_files, 1);

    let re_ci: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({
                "pattern": "beta_[a-z]+",
                "regex": true,
                "case_insensitive": true
            }),
        )
        .await?;
    assert!(re_ci.regex);
    assert_eq!(re_ci.matches.len(), 1);
    assert_eq!(re_ci.matches[0].line_number, 2);
    assert_eq!(re_ci.skipped_binary_files, 1);
    assert_eq!(re_ci.skipped_large_files, 1);

    let single_file: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "path": "src/b.txt", "pattern": "alpha_one" }),
        )
        .await?;
    assert_eq!(single_file.scope_path, "src/b.txt");
    assert_eq!(single_file.files_searched, 1);
    assert_eq!(single_file.matches.len(), 1);
    assert_eq!(single_file.matches[0].path, "src/b.txt");

    let bounded: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "pattern": "alpha_one", "max_matches": 1 }),
        )
        .await?;
    assert!(bounded.truncated);
    assert_eq!(bounded.matches.len(), 1);

    fx.finish().await;
    Ok(())
}
