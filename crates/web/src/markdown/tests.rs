// SPDX-License-Identifier: AGPL-3.0-only

use super::{MarkdownFileScope, MdNode, parse_markdown, safe_project_file_href};

fn text(value: &str) -> MdNode {
    MdNode::Text(value.to_owned())
}

fn plain_text(value: &str) -> MdNode {
    MdNode::PlainText(value.to_owned())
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

fn has_nested_link(nodes: &[MdNode], inside_link: bool) -> bool {
    nodes.iter().any(|node| match node {
        MdNode::Link { children, .. } => inside_link || has_nested_link(children, true),
        MdNode::Heading { children, .. }
        | MdNode::Paragraph(children)
        | MdNode::BlockQuote(children)
        | MdNode::Strong(children)
        | MdNode::Emphasis(children)
        | MdNode::Strikethrough(children) => has_nested_link(children, inside_link),
        MdNode::List { items, .. } => items.iter().any(|item| has_nested_link(item, inside_link)),
        MdNode::Table { head, rows } => {
            head.iter().any(|cell| has_nested_link(cell, inside_link))
                || rows
                    .iter()
                    .any(|row| row.iter().any(|cell| has_nested_link(cell, inside_link)))
        }
        MdNode::CodeBlock { .. }
        | MdNode::Rule
        | MdNode::Text(_)
        | MdNode::PlainText(_)
        | MdNode::RawHtml(_)
        | MdNode::Code(_)
        | MdNode::SoftBreak
        | MdNode::HardBreak => false,
    })
}

#[test]
fn autolinks_bare_urls_with_delimiters_apostrophes_uppercase_ipv6_and_unicode() {
    let md = concat!(
        "See https://example.org/wiki/Topic_(disambiguation). ",
        "Also (http://localhost:8080/health), ",
        "https://example.org/wiki/Conway's_Game_of_Life, ",
        "HTTP://EXAMPLE.COM/path, ",
        "http://[::1]:8080/health, ",
        "„https://example.com“, and ",
        "https://example.net/cjk。次の文",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("See "),
            link_text(
                "https://example.org/wiki/Topic_(disambiguation)",
                "https://example.org/wiki/Topic_(disambiguation)",
            ),
            text(". Also ("),
            link_text(
                "http://localhost:8080/health",
                "http://localhost:8080/health"
            ),
            text("), "),
            link_text(
                "https://example.org/wiki/Conway's_Game_of_Life",
                "https://example.org/wiki/Conway's_Game_of_Life",
            ),
            text(", "),
            link_text("HTTP://EXAMPLE.COM/path", "HTTP://EXAMPLE.COM/path"),
            text(", "),
            link_text("http://[::1]:8080/health", "http://[::1]:8080/health"),
            text(", „"),
            link_text("https://example.com", "https://example.com"),
            text("“, and "),
            link_text("https://example.net/cjk", "https://example.net/cjk"),
            text("。次の文"),
        ])]
    );
}

#[test]
fn autolinks_project_file_paths_for_local_and_managed_git_primary_worktree() {
    let md = concat!(
        "Check crates/web/src/manager/spine.rs, ",
        "crates/web/src/manager/spine.rs:42, ",
        "crates/web/src/manager/spine.rs:42:10, ",
        "/project/Cargo.toml:12, ",
        "/repo/crates/web/src/board_comments.rs:9, ",
        "./src/lib.rs, ",
        "docs/日本.md:3, ",
        "docker/Dockerfile, ",
        "crates/x/Makefile, ",
        "docs/LICENSE, ",
        "Cargo.toml:12, ",
        "file:///project/Cargo.toml#L7, ",
        "file:///repo/src/main.rs, ",
        "file:///project/%2e%2e/secret, ",
        "file:///etc/passwd, and /etc/passwd.",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("Check "),
            link_text(
                "/api/projects/proj-1/files/crates/web/src/manager/spine.rs",
                "crates/web/src/manager/spine.rs",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L42",
                "crates/web/src/manager/spine.rs:42",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L42C10",
                "crates/web/src/manager/spine.rs:42:10",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/Cargo.toml#L12",
                "/project/Cargo.toml:12"
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/crates/web/src/board_comments.rs#L9",
                "/repo/crates/web/src/board_comments.rs:9",
            ),
            text(", "),
            link_text("/api/projects/proj-1/files/src/lib.rs", "./src/lib.rs"),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/docs/%E6%97%A5%E6%9C%AC.md#L3",
                "docs/日本.md:3",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/docker/Dockerfile",
                "docker/Dockerfile",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/crates/x/Makefile",
                "crates/x/Makefile",
            ),
            text(", "),
            link_text("/api/projects/proj-1/files/docs/LICENSE", "docs/LICENSE"),
            text(", "),
            link_text("/api/projects/proj-1/files/Cargo.toml#L12", "Cargo.toml:12"),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/Cargo.toml#L7",
                "file:///project/Cargo.toml#L7",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-1/files/src/main.rs",
                "file:///repo/src/main.rs",
            ),
            text(", file:///project/%2e%2e/secret, file:///etc/passwd, and /etc/passwd."),
        ])]
    );

    let managed_primary = parse_markdown(
        "Edit crates/web/src/lib.rs:5 or /project/Cargo.toml:12",
        MarkdownFileScope::chat("proj-managed", "/data/repos/proj-managed.git", None),
    );
    assert_eq!(
        managed_primary,
        vec![MdNode::Paragraph(vec![
            text("Edit "),
            link_text(
                "/api/projects/proj-managed/files/crates/web/src/lib.rs#L5",
                "crates/web/src/lib.rs:5",
            ),
            text(" or "),
            link_text(
                "/api/projects/proj-managed/files/Cargo.toml#L12",
                "/project/Cargo.toml:12",
            ),
        ])]
    );
}

