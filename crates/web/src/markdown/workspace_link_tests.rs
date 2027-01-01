// SPDX-License-Identifier: AGPL-3.0-only

use crate::chat_role::ChatSurfaceRole;
use crate::markdown::{MarkdownFileScope, MdNode, parse_markdown, safe_project_file_href};

fn text(value: &str) -> MdNode {
    MdNode::Text(value.to_owned())
}

fn code(value: &str) -> MdNode {
    MdNode::Code(value.to_owned())
}

fn link_text(href: &str, label: &str) -> MdNode {
    MdNode::Link {
        href: Some(href.to_owned()),
        children: vec![text(label)],
    }
}

fn link_code(href: &str, label: &str) -> MdNode {
    MdNode::Link {
        href: Some(href.to_owned()),
        children: vec![code(label)],
    }
}

fn manager_scope() -> MarkdownFileScope<'static> {
    MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(42))
}

#[test]
fn resolves_manager_workspace_plain_text_inline_code_and_explicit_links() {
    let md = concat!(
        "See /home/user/.local/share/beamshift/manager-workspaces/conv-42/notes.md, ",
        "/home/user/.local/share/beamshift/manager-workspaces/conv-42/reports/2026/summary.html:12:4, ",
        "`/home/user/.local/share/beamshift/manager-workspaces/conv-42/nested/spec.md:8`, ",
        "[report](file:///home/user/.local/share/beamshift/manager-workspaces/conv-42/reports/my%20report.html#overview), ",
        "[line](file:///home/user/.local/share/beamshift/manager-workspaces/conv-42/notes.md:19:2), ",
        "[direct](/home/user/.local/share/beamshift/manager-workspaces/conv-42/draft.md#top), ",
        "and /project/Cargo.toml:7.",
    );

    let nodes = parse_markdown(md, manager_scope());
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("See "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/notes.md",
                "/home/user/.local/share/beamshift/manager-workspaces/conv-42/notes.md",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/reports/2026/summary.html#L12C4",
                "/home/user/.local/share/beamshift/manager-workspaces/conv-42/reports/2026/summary.html:12:4",
            ),
            text(", "),
            link_code(
                "/api/projects/proj-1/manager/conversations/42/files/nested/spec.md#L8",
                "/home/user/.local/share/beamshift/manager-workspaces/conv-42/nested/spec.md:8",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/reports/my%20report.html#overview",
                "report",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/notes.md#L19C2",
                "line",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/draft.md#top",
                "direct",
            ),
            text(", and "),
            link_text(
                "/api/projects/proj-1/files/Cargo.toml#L7",
                "/project/Cargo.toml:7",
            ),
            text("."),
        ])]
    );
}

#[test]
fn safe_project_file_href_resolves_top_level_nested_and_attachments() {
    let scope = manager_scope();

    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/notes.md",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/notes.md"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/out/sub dir/chart 1.png#zoom",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/out/sub%20dir/chart%201.png#zoom"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/out/log.txt:42:9",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/out/log.txt#L42C9"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/attachments/shot 1.png#preview",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/attachments/shot%201.png#preview"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/attachments/nested/shot.png",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/attachments/nested/shot.png"
        ))
    );
}

