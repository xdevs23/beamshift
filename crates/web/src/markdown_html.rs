// SPDX-License-Identifier: AGPL-3.0-only

use pulldown_cmark::LinkType;

use crate::links::{is_safe_http_url, strip_prefix_ignore_ascii_case};
use crate::markdown::{
    MathKind, MdNode, autolink_external_urls, fallback_math_source, parse_markdown_nodes,
    render_mathml,
};

#[must_use]
pub(crate) fn markdown_to_sanitized_html(input: &str) -> String {
    let nodes = autolink_external_urls(parse_markdown_nodes(input, safe_rich_copy_href));
    let mut out = String::with_capacity(input.len());
    render_html_nodes(&mut out, &nodes);
    out
}

fn safe_rich_copy_href(link_type: LinkType, raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = raw.trim();
    if link_type == LinkType::Email {
        return safe_email_autolink_href(trimmed);
    }
    if is_safe_http_url(trimmed) || is_safe_mailto_url(trimmed) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn safe_email_autolink_href(raw: &str) -> Option<String> {
    let address = strip_prefix_ignore_ascii_case(raw, "mailto:").unwrap_or(raw);
    if address.is_empty()
        || address
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(format!("mailto:{address}"))
}

fn is_safe_mailto_url(raw: &str) -> bool {
    strip_prefix_ignore_ascii_case(raw, "mailto:")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with(char::is_whitespace))
}

fn render_html_nodes(out: &mut String, nodes: &[MdNode]) {
    for node in nodes {
        render_html_node(out, node);
    }
}

fn render_html_node(out: &mut String, node: &MdNode) {
    match node {
        MdNode::Heading { level, children } => {
            let (open, close) = heading_html_tags(*level);
            out.push_str(open);
            render_html_nodes(out, children);
            out.push_str(close);
        }
        MdNode::Paragraph(children) => {
            out.push_str("<p>");
            render_html_nodes(out, children);
            out.push_str("</p>");
        }
        MdNode::CodeBlock { code, .. } => {
            let trimmed = code.strip_suffix('\n').unwrap_or(code);
            out.push_str("<pre><code>");
            push_escaped_html(out, trimmed);
            out.push_str("</code></pre>");
        }
        MdNode::BlockQuote(children) => {
            out.push_str("<blockquote>");
            render_html_nodes(out, children);
            out.push_str("</blockquote>");
        }
        MdNode::List { start, items } => render_html_list(out, *start, items),
        MdNode::Rule => out.push_str("<hr>"),
        MdNode::Table { head, rows } => render_html_table(out, head, rows),
        MdNode::Text(value) | MdNode::PlainText(value) | MdNode::RawHtml(value) => {
            push_escaped_html(out, value);
        }
        MdNode::Strong(children) => {
            out.push_str("<strong>");
            render_html_nodes(out, children);
            out.push_str("</strong>");
        }
        MdNode::Emphasis(children) => {
            out.push_str("<em>");
            render_html_nodes(out, children);
            out.push_str("</em>");
        }
        MdNode::Strikethrough(children) => {
            out.push_str("<del>");
            render_html_nodes(out, children);
            out.push_str("</del>");
        }
        MdNode::Code(value) => {
            out.push_str("<code>");
            push_escaped_html(out, value);
            out.push_str("</code>");
        }
        MdNode::InlineMath(latex) => render_html_math(out, latex, MathKind::Inline),
        MdNode::DisplayMath(latex) => render_html_math(out, latex, MathKind::Display),
        MdNode::Link { href, children } => match href {
            Some(url) => {
                out.push_str("<a href=\"");
                push_escaped_html(out, url);
                out.push_str("\">");
                render_html_nodes(out, children);
                out.push_str("</a>");
            }
            None => render_html_nodes(out, children),
        },
        MdNode::SoftBreak => out.push(' '),
        MdNode::HardBreak => out.push_str("<br>"),
    }
}

fn render_html_math(out: &mut String, latex: &str, kind: MathKind) {
    if let Some(mathml) = render_mathml(latex, kind) {
        out.push_str(&mathml);
    } else {
        out.push_str("<code>");
        push_escaped_html(out, &fallback_math_source(latex, kind));
        out.push_str("</code>");
    }
}

const fn heading_html_tags(level: u8) -> (&'static str, &'static str) {
    match level {
        1 => ("<h1>", "</h1>"),
        2 => ("<h2>", "</h2>"),
        3 => ("<h3>", "</h3>"),
        4 => ("<h4>", "</h4>"),
        5 => ("<h5>", "</h5>"),
        _ => ("<h6>", "</h6>"),
    }
}

fn render_html_list(out: &mut String, start: Option<u64>, items: &[Vec<MdNode>]) {
    let close_tag = match start {
        None => {
            out.push_str("<ul>");
            "</ul>"
        }
        Some(1) => {
            out.push_str("<ol>");
            "</ol>"
        }
        Some(first) => {
            out.push_str("<ol start=\"");
            out.push_str(&first.to_string());
            out.push_str("\">");
            "</ol>"
        }
    };
    for item in items {
        out.push_str("<li>");
        if let [MdNode::Paragraph(children)] = item.as_slice() {
            render_html_nodes(out, children);
        } else {
            render_html_nodes(out, item);
        }
        out.push_str("</li>");
    }
    out.push_str(close_tag);
}