#[test]
fn autolinks_explicit_worktree_scope_to_worktree_file_endpoint() {
    let md = concat!(
        "See crates/web/src/board_comments.rs:9, ",
        "/worktrees/wt-199/src/main.rs:4, ",
        "file:///worktrees/wt-199/Cargo.toml#L7, ",
        "and /project/Cargo.toml:12.",
    );
    let wt_scope = MarkdownFileScope {
        project_id: "proj-managed",
        project_root: "/worktrees/wt-199",
        worktree_id: Some("wt-199"),
        allow_vm_mount: false,
    };
    assert_eq!(
        parse_markdown(md, wt_scope),
        vec![MdNode::Paragraph(vec![
            text("See "),
            link_text(
                "/api/projects/proj-managed/worktrees/wt-199/files/crates/web/src/board_comments.rs#L9",
                "crates/web/src/board_comments.rs:9",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-managed/worktrees/wt-199/files/src/main.rs#L4",
                "/worktrees/wt-199/src/main.rs:4",
            ),
            text(", "),
            link_text(
                "/api/projects/proj-managed/worktrees/wt-199/files/Cargo.toml#L7",
                "file:///worktrees/wt-199/Cargo.toml#L7",
            ),
            text(", and /project/Cargo.toml:12."),
        ])]
    );

    let vm_wt_scope = MarkdownFileScope {
        allow_vm_mount: true,
        ..wt_scope
    };
    assert_eq!(
        safe_project_file_href("/project/Cargo.toml:12", vm_wt_scope),
        Some(String::from(
            "/api/projects/proj-managed/worktrees/wt-199/files/Cargo.toml#L12"
        ))
    );
}

