// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerToolKind;

use crate::manager::tool_view::ToolRunStatus;
use crate::manager::tool_view::tests::sample_tool;

use super::summary::{ErrorGroupHeader, build_error_group_header};

fn failed_tool(
    block_id: i64,
    kind: ManagerToolKind,
    name: &str,
    label: &str,
    summary: &str,
) -> crate::manager::tool_view::ToolExecution {
    let mut tool = sample_tool(
        block_id,
        kind,
        label,
        summary,
        ToolRunStatus::Error,
        Some("error"),
    );
    tool.name = name.to_owned();
    tool
}

#[test]
fn summarizes_homogeneous_error_groups_with_disambiguated_chips_and_overflow() {
    let reads = vec![
        failed_tool(
            1,
            ManagerToolKind::FileRead,
            "read_file",
            "Read public/flake.nix",
            "public/flake.nix",
        ),
        failed_tool(
            2,
            ManagerToolKind::FileRead,
            "read_file",
            "Read private/flake.nix",
            "private/flake.nix",
        ),
        failed_tool(
            3,
            ManagerToolKind::FileRead,
            "read_file",
            "Read crates/web/Cargo.toml",
            "crates/web/Cargo.toml",
        ),
        failed_tool(
            4,
            ManagerToolKind::FileRead,
            "read_file",
            "Read README.md",
            "README.md",
        ),
        failed_tool(
            5,
            ManagerToolKind::FileRead,
            "read_file",
            "Read public/flake.nix",
            "public/flake.nix",
        ),
    ];
    assert_eq!(
        build_error_group_header(&reads),
        ErrorGroupHeader {
            title: String::from("5 failed file reads"),
            chips: vec![
                String::from("public/flake.nix"),
                String::from("private/flake.nix"),
                String::from("Cargo.toml"),
            ],
            overflow_count: 1,
        }
    );

    let git_checks = vec![
        failed_tool(
            10,
            ManagerToolKind::BoardRead,
            "git_status",
            "Git status (sub-a)",
            "Git status (sub-a)",
        ),
        failed_tool(
            11,
            ManagerToolKind::BoardRead,
            "git_status",
            "Git status (sub-b)",
            "Git status (sub-b)",
        ),
        failed_tool(
            12,
            ManagerToolKind::BoardRead,
            "git_diff",
            "Git diff (main, crates/server)",
            "Git diff (main, crates/server)",
        ),
        failed_tool(
            13,
            ManagerToolKind::BoardRead,
            "git_log",
            "Git log (HEAD~5..HEAD)",
            "Git log (HEAD~5..HEAD)",
        ),
    ];
    assert_eq!(
        build_error_group_header(&git_checks),
        ErrorGroupHeader {
            title: String::from("4 failed git checks"),
            chips: vec![
                String::from("sub-a"),
                String::from("sub-b"),
                String::from("main, crates/server"),
            ],
            overflow_count: 1,
        }
    );

    let searches = vec![
        failed_tool(
            20,
            ManagerToolKind::Search,
            "glob",
            "Glob *.nix in crates",
            "*.nix in crates",
        ),
        failed_tool(
            21,
            ManagerToolKind::Search,
            "grep",
            "Grep Foo in src",
            "Foo in src",
        ),
        failed_tool(22, ManagerToolKind::Search, "list_dir", "List docs", "docs"),
    ];
    assert_eq!(
        build_error_group_header(&searches),
        ErrorGroupHeader {
            title: String::from("3 failed searches"),
            chips: vec![
                String::from("*.nix in crates"),
                String::from("Foo in src"),
                String::from("docs"),
            ],
            overflow_count: 0,
        }
    );

    let board_updates = vec![
        failed_tool(
            30,
            ManagerToolKind::BoardWrite,
            "board_update_task",
            "Updated #42",
            "Fix bug",
        ),
        failed_tool(
            31,
            ManagerToolKind::BoardWrite,
            "board_move_task_status",
            "Moved #43",
            "Moved to Done",
        ),
    ];
    assert_eq!(
        build_error_group_header(&board_updates),
        ErrorGroupHeader {
            title: String::from("2 failed board updates"),
            chips: vec![String::from("Updated #42"), String::from("Moved #43")],
            overflow_count: 0,
        }
    );

    let commands = vec![
        failed_tool(
            40,
            ManagerToolKind::Command,
            "bash",
            "cargo test",
            "cargo test",
        ),
        failed_tool(
            41,
            ManagerToolKind::Command,
            "bash",
            "cargo clippy",
            "cargo clippy",
        ),
    ];
    assert_eq!(
        build_error_group_header(&commands).title,
        "2 failed commands"
    );

    let edits = vec![
        failed_tool(
            50,
            ManagerToolKind::Edit,
            "edit_file",
            "Edited a.rs",
            "src/a.rs",
        ),
        failed_tool(
            51,
            ManagerToolKind::Edit,
            "edit_file",
            "Edited b.rs",
            "src/b.rs",
        ),
        failed_tool(
            52,
            ManagerToolKind::Edit,
            "edit_file",
            "Edited c.rs",
            "src/c.rs",
        ),
    ];
    assert_eq!(build_error_group_header(&edits).title, "3 failed edits");

    let web = vec![
        failed_tool(
            60,
            ManagerToolKind::Web,
            "web_search",
            "rust 2024",
            "rust 2024",
        ),
        failed_tool(
            61,
            ManagerToolKind::Web,
            "web_fetch",
            "https://example.com",
            "https://example.com",
        ),
    ];
    assert_eq!(build_error_group_header(&web).title, "2 failed web lookups");

    let board_reads = vec![
        failed_tool(
            70,
            ManagerToolKind::BoardRead,
            "board_get_task",
            "Task #1",
            "Task #1",
        ),
        failed_tool(
            71,
            ManagerToolKind::BoardRead,
            "board_get_overview",
            "Board overview",
            "Board overview",
        ),
        failed_tool(
            72,
            ManagerToolKind::BoardRead,
            "board_get_changes",
            "Board changes",
            "Board changes",
        ),
    ];
    assert_eq!(
        build_error_group_header(&board_reads).title,
        "3 failed board reads"
    );

    let fallback = vec![
        failed_tool(80, ManagerToolKind::Other, "custom_a", "Custom a", ""),
        failed_tool(81, ManagerToolKind::Other, "custom_b", "Custom b", ""),
    ];
    assert_eq!(
        build_error_group_header(&fallback).title,
        "2 failed actions"
    );
}

