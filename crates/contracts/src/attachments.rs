// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SAFE_INLINE_IMAGE_MEDIA_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/avif",
];
pub const MODEL_INLINE_IMAGE_MEDIA_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/webp", "image/gif"];
pub const SNIFF_HEADER_BYTES: usize = 64;
pub const DRAFT_SNIFF_HEADER_BYTES: usize = 512;

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const GIF87A_MAGIC: &[u8; 6] = b"GIF87a";
const GIF89A_MAGIC: &[u8; 6] = b"GIF89a";
const PDF_MAGIC: &[u8; 5] = b"%PDF-";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttachmentBlockDto {
    pub storage_name: String,
    pub display_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub is_image: bool,
}

#[must_use]
pub fn is_safe_inline_image(media_type: &str) -> bool {
    let trimmed = media_type.trim();
    SAFE_INLINE_IMAGE_MEDIA_TYPES
        .iter()
        .any(|allowed| trimmed.eq_ignore_ascii_case(allowed))
}

#[must_use]
pub fn is_model_inline_image(media_type: &str) -> bool {
    let trimmed = media_type.trim();
    MODEL_INLINE_IMAGE_MEDIA_TYPES
        .iter()
        .any(|allowed| trimmed.eq_ignore_ascii_case(allowed))
}

#[must_use]
pub fn sniff_attachment_media_type(file_name: &str, header: &[u8]) -> &'static str {
    sniff_magic_media_type(header)
        .unwrap_or_else(|| fallback_non_image_media_type(file_name, false))
}

#[must_use]
pub fn sniff_draft_media_type(file_name: &str, header: &[u8]) -> &'static str {
    if let Some(magic) = sniff_magic_media_type(header) {
        return magic;
    }
    if looks_like_html_document(header) {
        return "text/html";
    }
    fallback_non_image_media_type(file_name, true)
}

#[must_use]
pub fn is_html_draft_file_name(file_name: &str) -> bool {
    Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("html")
                || ext.eq_ignore_ascii_case("htm")
                || ext.eq_ignore_ascii_case("xhtml")
                || ext.eq_ignore_ascii_case("xht")
        })
}

const HTML_OPENING_TAGS: [&[u8]; 9] = [
    b"<html",
    b"<head",
    b"<body",
    b"<title",
    b"<style",
    b"<script",
    b"<meta",
    b"<link",
    b"<!doctype",
];

fn looks_like_html_document(header: &[u8]) -> bool {
    if header.is_empty() || header.contains(&0) {
        return false;
    }
    let mut rest = header.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(header);
    loop {
        let trimmed = trim_leading_ascii_ws(rest);
        if let Some(after_comment_open) = trimmed.strip_prefix(b"<!--") {
            let Some(end_idx) = find_subslice(after_comment_open, b"-->") else {
                return false;
            };
            rest = &after_comment_open[end_idx + 3..];
            continue;
        }
        rest = trimmed;
        break;
    }
    if has_html_doctype_prefix(rest) {
        return true;
    }
    HTML_OPENING_TAGS
        .iter()
        .any(|tag| has_html_tag_prefix(rest, tag))
}

fn trim_leading_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, tail)) = bytes.split_first() {
        if matches!(first, b' ' | b'\t' | b'\n' | b'\r' | 0x0C) {
            bytes = tail;
        } else {
            break;
        }
    }
    bytes
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn has_html_doctype_prefix(bytes: &[u8]) -> bool {
    let Some(prefix) = bytes.get(..14) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(b"<!doctype html") {
        return false;
    }
    match bytes.get(14) {
        None => true,
        Some(&next) => matches!(next, b' ' | b'\t' | b'\n' | b'\r' | 0x0C | b'>'),
    }
}

fn has_html_tag_prefix(bytes: &[u8], tag: &[u8]) -> bool {
    let Some(prefix) = bytes.get(..tag.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(tag) {
        return false;
    }
    match bytes.get(tag.len()) {
        None => true,
        Some(&next) => matches!(next, b' ' | b'\t' | b'\n' | b'\r' | 0x0C | b'>' | b'/'),
    }
}

fn sniff_magic_media_type(header: &[u8]) -> Option<&'static str> {
    if header.starts_with(&PNG_MAGIC) {
        return Some("image/png");
    }
    if header.starts_with(&JPEG_MAGIC) {
        return Some("image/jpeg");
    }
    if header.starts_with(GIF87A_MAGIC) || header.starts_with(GIF89A_MAGIC) {
        return Some("image/gif");
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if is_avif_header(header) {
        return Some("image/avif");
    }
    if header.starts_with(PDF_MAGIC) {
        return Some("application/pdf");
    }
    None
}

fn is_avif_header(header: &[u8]) -> bool {
    if header.len() < 16 || &header[4..8] != b"ftyp" {
        return false;
    }
    let box_size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let (major_offset, ftyp_end) = if box_size == 1 {
        if header.len() < 24 {
            return false;
        }
        let large_size = u64::from_be_bytes([
            header[8], header[9], header[10], header[11], header[12], header[13], header[14],
            header[15],
        ]);
        if large_size < 24 {
            return false;
        }
        let end = usize::try_from(large_size)
            .unwrap_or(header.len())
            .min(header.len());
        (16, end)
    } else {
        if box_size != 0 && box_size < 16 {
            return false;
        }
        let end = if box_size == 0 {
            header.len()
        } else {
            usize::try_from(box_size)
                .unwrap_or(header.len())
                .min(header.len())
        };
        (8, end)
    };
    if is_avif_brand(&header[major_offset..major_offset + 4]) {
        return true;
    }
    let mut offset = major_offset + 8;
    while offset + 4 <= ftyp_end {
        if is_avif_brand(&header[offset..offset + 4]) {
            return true;
        }
        offset += 4;
    }
    false
}

fn is_avif_brand(brand: &[u8]) -> bool {
    brand == b"avif" || brand == b"avis"
}

fn fallback_non_image_media_type(file_name: &str, include_document_types: bool) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("html" | "htm" | "xhtml" | "xht") if include_document_types => "text/html",
        Some("svg") if include_document_types => "image/svg+xml",
        Some("md" | "markdown") if include_document_types => "text/markdown",
        Some(
            "txt" | "md" | "markdown" | "log" | "csv" | "tsv" | "toml" | "yaml" | "yml" | "rs"
            | "py" | "go" | "c" | "cc" | "cpp" | "h" | "hpp" | "java" | "kt" | "nix" | "sql" | "sh"
            | "bash" | "zsh" | "lua" | "rb" | "css" | "scss" | "ts" | "tsx",
        ) => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_html_draft_file_name, is_model_inline_image, is_safe_inline_image,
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
            sniff_attachment_media_type(
                "pic.avif",
                b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00mif1"
            ),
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
        assert!(!is_html_draft_file_name("notes.md"));
        assert!(!is_html_draft_file_name("mockup.png"));
    }
}