#[test]
fn rejects_cross_conversation_traversal_dot_empty_control_and_non_manager_scopes() {
    let scope = manager_scope();
    let rejected_paths = [
        "/var/lib/beamshift/manager-workspaces/conv-99/notes.md",
        "/var/lib/beamshift/manager-workspaces/conv-420/notes.md",
        "/var/lib/beamshift/manager-workspaces/conv-99/manager-workspaces/conv-42/notes.md",
        "/var/lib/beamshift/manager-workspaces/conv-42/../conv-99/secret.txt",
        "/var/lib/beamshift/manager-workspaces/conv-42/nested/../../secret.txt",
        "/var/lib/beamshift/manager-workspaces/conv-42/./notes.md",
        "/var/lib/beamshift/manager-workspaces/conv-42/sub/.",
        "/var/lib/beamshift/manager-workspaces/conv-42//notes.md",
        "/var/lib/beamshift/manager-workspaces/conv-42/sub/",
        "/var/lib/beamshift/manager-workspaces/conv-42/",
        "/var/lib/beamshift/manager-workspaces/conv-42",
        "/var/lib/beamshift/manager-workspaces/conv-42/sub\\file.md",
        "/var/lib/beamshift/manager-workspaces/conv-42/notes\n.md",
        "/var/lib/beamshift/manager-workspaces/conv-42/notes\0.md",
    ];
    for path in rejected_paths {
        assert_eq!(
            safe_project_file_href(path, scope),
            None,
            "expected rejection for {path:?}"
        );
    }

    let escaped_file_uri = parse_markdown(
        concat!(
            "[escape](file:///var/lib/beamshift/manager-workspaces/conv-42/%2e%2e/conv-99/secret.txt) ",
            "[dot](file:///var/lib/beamshift/manager-workspaces/conv-42/%2e/notes.md) ",
            "file:///var/lib/beamshift/manager-workspaces/conv-99/notes.md",
        ),
        scope,
    );
    assert_eq!(
        escaped_file_uri,
        vec![MdNode::Paragraph(vec![
            MdNode::Link {
                href: None,
                children: vec![text("escape")],
            },
            text(" "),
            MdNode::Link {
                href: None,
                children: vec![text("dot")],
            },
            text(" file:///var/lib/beamshift/manager-workspaces/conv-99/notes.md"),
        ])]
    );

    let ws_file = "/var/lib/beamshift/manager-workspaces/conv-42/notes.md";
    let non_manager_scopes = [
        MarkdownFileScope::for_chat(
            ChatSurfaceRole::CodingSession,
            "proj-1",
            "/repo",
            None,
            Some(42),
        ),
        MarkdownFileScope::for_chat(
            ChatSurfaceRole::ScratchSession,
            "",
            "/tmp/scratch",
            None,
            Some(42),
        ),
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, None),
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(0)),
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "", "/repo", None, Some(42)),
        MarkdownFileScope::chat("proj-1", "/repo", None),
        MarkdownFileScope::project("proj-1", "/repo"),
        MarkdownFileScope::none(),
    ];
    for other_scope in non_manager_scopes {
        assert_eq!(
            safe_project_file_href(ws_file, other_scope),
            None,
            "expected non-manager or incomplete scope rejection for {other_scope:?}"
        );
    }
}

#[test]
fn resolves_manager_workspace_image_paths_with_and_without_fragments() {
    let scope = manager_scope();
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/renders/chart.png",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/renders/chart.png"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/renders/chart.png#preview",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/renders/chart.png#preview"
        ))
    );
}

#[test]
fn decodes_percent_encoded_explicit_markdown_links_without_double_encoding() {
    let scope = manager_scope();
    let md = concat!(
        "[report](/var/lib/beamshift/manager-workspaces/conv-42/my%20report.html), ",
        "[line](/var/lib/beamshift/manager-workspaces/conv-42/my%20report.html:12:4), ",
        "[bad](/var/lib/beamshift/manager-workspaces/conv-42/bad%FF.html), ",
        "[escape](/var/lib/beamshift/manager-workspaces/conv-42/%2e%2e/conv-99/secret.txt)",
    );

    let nodes = parse_markdown(md, scope);
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/my%20report.html",
                "report",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/manager/conversations/42/files/my%20report.html#L12C4",
                "line",
            ),
            text(", "),
            MdNode::Link {
                href: None,
                children: vec![text("bad")],
            },
            text(", "),
            MdNode::Link {
                href: None,
                children: vec![text("escape")],
            },
        ])]
    );

    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/100% done.txt",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/100%25%20done.txt"
        ))
    );
    assert_eq!(
        safe_project_file_href(
            "/var/lib/beamshift/manager-workspaces/conv-42/literal%20name.txt",
            scope,
        ),
        Some(String::from(
            "/api/projects/proj-1/manager/conversations/42/files/literal%2520name.txt"
        ))
    );
}

#[test]
fn preserves_percent_encoded_colons_in_file_uris_while_splitting_literal_line_suffixes() {
    let scope = manager_scope();
    let md = concat!(
        "[encoded](file:///project/logs/run%3A12), ",
        "[line](file:///project/logs/run.rs:12), ",
        "[both](file:///project/logs/run%3A12:34), ",
        "file:///project/logs/run%3A12 and file:///project/logs/run.rs:12",
    );

    let nodes = parse_markdown(md, scope);
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            link_text("/api/projects/proj-1/files/logs/run%3A12", "encoded"),
            text(", "),
            link_text("/api/projects/proj-1/files/logs/run.rs#L12", "line"),
            text(", "),
            link_text("/api/projects/proj-1/files/logs/run%3A12#L34", "both"),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/logs/run%3A12",
                "file:///project/logs/run%3A12",
            ),
            text(" and "),
            link_text(
                "/api/projects/proj-1/files/logs/run.rs#L12",
                "file:///project/logs/run.rs:12",
            ),
        ])]
    );
}
