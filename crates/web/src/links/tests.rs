// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{TermColor, TermRow, TermSpan};

use super::scan::DetectedTextSpan;
use super::{
    DetectedLinkKind, LinkHit, LinkSegment, LinkStyle, LinkTarget, detect_inline_code_link,
    extract_path_candidates, find_link_at, inspect_path_at, scan_text_links, split_line_col_suffix,
};

fn row_from_text(text: &str) -> TermRow {
    TermRow {
        row: 0,
        wrapped: false,
        spans: vec![TermSpan {
            col: 0,
            text: text.to_owned(),
            fg: TermColor::DefaultFg,
            bg: TermColor::DefaultBg,
            flags: 0,
            link: None,
        }],
    }
}

#[test]
fn detects_bare_http_and_https_urls_and_strips_trailing_punctuation() {
    let text = "Check https://example.com/docs., (http://localhost:3000/api), https://example.com/a; https://example.com/b: [https://example.com/c] https://example.com/d! https://example.com/e?";
    let spans = scan_text_links(text);
    let urls: Vec<&str> = spans
        .iter()
        .map(|span| &text[span.start..span.end])
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://example.com/docs",
            "http://localhost:3000/api",
            "https://example.com/a",
            "https://example.com/b",
            "https://example.com/c",
            "https://example.com/d",
            "https://example.com/e",
        ]
    );
}

#[test]
fn preserves_balanced_delimiters_apostrophes_uppercase_and_ipv6_in_urls() {
    let text = concat!(
        "See https://example.org/wiki/Topic_(disambiguation). ",
        "(Or https://example.org/wiki/Topic_(disambiguation)) ",
        "and https://example.com/items[0] and https://example.com/a/{id}. ",
        "Also https://example.org/wiki/Conway's_Game_of_Life, ",
        "'https://example.org/wiki/Conway's_Game_of_Life', ",
        "'https://example.com/quoted', ",
        "HTTP://EXAMPLE.COM/path, ",
        "http://[::1]:8080/health, ",
        "[http://[::1]:8080/health], and http://[::1].",
    );
    let spans = scan_text_links(text);
    let urls: Vec<&str> = spans
        .iter()
        .map(|span| &text[span.start..span.end])
        .collect();
    assert_eq!(
        urls,
        vec![
            "https://example.org/wiki/Topic_(disambiguation)",
            "https://example.org/wiki/Topic_(disambiguation)",
            "https://example.com/items[0]",
            "https://example.com/a/{id}",
            "https://example.org/wiki/Conway's_Game_of_Life",
            "https://example.org/wiki/Conway's_Game_of_Life",
            "https://example.com/quoted",
            "HTTP://EXAMPLE.COM/path",
            "http://[::1]:8080/health",
            "http://[::1]:8080/health",
            "http://[::1]",
        ]
    );
}

#[test]
fn handles_unicode_quotes_cjk_punctuation_and_non_ascii_file_paths() {
    let text = "„https://example.com“ 「https://example.org/a」を確認 https://example.net/b。次の文 （https://example.org/c）です docs/日本.md と docs/日本.md:12。";
    let spans = scan_text_links(text);
    let matched: Vec<(&str, &DetectedLinkKind)> = spans
        .iter()
        .map(|span| (&text[span.start..span.end], &span.kind))
        .collect();
    assert_eq!(
        matched,
        vec![
            (
                "https://example.com",
                &DetectedLinkKind::Url(LinkTarget::ExternalUrl(String::from(
                    "https://example.com"
                ))),
            ),
            (
                "https://example.org/a",
                &DetectedLinkKind::Url(LinkTarget::ExternalUrl(String::from(
                    "https://example.org/a"
                ))),
            ),
            (
                "https://example.net/b",
                &DetectedLinkKind::Url(LinkTarget::ExternalUrl(String::from(
                    "https://example.net/b"
                ))),
            ),
            (
                "https://example.org/c",
                &DetectedLinkKind::Url(LinkTarget::ExternalUrl(String::from(
                    "https://example.org/c"
                ))),
            ),
            (
                "docs/日本.md",
                &DetectedLinkKind::FilePath {
                    path: String::from("docs/日本.md"),
                    fragment: None,
                },
            ),
            (
                "docs/日本.md:12",
                &DetectedLinkKind::FilePath {
                    path: String::from("docs/日本.md"),
                    fragment: Some(String::from("L12")),
                },
            ),
        ]
    );
}

