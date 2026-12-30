// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerToolKind;

use crate::manager::tool_view::ToolRunStatus;
use crate::manager::tool_view::tests::sample_tool;

use super::url::{favicon_proxy_url, validate_http_url};
use super::{extract_web_search_query, is_web_search_tool, parse_web_search_output};

#[test]
fn parses_agy_search_summary_with_grounding_redirect_sources() {
    let agy_output = concat!(
        "Created At: 2026-12-30T21:06:51+01:00\n",
        "Completed At: 2026-12-30T21:06:53+01:00\n",
        "The search for \"rust-lang.org\" returned the following summary:\n",
        "Rust is a systems programming language.\n\n",
        "Sources:\n",
        "[1] [docs.anthropic.com](https://vertexaisearch.cloud.google.com/grounding-api-redirect/AAA)\n",
        "[2] [github.com](https://vertexaisearch.cloud.google.com/grounding-api-redirect/BBB)\n",
        "[3] [Bad Scheme](javascript:alert(1))\n\n",
        "Note: Source URLs are HTTP redirects; check where they resolve if you need the direct link."
    );

    let parsed = parse_web_search_output(Some(agy_output));
    assert_eq!(parsed.sources.len(), 2);
    assert_eq!(parsed.sources[0].title, "docs.anthropic.com");
    assert_eq!(parsed.sources[0].display_host, "docs.anthropic.com");
    assert_eq!(
        parsed.sources[0].favicon_host.as_deref(),
        Some("docs.anthropic.com")
    );
    assert_eq!(
        parsed.sources[0].url,
        "https://vertexaisearch.cloud.google.com/grounding-api-redirect/AAA"
    );
    assert_eq!(parsed.sources[1].display_host, "github.com");
    assert_eq!(
        parsed.summary.as_deref(),
        Some("Rust is a systems programming language.")
    );
}

#[test]
fn parses_codex_json_and_claude_links_formats_and_filters_unsafe_urls() {
    let codex_json = r#"[
        {"title":"Claude Opus 5.6 Release Notes","url":"https://docs.anthropic.com/en/release-notes"},
        {"title":"XSS","url":"javascript:alert(1)"},
        {"title":"Duplicate","url":"https://docs.anthropic.com/en/release-notes"},
        {"title":"SWE-bench","url":"https://www.swebench.com/verified"}
    ]"#;
    let codex = parse_web_search_output(Some(codex_json));
    assert_eq!(codex.sources.len(), 2);
    assert_eq!(codex.sources[0].title, "Claude Opus 5.6 Release Notes");
    assert_eq!(codex.sources[0].display_host, "docs.anthropic.com");
    assert_eq!(codex.sources[1].title, "SWE-bench");
    assert_eq!(codex.sources[1].display_host, "swebench.com");

    let claude_text = "Web search results for query: \"opus 5.6\"\n\nLinks: [{\"title\":\"Anthropic Docs\",\"url\":\"https://docs.anthropic.com/notes\"},{\"title\":\"Data\",\"url\":\"data:text/html,hi\"}]\n\nSummary follows.";
    let claude = parse_web_search_output(Some(claude_text));
    assert_eq!(claude.sources.len(), 1);
    assert_eq!(claude.sources[0].title, "Anthropic Docs");
    assert_eq!(claude.sources[0].display_host, "docs.anthropic.com");
}

#[test]
fn falls_back_to_clean_summary_or_empty_when_no_sources_exist() {
    let plain = parse_web_search_output(Some(
        "The search for \"benchmarks\" returned the following summary:\nRelease adds reasoning effort controls.",
    ));
    assert!(plain.sources.is_empty());
    assert_eq!(
        plain.summary.as_deref(),
        Some("Release adds reasoning effort controls.")
    );

    let empty = parse_web_search_output(Some("   "));
    assert!(empty.sources.is_empty());
    assert_eq!(empty.summary, None);

    for empty_json in [
        "[]",
        "{}",
        r#"{"results":[]}"#,
        r#"[{"title":"No URL"},{"title":"Bad","url":"javascript:alert(1)"}]"#,
    ] {
        let parsed = parse_web_search_output(Some(empty_json));
        assert!(
            parsed.sources.is_empty(),
            "expected no sources for {empty_json}"
        );
        assert_eq!(
            parsed.summary, None,
            "expected no raw JSON summary for {empty_json}"
        );
    }
}

#[test]
fn handles_non_ascii_links_balanced_parentheses_and_blocks_domain_spoofing() {
    assert_eq!(
        validate_http_url("http://ü.de"),
        Some((String::from("http://ü.de"), String::from("ü.de")))
    );
    assert_eq!(validate_http_url("/wiki/東京"), None);
    assert_eq!(validate_http_url("文档/指南"), None);

    let non_ascii_markdown = parse_web_search_output(Some(
        "Summary text.\n\nSources:\n[1] [文档](文档/指南)\n[2] [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))\n",
    ));
    assert_eq!(non_ascii_markdown.sources.len(), 1);
    assert_eq!(
        non_ascii_markdown.sources[0].url,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)"
    );
    assert_eq!(
        non_ascii_markdown.sources[0].display_host,
        "en.wikipedia.org"
    );

    let spoofed_json = r#"[
        {"title":"GitHub","url":"https://evil.example/login","domain":"github.com"},
        {"title":"Redirect","url":"https://vertexaisearch.cloud.google.com/grounding-api-redirect/XYZ","domain":"github.com"}
    ]"#;
    let spoofed = parse_web_search_output(Some(spoofed_json));
    assert_eq!(spoofed.sources.len(), 2);
    assert_eq!(spoofed.sources[0].display_host, "evil.example");
    assert_eq!(spoofed.sources[0].favicon_host, None);
    assert_eq!(spoofed.sources[1].display_host, "github.com");
    assert_eq!(
        spoofed.sources[1].favicon_host.as_deref(),
        Some("github.com")
    );
}

#[test]
fn validates_urls_favicon_hosts_and_web_search_tool_detection() {
    assert!(validate_http_url("https://docs.rs/leptos").is_some());
    assert!(validate_http_url("http://example.com/a").is_some());
    assert!(validate_http_url("javascript:void(0)").is_none());
    assert!(validate_http_url("data:text/plain,abc").is_none());
    assert!(validate_http_url("https://user:pass@example.com").is_none());
    assert!(validate_http_url("//example.com").is_none());

    assert_eq!(
        favicon_proxy_url("docs.anthropic.com").as_deref(),
        Some("/api/web/favicon?host=docs%2Eanthropic%2Ecom")
    );
    assert_eq!(favicon_proxy_url("localhost"), None);
    assert_eq!(favicon_proxy_url("127.0.0.1"), None);
    assert_eq!(favicon_proxy_url("benchmarks.example"), None);

    let mut search_tool = sample_tool(
        1,
        ManagerToolKind::Web,
        "opus 5.6 release notes",
        "opus 5.6 release notes",
        ToolRunStatus::Done,
        Some("[]"),
    );
    search_tool.name = String::from("web_search");
    search_tool.input = String::from(r#"{"query":"\"opus 5.6 release notes\""}"#);
    assert!(is_web_search_tool(&search_tool));
    assert_eq!(
        extract_web_search_query(&search_tool).as_deref(),
        Some("opus 5.6 release notes")
    );

    let mut fetch_tool = search_tool;
    fetch_tool.name = String::from("web_fetch");
    assert!(!is_web_search_tool(&fetch_tool));
}
