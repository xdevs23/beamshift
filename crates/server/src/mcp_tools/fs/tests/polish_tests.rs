// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use serde_json::json;

use crate::mcp_tools::BoardTool;

use super::fixture::{FsGlobRes, FsGrepRes, FsListDirRes, FsMcpFixture};

struct RestoreModeGuard {
    path: PathBuf,
    mode: u32,
}

impl Drop for RestoreModeGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode)) {
            tracing::warn!(path = %self.path.display(), %err, "failed to restore permissions");
        }
    }
}

#[tokio::test]
async fn workspace_subdir_containing_dot_git_is_rejected_without_leaking_host_path()
-> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-git-subdir").await?;
    fs::create_dir_all(fx.workspace.join(".git/objects"))?;
    fs::create_dir_all(fx.workspace.join("sub/.git"))?;
    fs::write(fx.workspace.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::write(fx.workspace.join("sub/.git/config"), "secret\n")?;

    let host_root = fx.workspace.to_string_lossy().into_owned();
    for subdir in [".git", ".git/objects", "sub/.git"] {
        let principal = fx.make_subagent_principal(subdir, None)?;
        for (tool, args) in [
            (BoardTool::FsListDir, json!({})),
            (BoardTool::FsGlob, json!({ "pattern": "**/*" })),
            (BoardTool::FsGrep, json!({ "pattern": "ref" })),
        ] {
            let err = fx.call_err(&principal, tool, args).await?;
            assert!(
                err.contains("not accessible"),
                "expected forbidden error for subdir '{subdir}' on {}, got: {err}",
                tool.as_str()
            );
            assert!(
                !err.contains(&host_root),
                "host path leaked for subdir '{subdir}': {err}"
            );
        }
    }

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn gitignore_handles_large_file_line_boundary_and_non_utf8_comments()
-> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-gitignore-edge").await?;
    let mut big_ignore = Vec::from(&b"# latin1 comment: caf\xe9\nignored_early.tmp\n"[..]);
    let filler = b"# padding comment line for size limit check\n";
    while big_ignore.len() + filler.len() < 65_534 {
        big_ignore.extend_from_slice(filler);
    }
    while big_ignore.len() < 65_534 {
        big_ignore.push(b'#');
    }
    big_ignore.extend_from_slice(b"\n*.log\n");
    assert!(big_ignore.len() > 65_536);
    assert_eq!(big_ignore[65_534], b'\n');
    assert_eq!(big_ignore[65_535], b'*');
    assert_eq!(big_ignore[65_536], b'.');

    fs::write(fx.workspace.join(".gitignore"), &big_ignore)?;
    fs::write(fx.workspace.join("ignored_early.tmp"), "ignored\n")?;
    fs::write(fx.workspace.join("keep.rs"), "fn main() {}\n")?;
    fs::write(fx.workspace.join("tail.log"), "after limit\n")?;

    let reviewer = fx.make_subagent_principal("", None)?;
    let globbed: FsGlobRes = fx
        .call_ok(&reviewer, BoardTool::FsGlob, json!({ "pattern": "*" }))
        .await?;
    assert!(globbed.matches.contains(&String::from("keep.rs")));
    assert!(globbed.matches.contains(&String::from("tail.log")));
    assert!(!globbed.matches.contains(&String::from("ignored_early.tmp")));
    assert!(globbed.outcome.gitignore_warnings >= 1);

    let nested_brace_err = fx
        .call_err(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*.{ts,{js,jsx}}" }),
        )
        .await?;
    assert!(nested_brace_err.contains("nested brace"));

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fs_glob_and_fs_grep_support_deterministic_offset_pagination() -> Result<(), Box<dyn Error>>
{
    let fx = FsMcpFixture::new("beamshift-fs-mcp-page").await?;
    fs::create_dir_all(fx.workspace.join("src"))?;
    for idx in 1..=5 {
        fs::write(
            fx.workspace.join(format!("src/f{idx}.rs")),
            format!("needle_{idx}_a\nneedle_{idx}_b\n"),
        )?;
    }

    let reviewer = fx.make_subagent_principal("", None)?;
    let mut collected_glob = Vec::new();
    let mut offset = 0_usize;
    loop {
        let page: FsGlobRes = fx
            .call_ok(
                &reviewer,
                BoardTool::FsGlob,
                json!({ "pattern": "src/*.rs", "max_results": 2, "offset": offset }),
            )
            .await?;
        assert_eq!(page.offset, offset);
        collected_glob.extend(page.matches);
        if let Some(next) = page.next_offset {
            assert!(page.truncated);
            offset = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    assert_eq!(
        collected_glob,
        vec![
            "src/f1.rs",
            "src/f2.rs",
            "src/f3.rs",
            "src/f4.rs",
            "src/f5.rs"
        ]
    );

    let mut collected_grep = Vec::new();
    let mut grep_offset = 0_usize;
    loop {
        let page: FsGrepRes = fx
            .call_ok(
                &reviewer,
                BoardTool::FsGrep,
                json!({ "pattern": "needle_", "max_matches": 3, "offset": grep_offset }),
            )
            .await?;
        assert_eq!(page.offset, grep_offset);
        collected_grep.extend(page.matches.into_iter().map(|m| m.line));
        if let Some(next) = page.next_offset {
            assert!(page.truncated);
            grep_offset = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    assert_eq!(collected_grep.len(), 10);
    assert_eq!(collected_grep[0], "needle_1_a");
    assert_eq!(collected_grep[9], "needle_5_b");

    let single_page1: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "path": "src/f1.rs", "pattern": "needle_", "max_matches": 1 }),
        )
        .await?;
    assert!(single_page1.truncated);
    assert_eq!(single_page1.next_offset, Some(1));
    assert_eq!(single_page1.matches[0].line, "needle_1_a");

    let single_page2: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "path": "src/f1.rs", "pattern": "needle_", "max_matches": 1, "offset": 1 }),
        )
        .await?;
    assert!(!single_page2.truncated);
    assert_eq!(single_page2.next_offset, None);
    assert_eq!(single_page2.matches[0].line, "needle_1_b");

    let byte_page1: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "src/*.rs", "max_bytes": 30 }),
        )
        .await?;
    assert!(byte_page1.truncated);
    assert_eq!(byte_page1.matches, vec!["src/f1.rs", "src/f2.rs"]);
    assert_eq!(byte_page1.next_offset, Some(2));

    let byte_page2: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "src/*.rs", "max_bytes": 30, "offset": 2 }),
        )
        .await?;
    assert!(byte_page2.truncated);
    assert_eq!(byte_page2.matches, vec!["src/f3.rs", "src/f4.rs"]);
    assert_eq!(byte_page2.next_offset, Some(4));

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn explicit_ignored_paths_require_respect_gitignore_false_and_multiline_grep_is_rejected()
-> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-explicit-ignore").await?;
    fs::create_dir_all(fx.workspace.join("target/debug"))?;
    fs::write(
        fx.workspace.join(".gitignore"),
        "target/\n*.log\n!keep.log\n",
    )?;
    fs::write(fx.workspace.join("target/debug/out.txt"), "secret_build\n")?;
    fs::write(fx.workspace.join("debug.log"), "secret_log\n")?;
    fs::write(fx.workspace.join("keep.log"), "visible_log\n")?;

    let reviewer = fx.make_subagent_principal("", None)?;
    for (tool, args) in [
        (BoardTool::FsListDir, json!({ "path": "target" })),
        (BoardTool::FsListDir, json!({ "path": "target/debug" })),
        (
            BoardTool::FsGlob,
            json!({ "path": "target", "pattern": "**/*" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "path": "target/debug/out.txt", "pattern": "secret" }),
        ),
        (
            BoardTool::FsGrep,
            json!({ "path": "debug.log", "pattern": "secret" }),
        ),
    ] {
        let err = fx.call_err(&reviewer, tool, args).await?;
        assert!(
            err.contains("ignored by .gitignore") && err.contains("respect_gitignore=false"),
            "unexpected error for {}: {err}",
            tool.as_str()
        );
    }

    let kept: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({ "path": "keep.log", "pattern": "visible_log" }),
        )
        .await?;
    assert_eq!(kept.matches.len(), 1);

    let overridden: FsGrepRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGrep,
            json!({
                "path": "target/debug/out.txt",
                "pattern": "secret_build",
                "respect_gitignore": false
            }),
        )
        .await?;
    assert_eq!(overridden.matches.len(), 1);

    for (pattern, is_regex) in [("a\nb", false), ("a\rb", false), ("a\nb", true)] {
        let err = fx
            .call_err(
                &reviewer,
                BoardTool::FsGrep,
                json!({ "pattern": pattern, "regex": is_regex }),
            )
            .await?;
        assert!(err.contains("single lines"));
    }

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn tools_report_skipped_non_utf8_and_unreadable_entries() -> Result<(), Box<dyn Error>> {
    let fx = FsMcpFixture::new("beamshift-fs-mcp-omissions").await?;
    fs::write(fx.workspace.join("good.txt"), "needle\n")?;
    fs::write(
        fx.workspace.join(OsStr::from_bytes(b"bad_\xff_name.txt")),
        "needle\n",
    )?;
    let locked_dir = fx.workspace.join("locked_dir");
    fs::create_dir_all(&locked_dir)?;
    fs::write(locked_dir.join("inside.txt"), "needle\n")?;
    let locked_file = fx.workspace.join("locked.txt");
    fs::write(&locked_file, "needle\n")?;

    fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000))?;
    let dir_guard = RestoreModeGuard {
        path: locked_dir.clone(),
        mode: 0o755,
    };
    fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o000))?;
    let file_guard = RestoreModeGuard {
        path: locked_file.clone(),
        mode: 0o644,
    };

    let dac_enforced = matches!(
        fs::read_dir(&locked_dir),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied
    );

    let reviewer = fx.make_subagent_principal("", None)?;
    let listed: FsListDirRes = fx
        .call_ok(&reviewer, BoardTool::FsListDir, json!({ "max_depth": 2 }))
        .await?;
    assert_eq!(listed.outcome.skipped_non_utf8, 1);
    assert!(!listed.outcome.timed_out && !listed.outcome.hit_visit_cap);
    assert_eq!(listed.outcome.gitignore_warnings, 0);
    if dac_enforced {
        assert_eq!(listed.outcome.skipped_unreadable, 1);
    }

    let globbed: FsGlobRes = fx
        .call_ok(
            &reviewer,
            BoardTool::FsGlob,
            json!({ "pattern": "**/*.txt" }),
        )
        .await?;
    assert_eq!(globbed.outcome.skipped_non_utf8, 1);
    assert!(!globbed.outcome.timed_out && !globbed.outcome.hit_visit_cap);
    assert_eq!(globbed.outcome.gitignore_warnings, 0);
    if dac_enforced {
        assert_eq!(globbed.outcome.skipped_unreadable, 1);
    }

    let grepped: FsGrepRes = fx
        .call_ok(&reviewer, BoardTool::FsGrep, json!({ "pattern": "needle" }))
        .await?;
    assert_eq!(grepped.outcome.skipped_non_utf8, 1);
    assert!(!grepped.outcome.timed_out && !grepped.outcome.hit_visit_cap);
    assert_eq!(grepped.outcome.gitignore_warnings, 0);
    if dac_enforced {
        assert_eq!(grepped.outcome.skipped_unreadable, 2);
    }

    drop(file_guard);
    drop(dir_guard);
    fx.finish().await;
    Ok(())
}