#[test]
fn rejects_unsafe_schemes_and_malformed_urls() {
    let text = concat!(
        "javascript:alert(1) JaVaScRiPt:foo/bar.js ",
        "data:text/html,<script>alert(1)</script> data:text/plain;base64,a/b.txt ",
        "vbscript:msgbox(1) vbscript:a/b.vbs ",
        "mailto:team@example.com about:blank blob:https://example.com/1 ",
        "file:/etc/passwd file:a/b.rs ",
        "https:// http://:8080 foohttps://example.com ftp://example.com/a/b.rs",
    );
    assert_eq!(scan_text_links(text), Vec::<DetectedTextSpan>::new());
}

#[test]
fn detects_file_paths_extensionless_names_and_bare_locations_in_prose() {
    let text = concat!(
        "Files: crates/web/src/manager/spine.rs, ",
        "(crates/web/src/manager/spine.rs:42), ",
        "crates/web/src/manager/spine.rs:42:10: ",
        "crates/web/src/manager/spine.rs#L10-L20. ",
        "/project/Cargo.toml:12! ./src/main.rs crates/web/.gitignore ",
        "docker/Dockerfile crates/x/Makefile docs/LICENSE ",
        "Cargo.toml:12 spine.rs:42 Makefile:5",
    );
    let spans = scan_text_links(text);
    let matched: Vec<(&str, &DetectedLinkKind)> = spans
        .iter()
        .map(|span| (&text[span.start..span.end], &span.kind))
        .collect();
    assert_eq!(
        matched,
        vec![
            (
                "crates/web/src/manager/spine.rs",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/web/src/manager/spine.rs"),
                    fragment: None,
                },
            ),
            (
                "crates/web/src/manager/spine.rs:42",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/web/src/manager/spine.rs"),
                    fragment: Some(String::from("L42")),
                },
            ),
            (
                "crates/web/src/manager/spine.rs:42:10",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/web/src/manager/spine.rs"),
                    fragment: Some(String::from("L42C10")),
                },
            ),
            (
                "crates/web/src/manager/spine.rs#L10-L20",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/web/src/manager/spine.rs"),
                    fragment: Some(String::from("L10-L20")),
                },
            ),
            (
                "/project/Cargo.toml:12",
                &DetectedLinkKind::FilePath {
                    path: String::from("/project/Cargo.toml"),
                    fragment: Some(String::from("L12")),
                },
            ),
            (
                "./src/main.rs",
                &DetectedLinkKind::FilePath {
                    path: String::from("./src/main.rs"),
                    fragment: None,
                },
            ),
            (
                "crates/web/.gitignore",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/web/.gitignore"),
                    fragment: None,
                },
            ),
            (
                "docker/Dockerfile",
                &DetectedLinkKind::FilePath {
                    path: String::from("docker/Dockerfile"),
                    fragment: None,
                },
            ),
            (
                "crates/x/Makefile",
                &DetectedLinkKind::FilePath {
                    path: String::from("crates/x/Makefile"),
                    fragment: None,
                },
            ),
            (
                "docs/LICENSE",
                &DetectedLinkKind::FilePath {
                    path: String::from("docs/LICENSE"),
                    fragment: None,
                },
            ),
            (
                "Cargo.toml:12",
                &DetectedLinkKind::FilePath {
                    path: String::from("Cargo.toml"),
                    fragment: Some(String::from("L12")),
                },
            ),
            (
                "spine.rs:42",
                &DetectedLinkKind::FilePath {
                    path: String::from("spine.rs"),
                    fragment: Some(String::from("L42")),
                },
            ),
            (
                "Makefile:5",
                &DetectedLinkKind::FilePath {
                    path: String::from("Makefile"),
                    fragment: Some(String::from("L5")),
                },
            ),
        ]
    );
}

#[test]
fn rejects_bare_domains_and_non_path_noise_tokens() {
    let text = concat!(
        "Domains example.com/index.html docs.rs/crate/index.html ",
        "docs.rs/crate/latest/index.html repo.org/owner/pkg.git ",
        "MIME text/html application/json ",
        "Ratios 3/4 and 12/31/2026, versions v1.2.3 and 1.2.3, ",
        "times 12:30 and 12:30:45, prose e.g. i.e. e.g./i.e. yes/no and/or foo/bar a/b ",
        "HTTP/1.1 release/v1.2.3 foo.bar() foo.rs() crate::module ",
        "../secret.txt ~/notes.md plainword",
    );
    assert_eq!(scan_text_links(text), Vec::<DetectedTextSpan>::new());
}