#[test]
fn summarizes_mixed_error_groups_with_middle_dot_separator() {
    let mixed = vec![
        failed_tool(
            1,
            ManagerToolKind::FileRead,
            "read_file",
            "Read a.rs",
            "a.rs",
        ),
        failed_tool(
            2,
            ManagerToolKind::FileRead,
            "read_file",
            "Read b.rs",
            "b.rs",
        ),
        failed_tool(
            3,
            ManagerToolKind::FileRead,
            "read_file",
            "Read c.rs",
            "c.rs",
        ),
        failed_tool(
            4,
            ManagerToolKind::Search,
            "glob",
            "Glob *.nix in crates",
            "*.nix in crates",
        ),
        failed_tool(
            5,
            ManagerToolKind::Search,
            "list_dir",
            "List missing",
            "missing",
        ),
    ];
    let header = build_error_group_header(&mixed);
    assert_eq!(header.title, "5 failed actions · 3 reads · 2 searches");
    assert!(!header.title.contains('\u{2014}'));
    assert!(!header.title.contains(';'));
    assert_eq!(header.chips, vec!["a.rs", "b.rs", "c.rs"]);
    assert_eq!(header.overflow_count, 2);
}

#[test]
fn preserves_expansion_across_single_error_promotion_and_late_earlier_reanchoring() {
    use std::collections::HashSet;

    use crate::manager::tool_view::{ExpandKey, ToolStableId, toggle_standalone_expand_set};

    use super::{is_error_group_expanded, toggle_error_group_expand_set};

    let call_a = ToolStableId::Call(String::from("call-a"));
    let call_b = ToolStableId::Call(String::from("call-b"));
    let call_c = ToolStableId::Call(String::from("call-c"));

    let mut expanded = HashSet::new();
    toggle_standalone_expand_set(
        &mut expanded,
        &ExpandKey::Tool(call_a.clone()),
        &ExpandKey::ErrorGroup(call_a.clone()),
    );
    assert!(expanded.contains(&ExpandKey::Tool(call_a.clone())));
    assert!(is_error_group_expanded(
        &expanded,
        &call_a,
        &[call_a.clone(), call_b.clone()]
    ));

    toggle_error_group_expand_set(&mut expanded, &call_a, &[call_a.clone(), call_b.clone()]);
    assert!(!is_error_group_expanded(
        &expanded,
        &call_a,
        &[call_a.clone(), call_b.clone()]
    ));

    let mut reanchored = HashSet::new();
    toggle_error_group_expand_set(&mut reanchored, &call_b, &[call_b.clone(), call_c.clone()]);
    assert!(is_error_group_expanded(
        &reanchored,
        &call_b,
        &[call_b.clone(), call_c.clone()]
    ));

    let members_after_a_fails = [call_a.clone(), call_b.clone(), call_c.clone()];
    assert!(is_error_group_expanded(
        &reanchored,
        &call_a,
        &members_after_a_fails
    ));

    toggle_error_group_expand_set(&mut reanchored, &call_a, &members_after_a_fails);
    assert!(!is_error_group_expanded(
        &reanchored,
        &call_a,
        &members_after_a_fails
    ));
    assert!(!reanchored.contains(&ExpandKey::ErrorGroup(call_b.clone())));

    toggle_error_group_expand_set(&mut reanchored, &call_a, &members_after_a_fails);
    assert!(is_error_group_expanded(
        &reanchored,
        &call_a,
        &members_after_a_fails
    ));
    assert!(reanchored.contains(&ExpandKey::ErrorGroup(call_a)));
}