#[test]
fn rejects_bare_domains_noise_and_unsafe_schemes_in_prose() {
    let md = concat!(
        "Ignore example.com/index.html, docs.rs/crate/index.html, ",
        "text/html, application/json, e.g./i.e., foo.rs(), crate::module, ",
        "3/4, v1.2.3, 1.2.3, 12:30, e.g., i.e., foo/bar, a/b, ",
        "javascript:alert(1), data:text/html,hello, vbscript:msgbox(1), ",
        "file:///project/%2e%2e/secret, file:///etc/passwd, and /etc/passwd.",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(nodes, vec![MdNode::Paragraph(vec![text(md)])]);
}

#[test]
fn autolinks_standalone_inline_code_spans_including_bare_filenames_without_mangling_snippets() {
    let md = concat!(
        "Paths: `crates/web/src/manager/spine.rs`, ",
        "`crates/web/src/manager/spine.rs:42:10`, ",
        "`/project/Cargo.toml:12`, ",
        "`Cargo.toml`, `README.md`, `flake.nix`, `Makefile`, `spine.rs:42`, ",
        "`https://example.com/docs`, ",
        "snippets: `foo.bar()`, `foo.rs()`, `crate::module`, `v1.2.3`, `a/b`, ",
        "`text/html`, `example.com/index.html`, `foo/bar.rs()`, ",
        "`javascript:alert(1)`, `file:///etc/passwd`.",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("Paths: "),
            link_code(
                "/api/projects/proj-1/files/crates/web/src/manager/spine.rs",
                "crates/web/src/manager/spine.rs",
            ),
            text(", "),
            link_code(
                "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L42C10",
                "crates/web/src/manager/spine.rs:42:10",
            ),
            text(", "),
            link_code(
                "/api/projects/proj-1/files/Cargo.toml#L12",
                "/project/Cargo.toml:12"
            ),
            text(", "),
            link_code("/api/projects/proj-1/files/Cargo.toml", "Cargo.toml"),
            text(", "),
            link_code("/api/projects/proj-1/files/README.md", "README.md"),
            text(", "),
            link_code("/api/projects/proj-1/files/flake.nix", "flake.nix"),
            text(", "),
            link_code("/api/projects/proj-1/files/Makefile", "Makefile"),
            text(", "),
            link_code("/api/projects/proj-1/files/spine.rs#L42", "spine.rs:42"),
            text(", "),
            link_code("https://example.com/docs", "https://example.com/docs"),
            text(", snippets: "),
            code("foo.bar()"),
            text(", "),
            code("foo.rs()"),
            text(", "),
            code("crate::module"),
            text(", "),
            code("v1.2.3"),
            text(", "),
            code("a/b"),
            text(", "),
            code("text/html"),
            text(", "),
            code("example.com/index.html"),
            text(", "),
            code("foo/bar.rs()"),
            text(", "),
            code("javascript:alert(1)"),
            text(", "),
            code("file:///etc/passwd"),
            text("."),
        ])]
    );
}

#[test]
fn does_not_autolink_image_alt_text() {
    let md = concat!(
        "Before ![see https://example.com and crates/web/src/lib.rs](img.png) ",
        "and ![formatted *https://example.org* `Cargo.toml`](img2.png) after.",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("Before "),
            plain_text("see https://example.com and crates/web/src/lib.rs"),
            text(" and "),
            plain_text("formatted https://example.org Cargo.toml"),
            text(" after."),
        ])]
    );
}

#[test]
fn never_double_wraps_existing_markdown_links_or_autolinks() {
    let md = concat!(
        "[https://example.com](https://example.com) ",
        "[`crates/web/src/lib.rs:10`](crates/web/src/lib.rs) ",
        "<https://example.com/auto> ",
        "[https://example.com/blocked](javascript:alert(1))",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert!(!has_nested_link(&nodes, false));
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            link_text("https://example.com", "https://example.com"),
            text(" "),
            link_code(
                "/api/projects/proj-1/files/crates/web/src/lib.rs",
                "crates/web/src/lib.rs:10",
            ),
            text(" "),
            link_text("https://example.com/auto", "https://example.com/auto"),
            text(" "),
            MdNode::Link {
                href: None,
                children: vec![text("https://example.com/blocked")],
            },
        ])]
    );
}

#[test]
fn leaves_fenced_code_blocks_and_raw_html_attributes_untouched() {
    let md = concat!(
        "```rust\n",
        "// https://example.com crates/web/src/lib.rs:42\n",
        "```\n\n",
        "Raw <a href=\"https://example.com\">raw</a> and <img src=\"crates/web/src/logo.png\">",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![
            MdNode::CodeBlock {
                language: String::from("rust"),
                code: String::from("// https://example.com crates/web/src/lib.rs:42\n"),
            },
            MdNode::Paragraph(vec![
                text("Raw "),
                MdNode::RawHtml(String::from("<a href=\"https://example.com\">")),
                text("raw"),
                MdNode::RawHtml(String::from("</a>")),
                text(" and "),
                MdNode::RawHtml(String::from("<img src=\"crates/web/src/logo.png\">")),
            ]),
        ]
    );
}

