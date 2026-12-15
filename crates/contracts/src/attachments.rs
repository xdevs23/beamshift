// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SAFE_INLINE_IMAGE_MEDIA_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/webp", "image/gif"];
pub const SNIFF_HEADER_BYTES: usize = 64;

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
pub fn sniff_attachment_media_type(file_name: &str, header: &[u8]) -> &'static str {
    if header.starts_with(&PNG_MAGIC) {
        return "image/png";
    }
    if header.starts_with(&JPEG_MAGIC) {
        return "image/jpeg";
    }
    if header.starts_with(GIF87A_MAGIC) || header.starts_with(GIF89A_MAGIC) {
        return "image/gif";
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return "image/webp";
    }
    if header.starts_with(PDF_MAGIC) {
        return "application/pdf";
    }
    fallback_non_image_media_type(file_name)
}

fn fallback_non_image_media_type(file_name: &str) -> &'static str {
    let ext = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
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
    use super::{is_safe_inline_image, sniff_attachment_media_type};

    #[test]
    fn safe_inline_image_accepts_only_verified_raster_types() {
        for allowed in [
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/gif",
            "IMAGE/PNG",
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
            sniff_attachment_media_type("doc.pdf", b"%PDF-1.7\n"),
            "application/pdf"
        );

        let spoofed_svg =
            sniff_attachment_media_type("fake.png", b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e");
        assert!(!is_safe_inline_image(spoofed_svg));
        let spoofed_html = sniff_attachment_media_type("fake.jpg", b"<html><script></script>");
        assert!(!is_safe_inline_image(spoofed_html));
        let real_svg = sniff_attachment_media_type("vector.svg", b"\x3csvg\x3e\x3c/svg\x3e");
        assert_eq!(real_svg, "application/octet-stream");
        assert!(!is_safe_inline_image(real_svg));
    }
}
