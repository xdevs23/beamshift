// SPDX-License-Identifier: AGPL-3.0-only

use super::{
    DRAFT_SNIFF_HEADER_BYTES, is_html_draft_file_name, is_model_inline_image, is_safe_inline_image,
    sniff_attachment_media_type, sniff_draft_media_type,
};

#[test]
fn model_inline_image_excludes_avif_while_browser_safe_allows_it() {
    for allowed in [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "IMAGE/WEBP",
        " image/png ",
    ] {
        assert!(is_model_inline_image(allowed), "expected {allowed} allowed");
    }
    for rejected in [
        "image/avif",
        "IMAGE/AVIF",
        "image/svg+xml",
        "application/pdf",
        "text/plain",
        "",
    ] {
        assert!(
            !is_model_inline_image(rejected),
            "expected {rejected} rejected"
        );
    }
}

#[test]
fn safe_inline_image_accepts_only_verified_raster_types() {
    for allowed in [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "image/avif",
        "IMAGE/PNG",
        "IMAGE/AVIF",
        " image/jpeg ",
    ] {
        assert!(is_safe_inline_image(allowed), "expected {allowed} allowed");
    }
    for rejected in [
        "image/svg+xml",
        "text/html",
        "application/xml",
        "text/javascript",
        "application/pdf",
        "application/octet-stream",
        "image/png; charset=utf-8",
        "",
    ] {
        assert!(
            !is_safe_inline_image(rejected),
            "expected {rejected} rejected"
        );
    }
}