#[test]
fn detects_inline_code_bare_filenames_and_rejects_code_noise() {
    for (input, expected_path, expected_frag) in [
        ("Cargo.toml", "Cargo.toml", None),
        ("README.md", "README.md", None),
        ("flake.nix", "flake.nix", None),
        ("spine.rs:42", "spine.rs", Some("L42")),
        ("Makefile", "Makefile", None),
        ("Dockerfile", "Dockerfile", None),
        ("LICENSE", "LICENSE", None),
        ("README", "README", None),
        ("Justfile", "Justfile", None),
        ("Procfile", "Procfile", None),
        ("Containerfile", "Containerfile", None),
        ("Vagrantfile", "Vagrantfile", None),
        ("Gemfile", "Gemfile", None),
        ("Rakefile", "Rakefile", None),
        ("Brewfile", "Brewfile", None),
        ("docs/日本.md", "docs/日本.md", None),
    ] {
        assert_eq!(
            detect_inline_code_link(input),
            Some(DetectedLinkKind::FilePath {
                path: expected_path.to_owned(),
                fragment: expected_frag.map(str::to_owned),
            }),
            "expected inline code link for {input}"
        );
    }

    for rejected in [
        "v1.2.3",
        "1.2.3",
        "e.g.",
        "i.e.",
        "e.g./i.e.",
        "text/html",
        "application/json",
        "foo.bar()",
        "foo.rs()",
        "crate::module",
        "example.com/index.html",
        "docs.rs/crate/index.html",
        "example.com",
        "3/4",
        "12:30",
        "javascript:alert(1)",
    ] {
        assert_eq!(
            detect_inline_code_link(rejected),
            None,
            "expected inline code rejection for {rejected}"
        );
    }
}

#[test]
fn terminal_scanner_preserves_data_and_file_prefixed_paths_and_url_rules() {
    let url_line = "See https://example.org/wiki/Topic_(disambiguation).";
    let url_rows = [row_from_text(url_line)];
    let hit = find_link_at(&url_rows, 80, false, 0, 10);
    assert_eq!(
        hit.as_ref().map(|item| &item.target),
        Some(&LinkTarget::ExternalUrl(String::from(
            "https://example.org/wiki/Topic_(disambiguation)"
        )))
    );

    let path_line =
        "err crates/web/src/manager/spine.rs:42:10 data:/srv/app/config.json file:/abs/main.rs:3";
    let path_rows = [row_from_text(path_line)];
    assert_eq!(
        extract_path_candidates(&path_rows, 100, false),
        vec![
            String::from("crates/web/src/manager/spine.rs"),
            String::from("/srv/app/config.json"),
            String::from("/abs/main.rs"),
        ]
    );

    let mut resolved = HashMap::new();
    let prev = resolved.insert(String::from("/abs/main.rs"), String::from("/abs/main.rs"));
    assert_eq!(prev, None);
    let col = u16::try_from(path_line.find("/abs/main.rs").unwrap_or(0)).unwrap_or(0);
    let inspection = inspect_path_at(&path_rows, 100, false, 0, col, &resolved);
    assert_eq!(
        inspection.hit,
        Some(LinkHit {
            target: LinkTarget::LocalFile {
                path: String::from("/abs/main.rs"),
                fragment: Some(String::from("L3")),
            },
            segments: vec![LinkSegment {
                row: 0,
                col_start: col,
                col_end: col + 13,
            }],
            style: LinkStyle::PlainPath,
        })
    );
}

#[test]
fn split_line_col_suffix_parses_locations_and_rejects_non_paths() {
    assert_eq!(
        split_line_col_suffix("crates/web/src/lib.rs:42"),
        Some(("crates/web/src/lib.rs", String::from("L42")))
    );
    assert_eq!(
        split_line_col_suffix("crates/web/src/lib.rs:42:10"),
        Some(("crates/web/src/lib.rs", String::from("L42C10")))
    );
    assert_eq!(
        split_line_col_suffix("/project/Cargo.toml:12"),
        Some(("/project/Cargo.toml", String::from("L12")))
    );
    assert_eq!(
        split_line_col_suffix("docs/日本.md:12"),
        Some(("docs/日本.md", String::from("L12")))
    );
    assert_eq!(split_line_col_suffix("12:30"), None);
    assert_eq!(split_line_col_suffix("javascript:alert(1)"), None);
    assert_eq!(split_line_col_suffix("crates/web/src/lib.rs"), None);
}

#[test]
fn parse_file_uri_splits_literal_line_suffix_before_percent_decoding() {
    assert_eq!(
        LinkTarget::parse_uri("file:///project/logs/run%3A12"),
        Some(LinkTarget::LocalFile {
            path: String::from("/project/logs/run:12"),
            fragment: None,
        })
    );
    assert_eq!(
        LinkTarget::parse_uri("file:///project/logs/run.rs:12"),
        Some(LinkTarget::LocalFile {
            path: String::from("/project/logs/run.rs"),
            fragment: Some(String::from("L12")),
        })
    );
    assert_eq!(
        LinkTarget::parse_uri("file:///project/logs/run%3A12:34:5"),
        Some(LinkTarget::LocalFile {
            path: String::from("/project/logs/run:12"),
            fragment: Some(String::from("L34C5")),
        })
    );
}
