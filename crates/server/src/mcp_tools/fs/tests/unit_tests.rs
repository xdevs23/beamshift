// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_confined_fs::ConfinedPathError;
use beamshift_core::subagent::SubagentValidationError;

use crate::mcp_tools::fs::confined::{WalkBudget, WalkStats, resolve_confined_target};
use crate::mcp_tools::fs::error::{FsToolError, validate_optional_fs_path};
use crate::mcp_tools::fs::glob::{compile_glob_regex, compile_search_regex};
use crate::mcp_tools::workspace_scope::CallerWorkspaceScope;

#[test]
fn glob_translation_handles_escapes_char_classes_double_star_and_nested_braces()
-> Result<(), Box<dyn Error>> {
    let star_lit = compile_glob_regex(r"file\*name.txt", false)?;
    assert!(star_lit.is_match("file*name.txt"));
    assert!(!star_lit.is_match("fileXname.txt"));

    let q_lit = compile_glob_regex(r"what\?.txt", false)?;
    assert!(q_lit.is_match("what?.txt"));
    assert!(!q_lit.is_match("whatA.txt"));

    let neg_bracket = compile_glob_regex("[!]x].txt", false)?;
    assert!(neg_bracket.is_match("a.txt"));
    assert!(!neg_bracket.is_match("].txt"));
    assert!(!neg_bracket.is_match("x.txt"));
    assert!(!neg_bracket.is_match("/.txt"));

    let first_bracket = compile_glob_regex("[]a].txt", false)?;
    assert!(first_bracket.is_match("].txt"));
    assert!(first_bracket.is_match("a.txt"));
    assert!(!first_bracket.is_match("b.txt"));

    let escaped_bracket = compile_glob_regex(r"[\]].txt", false)?;
    assert!(escaped_bracket.is_match("].txt"));
    assert!(!escaped_bracket.is_match("a.txt"));

    let escaped_backslash = compile_glob_regex(r"[\\].txt", false)?;
    assert!(escaped_backslash.is_match(r"\.txt"));
    assert!(!escaped_backslash.is_match("a.txt"));

    let escaped_dash = compile_glob_regex(r"[a\-z].txt", false)?;
    assert!(escaped_dash.is_match("a.txt"));
    assert!(escaped_dash.is_match("-.txt"));
    assert!(escaped_dash.is_match("z.txt"));
    assert!(!escaped_dash.is_match("m.txt"));

    let regex_set_ops = compile_glob_regex("[a&&b].txt", false)?;
    assert!(regex_set_ops.is_match("a.txt"));
    assert!(regex_set_ops.is_match("&.txt"));
    assert!(regex_set_ops.is_match("b.txt"));

    let double_dash = compile_glob_regex("[a--b].txt", false)?;
    assert!(double_dash.is_match("a.txt"));
    assert!(double_dash.is_match("-.txt"));
    assert!(double_dash.is_match("b.txt"));

    let double_tilde = compile_glob_regex("[a~~b].txt", false)?;
    assert!(double_tilde.is_match("a.txt"));
    assert!(double_tilde.is_match("~.txt"));
    assert!(double_tilde.is_match("b.txt"));

    let unbounded_double_star = compile_glob_regex("foo**/bar", false)?;
    assert!(unbounded_double_star.is_match("foo/bar"));
    assert!(unbounded_double_star.is_match("foox/bar"));
    assert!(!unbounded_double_star.is_match("foo/nested/bar"));

    let bounded_double_star = compile_glob_regex("foo/**/bar", false)?;
    assert!(bounded_double_star.is_match("foo/bar"));
    assert!(bounded_double_star.is_match("foo/nested/bar"));
    assert!(bounded_double_star.is_match("foo/a/b/bar"));

    let nested_brace = compile_glob_regex("**/*.{ts,{js,jsx}}", false);
    assert!(matches!(nested_brace, Err(FsToolError::InvalidGlob { .. })));

    let oversized_search = compile_search_regex("(a{200}){200}", true, false);
    assert!(matches!(
        oversized_search,
        Err(FsToolError::InvalidRegex { .. })
    ));

    Ok(())
}

#[test]
fn fs_tool_error_preserves_typed_error_sources_without_leaking_host_paths()
-> Result<(), Box<dyn Error>> {
    let missing_root = std::env::temp_dir().join("beamshift-nonexistent-root-for-source-test");
    let scope = CallerWorkspaceScope {
        workspace_root: missing_root.clone(),
        confined_subdir: String::new(),
    };
    let mut budget = WalkBudget::new();
    let mut stats = WalkStats::default();
    let Err(root_err) = resolve_confined_target(&scope, "", true, false, &mut budget, &mut stats)
    else {
        return Err("expected missing workspace root to fail".into());
    };
    assert!(matches!(
        root_err,
        FsToolError::WorkspaceRootUnavailable { .. }
    ));
    let root_msg = root_err.to_string();
    assert!(!root_msg.contains(&missing_root.to_string_lossy().into_owned()));
    let root_source = root_err
        .source()
        .ok_or("expected ConfinedPathError source")?;
    assert!(root_source.downcast_ref::<ConfinedPathError>().is_some());

    let Err(path_err) = validate_optional_fs_path(Some("../escape")) else {
        return Err("expected invalid path to fail".into());
    };
    let path_source = path_err
        .source()
        .ok_or("expected SubagentValidationError source")?;
    assert!(
        path_source
            .downcast_ref::<SubagentValidationError>()
            .is_some()
    );

    let Err(glob_err) = compile_glob_regex("[z-a]", false) else {
        return Err("expected invalid char class range to fail".into());
    };
    let glob_source = glob_err.source().ok_or("expected regex::Error source")?;
    assert!(glob_source.downcast_ref::<regex::Error>().is_some());

    let Err(json_err) = serde_json::from_str::<serde_json::Value>("{invalid") else {
        return Err("expected serde_json error".into());
    };
    let ser_err = FsToolError::Serialize(json_err);
    let ser_source = ser_err
        .source()
        .ok_or("expected serde_json::Error source")?;
    assert!(ser_source.downcast_ref::<serde_json::Error>().is_some());

    Ok(())
}