#[test]
fn sniffs_only_verified_raster_magic_bytes_as_inline_images() {
    assert_eq!(
        sniff_attachment_media_type("file.bin", b"\x89PNG\r\n\x1a\nrest"),
        "image/png"
    );
    assert_eq!(
        sniff_attachment_media_type("photo", b"\xFF\xD8\xFF\xE0jpeg"),
        "image/jpeg"
    );
    assert_eq!(
        sniff_attachment_media_type("anim.gif", b"GIF89a\x01\x00"),
        "image/gif"
    );
    assert_eq!(
        sniff_attachment_media_type("pic.webp", b"RIFF\x24\x00\x00\x00WEBPVP8 "),
        "image/webp"
    );
    assert_eq!(
        sniff_attachment_media_type("pic.avif", b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00mif1"),
        "image/avif"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "seq.avif",
            b"\x00\x00\x00\x18ftypavis\x00\x00\x00\x00msf1avif"
        ),
        "image/avif"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "compat.bin",
            b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00miafavif"
        ),
        "image/avif"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "wide64.avif",
            b"\x00\x00\x00\x01ftyp\x00\x00\x00\x00\x00\x00\x00\x20avif\x00\x00\x00\x00mif1miaf"
        ),
        "image/avif"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "wide64-compat.bin",
            b"\x00\x00\x00\x01ftyp\x00\x00\x00\x00\x00\x00\x00\x20mif1\x00\x00\x00\x00miafavif"
        ),
        "image/avif"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "wide64-mp4.mp4",
            b"\x00\x00\x00\x01ftyp\x00\x00\x00\x00\x00\x00\x00\x20isom\x00\x00\x02\x00isommp41"
        ),
        "application/octet-stream"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "wide64-short.bin",
            b"\x00\x00\x00\x01ftyp\x00\x00\x00\x00\x00\x00\x00\x10avif\x00\x00\x00\x00"
        ),
        "application/octet-stream"
    );
    assert_eq!(
        sniff_attachment_media_type(
            "movie.mp4",
            b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41"
        ),
        "application/octet-stream"
    );
    assert_eq!(
        sniff_attachment_media_type("doc.pdf", b"%PDF-1.7\n"),
        "application/pdf"
    );

    let spoofed_svg =
        sniff_attachment_media_type("fake.png", b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e");
    assert!(!is_safe_inline_image(spoofed_svg));
    let spoofed_avif =
        sniff_attachment_media_type("fake.avif", b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e");
    assert!(!is_safe_inline_image(spoofed_avif));
    let spoofed_html = sniff_attachment_media_type("fake.jpg", b"<html><script></script>");
    assert!(!is_safe_inline_image(spoofed_html));
    let real_svg = sniff_attachment_media_type("vector.svg", b"\x3csvg\x3e\x3c/svg\x3e");
    assert_eq!(real_svg, "application/octet-stream");
    assert!(!is_safe_inline_image(real_svg));
}

#[test]
fn sniffs_draft_document_types_while_keeping_magic_precedence() {
    assert_eq!(
        sniff_draft_media_type("page.html", b"<!doctype html>"),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type("page.HTM", b"<h1>Hi</h1>"),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type("diagram.svg", b"\x3csvg\x3e\x3c/svg\x3e"),
        "image/svg+xml"
    );
    assert_eq!(
        sniff_draft_media_type("spec.md", b"# Spec"),
        "text/markdown"
    );
    assert_eq!(sniff_draft_media_type("notes.txt", b"hello"), "text/plain");
    assert_eq!(
        sniff_draft_media_type("spoof.html", b"\x89PNG\r\n\x1a\npayload"),
        "image/png"
    );
    assert_eq!(
        sniff_attachment_media_type("page.html", b"<!doctype html>"),
        "application/octet-stream"
    );
    assert_eq!(
        sniff_attachment_media_type("spec.md", b"# Spec"),
        "text/plain"
    );
}

#[test]
fn sniffs_html_content_regardless_of_extension_without_misclassifying_non_html() {
    assert_eq!(
        sniff_draft_media_type("disguised.txt", b"  <!DOCTYPE html>\n<html><body>Hi</body>"),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type(
            "bom-comment.md",
            b"\xEF\xBB\xBF<!-- draft header -->\n<html lang=\"en\"><body>Hi</body></html>"
        ),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type("fragment.bin", b"<style>body{color:red}</style>"),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type("page.xhtml", b"<div>Hello</div>"),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type("icon.svg", b"<!-- icon -->\n<svg><style></style></svg>"),
        "image/svg+xml"
    );
    assert_eq!(
        sniff_draft_media_type("notes.txt", b"Plain text mentioning <html> in the middle"),
        "text/plain"
    );
    assert_eq!(
        sniff_draft_media_type("binary.txt", b"\x00<!doctype html>"),
        "text/plain"
    );
    assert!(is_html_draft_file_name("drafts/screen.html"));
    assert!(is_html_draft_file_name("SCREEN.HTM"));
    assert!(is_html_draft_file_name("screen.xhtml"));
    assert!(is_html_draft_file_name("screen.xht"));
    assert!(!is_html_draft_file_name("notes.md"));
    assert!(!is_html_draft_file_name("mockup.png"));
}

#[test]
fn sniffs_long_leading_comments_xml_prologs_body_tags_and_rejects_svg_doctype() {
    let mut long_comment_html = b"<!-- ".to_vec();
    long_comment_html.extend(std::iter::repeat_n(b'x', 600));
    long_comment_html.extend_from_slice(b" -->\n<html><body>Smuggled</body></html>");
    assert_eq!(
        sniff_draft_media_type("smuggled.txt", &long_comment_html),
        "text/html"
    );

    let mut unterminated_comment = b"<!-- ".to_vec();
    unterminated_comment.extend(std::iter::repeat_n(b'y', DRAFT_SNIFF_HEADER_BYTES));
    assert_eq!(
        sniff_draft_media_type(
            "unterminated.md",
            &unterminated_comment[..DRAFT_SNIFF_HEADER_BYTES]
        ),
        "text/html"
    );

    assert_eq!(
        sniff_draft_media_type(
            "xhtml-prolog.txt",
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE html>\n<html></html>"
        ),
        "text/html"
    );
    assert_eq!(
        sniff_draft_media_type(
            "svg-doctype.svg",
            concat!(
                "<?xml version=\"1.0\"?>\n<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n<",
                "svg><style>path{fill:red}</style></",
                "svg>"
            )
            .as_bytes()
        ),
        "image/svg+xml"
    );
    assert_eq!(
        sniff_draft_media_type(
            "svg-doctype.txt",
            concat!(
                "<!DOCTYPE svg><",
                "svg><style>rect{fill:blue}</style></",
                "svg>"
            )
            .as_bytes()
        ),
        "text/plain"
    );

    for body_tag_snippet in [
        b"<section class=\"hero\">Hi</section>".as_slice(),
        b"<main>Content</main>".as_slice(),
        b"<header>Top</header>".as_slice(),
        b"<nav>Links</nav>".as_slice(),
        b"<article>Post</article>".as_slice(),
        b"<aside>Side</aside>".as_slice(),
        b"<form><input></form>".as_slice(),
        b"<table><tr><td>1</td></tr></table>".as_slice(),
        b"<div>Box</div>".as_slice(),
        b"<script>console.log(1)</script>".as_slice(),
    ] {
        assert_eq!(
            sniff_draft_media_type("fragment.txt", body_tag_snippet),
            "text/html",
            "expected HTML classification for {:?}",
            std::str::from_utf8(body_tag_snippet)
        );
    }
}