#[test]
fn autolinks_inside_headings_lists_blockquotes_tables_and_emphasis() {
    let md = concat!(
        "## See ./src/lib.rs\n\n",
        "> Quoted **https://example.com**\n\n",
        "- Item `crates/web/src/lib.rs:5`\n\n",
        "| Col |\n",
        "| --- |\n",
        "| /project/Cargo.toml |\n",
    );
    let nodes = parse_markdown(md, MarkdownFileScope::chat("proj-1", "/repo", None));
    assert_eq!(
        nodes,
        vec![
            MdNode::Heading {
                level: 2,
                children: vec![
                    text("See "),
                    link_text("/api/projects/proj-1/files/src/lib.rs", "./src/lib.rs"),
                ],
            },
            MdNode::BlockQuote(vec![MdNode::Paragraph(vec![
                text("Quoted "),
                MdNode::Strong(vec![link_text(
                    "https://example.com",
                    "https://example.com",
                )]),
            ])]),
            MdNode::List {
                start: None,
                items: vec![vec![
                    text("Item "),
                    link_code(
                        "/api/projects/proj-1/files/crates/web/src/lib.rs#L5",
                        "crates/web/src/lib.rs:5",
                    ),
                ]],
            },
            MdNode::Table {
                head: vec![vec![text("Col")]],
                rows: vec![vec![vec![link_text(
                    "/api/projects/proj-1/files/Cargo.toml",
                    "/project/Cargo.toml",
                )]]],
            },
        ]
    );
}

#[test]
fn respects_vm_mount_scope_empty_project_id_and_project_root_precedence() {
    let nodes = parse_markdown(
        "See https://example.com and crates/web/src/lib.rs",
        MarkdownFileScope::chat("", "/repo", None),
    );
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("See "),
            link_text("https://example.com", "https://example.com"),
            text(" and crates/web/src/lib.rs"),
        ])]
    );

    assert_eq!(
        safe_project_file_href(
            "/project/sub/src/lib.rs:8",
            MarkdownFileScope::chat("proj-1", "/project/sub", None),
        ),
        Some(String::from("/api/projects/proj-1/files/src/lib.rs#L8"))
    );
    assert_eq!(
        safe_project_file_href(
            "/project/Cargo.toml:12",
            MarkdownFileScope::chat("proj-1", "", None),
        ),
        Some(String::from("/api/projects/proj-1/files/Cargo.toml#L12"))
    );
    assert_eq!(
        safe_project_file_href(
            "/project/Cargo.toml:12",
            MarkdownFileScope::project("proj-1", ""),
        ),
        None
    );
    assert_eq!(
        parse_markdown(
            "Board note /project/Cargo.toml:12 and file:///project/Cargo.toml",
            MarkdownFileScope::project("proj-1", ""),
        ),
        vec![MdNode::Paragraph(vec![text(
            "Board note /project/Cargo.toml:12 and file:///project/Cargo.toml"
        )])]
    );
}

#[test]
fn safe_project_file_href_validates_roots_locations_and_rejects_escapes() {
    let scope = MarkdownFileScope::chat("proj-1", "/repo", None);
    assert_eq!(
        safe_project_file_href("crates/web/src/manager/spine.rs:42", scope),
        Some(String::from(
            "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L42"
        ))
    );
    assert_eq!(
        safe_project_file_href("crates/web/src/manager/spine.rs:42:10", scope),
        Some(String::from(
            "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L42C10"
        ))
    );
    assert_eq!(
        safe_project_file_href("crates/web/src/manager/spine.rs#L10-L20", scope),
        Some(String::from(
            "/api/projects/proj-1/files/crates/web/src/manager/spine.rs#L10-L20"
        ))
    );
    assert_eq!(
        safe_project_file_href("/project/../etc/passwd", scope),
        None
    );
    assert_eq!(safe_project_file_href("../Cargo.toml", scope), None);
    assert_eq!(
        safe_project_file_href("/workspace/drafts/card.html", scope),
        None
    );
    assert_eq!(safe_project_file_href("javascript:alert(1)", scope), None);
    assert_eq!(safe_project_file_href("12:30", scope), None);
}

#[test]
fn board_notification_scope_links_draft_content_without_linking_bare_draft_filenames() {
    let nodes = parse_markdown(
        "Draft #39 ([`spinner-polish-railbar-draft-r1.html`](/api/drafts/39/content)) and bare `rim-shine-notifications-draft-r1.html`",
        MarkdownFileScope::none(),
    );
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            text("Draft #39 ("),
            link_code(
                "/api/drafts/39/content",
                "spinner-polish-railbar-draft-r1.html"
            ),
            text(") and bare "),
            code("rim-shine-notifications-draft-r1.html"),
        ])]
    );

    let bad = parse_markdown(
        "[bad](/api/drafts/../content) [alpha](/api/drafts/abc/content)",
        MarkdownFileScope::none(),
    );
    assert_eq!(
        bad,
        vec![MdNode::Paragraph(vec![
            MdNode::Link {
                href: None,
                children: vec![text("bad")],
            },
            text(" "),
            MdNode::Link {
                href: None,
                children: vec![text("alpha")],
            },
        ])]
    );
}