fn render_html_table(out: &mut String, head: &[Vec<MdNode>], rows: &[Vec<Vec<MdNode>>]) {
    out.push_str("<table>");
    if !head.is_empty() {
        out.push_str("<thead><tr>");
        for cell in head {
            out.push_str("<th>");
            render_html_nodes(out, cell);
            out.push_str("</th>");
        }
        out.push_str("</tr></thead>");
    }
    out.push_str("<tbody>");
    for row in rows {
        out.push_str("<tr>");
        for cell in row {
            out.push_str("<td>");
            render_html_nodes(out, cell);
            out.push_str("</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table>");
}

fn push_escaped_html(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use pulldown_cmark::LinkType;

    use super::{markdown_to_sanitized_html, safe_rich_copy_href};

    #[test]
    fn renders_headings_and_inline_formatting() {
        let md = "# Title\n\n## Sub\n\nText with **bold**, *italic*, ~~strike~~, and `code`.";
        let html = markdown_to_sanitized_html(md);
        assert_eq!(
            html,
            "<h1>Title</h1><h2>Sub</h2><p>Text with <strong>bold</strong>, <em>italic</em>, <del>strike</del>, and <code>code</code>.</p>"
        );
    }

    #[test]
    fn renders_all_heading_levels_rules_and_hard_breaks() {
        let md = "### H3\n#### H4\n##### H5\n###### H6\n\n---\n\nLine one\\\nLine two\nLine three";
        let html = markdown_to_sanitized_html(md);
        assert_eq!(
            html,
            "<h3>H3</h3><h4>H4</h4><h5>H5</h5><h6>H6</h6><hr><p>Line one<br>Line two Line three</p>"
        );
    }

    #[test]
    fn renders_email_autolinks_and_explicit_mailto_links() {
        let md = "Reach <team@example.com> or [email](mailto:team@example.com).";
        assert_eq!(
            markdown_to_sanitized_html(md),
            "<p>Reach <a href=\"mailto:team@example.com\">team@example.com</a> or <a href=\"mailto:team@example.com\">email</a>.</p>"
        );
        assert_eq!(
            safe_rich_copy_href(LinkType::Email, "team@example.com"),
            Some(String::from("mailto:team@example.com"))
        );
        assert_eq!(safe_rich_copy_href(LinkType::Email, ""), None);
        assert_eq!(safe_rich_copy_href(LinkType::Email, "mailto:"), None);
        assert_eq!(
            safe_rich_copy_href(LinkType::Email, "bad addr@example.com"),
            None
        );
        assert_eq!(
            safe_rich_copy_href(LinkType::Email, "bad\taddr@example.com"),
            None
        );
    }

    #[test]
    fn renders_nested_loose_and_ordered_start_lists() {
        assert_eq!(
            markdown_to_sanitized_html("- outer\n  - inner\n- second"),
            "<ul><li>outer<ul><li>inner</li></ul></li><li>second</li></ul>"
        );
        assert_eq!(
            markdown_to_sanitized_html("0. zero\n1. one"),
            "<ol start=\"0\"><li>zero</li><li>one</li></ol>"
        );
        assert_eq!(
            markdown_to_sanitized_html("1. first\n2. second"),
            "<ol><li>first</li><li>second</li></ol>"
        );
        assert_eq!(
            markdown_to_sanitized_html("3. third\n4. fourth"),
            "<ol start=\"3\"><li>third</li><li>fourth</li></ol>"
        );

        let loose = "- first para\n\n  second para\n\n- single para";
        assert_eq!(
            markdown_to_sanitized_html(loose),
            "<ul><li><p>first para</p><p>second para</p></li><li>single para</li></ul>"
        );
    }

    #[test]
    fn renders_blockquotes_and_fenced_code() {
        let md = "> quoted **note**\n\n```rust\nlet x = 1 < 2 && 3 > 2;\n```";
        assert_eq!(
            markdown_to_sanitized_html(md),
            "<blockquote><p>quoted <strong>note</strong></p></blockquote><pre><code>let x = 1 &lt; 2 &amp;&amp; 3 &gt; 2;</code></pre>"
        );
    }

    #[test]
    fn renders_tables_with_links_and_escaped_raw_html() {
        let md = concat!(
            "| Item | Content |\n",
            "| --- | --- |\n",
            "| Docs | [Guide](https://example.com/docs?a=1&b=2) |\n",
            "| Mail | <team@example.com> |\n",
            "| Raw | <script>alert(1)</script> & [bad](javascript:alert(1)) |",
        );
        assert_eq!(
            markdown_to_sanitized_html(md),
            concat!(
                "<table><thead><tr><th>Item</th><th>Content</th></tr></thead>",
                "<tbody>",
                "<tr><td>Docs</td><td><a href=\"https://example.com/docs?a=1&amp;b=2\">Guide</a></td></tr>",
                "<tr><td>Mail</td><td><a href=\"mailto:team@example.com\">team@example.com</a></td></tr>",
                "<tr><td>Raw</td><td>&lt;script&gt;alert(1)&lt;/script&gt; &amp; bad</td></tr>",
                "</tbody></table>",
            )
        );
    }

    #[test]
    fn neutralizes_raw_html_and_xss_payloads_exactly() {
        let md = "<script>alert(1)</script>\n\nHello <img src=x onerror=alert(1)> and <iframe src=\"https://example.com\"></iframe> and <div style=\"color:red\" onclick=\"alert(1)\">ok</div>";
        assert_eq!(
            markdown_to_sanitized_html(md),
            concat!(
                "&lt;script&gt;alert(1)&lt;/script&gt;\n",
                "<p>Hello &lt;img src=x onerror=alert(1)&gt; and ",
                "&lt;iframe src=&quot;https://example.com&quot;&gt;&lt;/iframe&gt; and ",
                "&lt;div style=&quot;color:red&quot; onclick=&quot;alert(1)&quot;&gt;ok&lt;/div&gt;</p>",
            )
        );
    }

    #[test]
    fn strips_unsafe_link_schemes_and_trims_valid_urls_exactly() {
        let md = concat!(
            "[js](javascript:alert(1)) ",
            "[mixed](JaVaScRiPt:alert(1)) ",
            "[entity](java&#09;script:alert(1)) ",
            "[proto](//evil.example) ",
            "[data](data:text/html,<script>alert(1)</script>) ",
            "[vb](vbscript:msgbox(1)) ",
            "[file](file:///etc/passwd) ",
            "[rel](/api/projects/p1/files/secret) ",
            "[empty](mailto:) ",
            "[space](<mailto: team@example.com>) ",
            "[padded](<  https://example.com  >) ",
            "<  https://example.com  > ",
            "<a href=\"javascript:alert(1)\">raw</a>",
        );
        assert_eq!(
            markdown_to_sanitized_html(md),
            concat!(
                "<p>js mixed entity proto data vb file rel empty space ",
                "<a href=\"https://example.com\">padded</a> ",
                "&lt;  <a href=\"https://example.com\">https://example.com</a>  &gt; ",
                "&lt;a href=&quot;javascript:alert(1)&quot;&gt;raw&lt;/a&gt;</p>",
            )
        );
    }

    #[test]
    fn renders_images_as_alt_text_without_img_tags() {
        let md = "See ![alt text](https://example.com/img.png) here.";
        assert_eq!(markdown_to_sanitized_html(md), "<p>See alt text here.</p>");
    }

    #[test]
    fn escapes_html_entities_and_special_characters() {
        let md = "5 < 10 & 10 > 5 with \"double\" and 'single' and &lt;script&gt;";
        assert_eq!(
            markdown_to_sanitized_html(md),
            "<p>5 &lt; 10 &amp; 10 &gt; 5 with &quot;double&quot; and &#39;single&#39; and &lt;script&gt;</p>"
        );
    }

    #[test]
    fn autolinks_bare_http_urls_in_rich_copy_without_linking_file_paths_or_unsafe_schemes() {
        let md = concat!(
            "Visit https://example.org/wiki/Conway's_Game_of_Life and ",
            "HTTP://EXAMPLE.COM/path?a=1&b=2. ",
            "Keep crates/web/src/lib.rs:42, /project/Cargo.toml, `https://example.com/code`, ",
            "file:///project/Cargo.toml, javascript:alert(1), and ",
            "![see https://example.com/alt](https://example.com/img.png) plain.",
        );
        assert_eq!(
            markdown_to_sanitized_html(md),
            concat!(
                "<p>Visit <a href=\"https://example.org/wiki/Conway&#39;s_Game_of_Life\">",
                "https://example.org/wiki/Conway&#39;s_Game_of_Life</a> and ",
                "<a href=\"HTTP://EXAMPLE.COM/path?a=1&amp;b=2\">HTTP://EXAMPLE.COM/path?a=1&amp;b=2</a>. ",
                "Keep crates/web/src/lib.rs:42, /project/Cargo.toml, <code>https://example.com/code</code>, ",
                "file:///project/Cargo.toml, javascript:alert(1), and ",
                "see https://example.com/alt plain.</p>",
            )
        );
    }

    #[test]
    fn renders_math_and_safe_fallbacks_in_rich_copy_html() {
        let html = markdown_to_sanitized_html(
            "3. **$O(N)$ whole**\n\n$$\\frac{1}{2}$$\n\nBroken $\\frac{1}$ and $\\href{javascript:alert(1)}{click}$ and $5 and $10.",
        );
        assert!(html.contains("<ol start=\"3\"><li><strong><math>"));
        assert!(html.contains("<math display=\"block\">"));
        assert!(html.contains("<code>$\\frac{1}$</code>"));
        assert!(html.contains("<code>$\\href{javascript:alert(1)}{click}$</code>"));
        assert!(html.contains("and $5 and $10."));
        assert!(!html.to_ascii_lowercase().contains("<a href=\"javascript:"));
    }
}
