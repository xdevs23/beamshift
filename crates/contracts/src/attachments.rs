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
pub const HTML_DRAFT_EXTENSIONS: [&str; 4] = ["html", "htm", "xhtml", "xht"];
pub const MAX_INLINE_IMAGE_BYTES: u64 = 11 * 1024 * 1024;
pub const SNIFF_HEADER_BYTES: usize = 64;
pub const DRAFT_SNIFF_HEADER_BYTES: usize = 8192;

const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const JPEG_MAGIC: [u8; 3] = [0xFF, 0xD8, 0xFF];
const GIF87A_MAGIC: &[u8; 6] = b"GIF87a";
const GIF89A_MAGIC: &[u8; 6] = b"GIF89a";
const PDF_MAGIC: &[u8; 5] = b"%PDF-";

const HTML_OPENING_TAGS: [&[u8]; 19] = [
    b"<html",
    b"<head",
    b"<body",
    b"<title",
    b"<style",
    b"<script",
    b"<meta",
    b"<link",
    b"<div",
    b"<section",
    b"<main",
    b"<header",
    b"<nav",
    b"<article",
    b"<aside",
    b"<form",
    b"<table",
    b"<footer",
    b"<iframe",
];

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
            HTML_DRAFT_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

fn looks_like_html_document(header: &[u8]) -> bool {
    if header.is_empty() || header.contains(&0) {
        return false;
    }
    let mut rest = header.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(header);
    loop {
        let trimmed = trim_leading_ascii_ws(rest);
        if let Some(after_comment_open) = trimmed.strip_prefix(b"<!--") {
            let Some(end_idx) = find_subslice(after_comment_open, b"-->") else {
                return true;
            };
            rest = &after_comment_open[end_idx + 3..];
            continue;
        }
        if has_xml_prolog_prefix(trimmed) {
            let after_pi_open = &trimmed[2..];
            let Some(end_idx) = find_subslice(after_pi_open, b"?>") else {
                return true;
            };
            rest = &after_pi_open[end_idx + 2..];
            continue;
        }
        rest = trimmed;
        break;
    }
    if has_doctype_target_prefix(rest, b"svg") || has_html_tag_prefix(rest, b"<svg") {
        return false;
    }
    if has_doctype_target_prefix(rest, b"html") {
        return true;
    }
    HTML_OPENING_TAGS
        .iter()
        .any(|tag| has_html_tag_prefix(rest, tag))
}

fn has_xml_prolog_prefix(bytes: &[u8]) -> bool {
    let Some(prefix) = bytes.get(..5) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(b"<?xml") {
        return false;
    }
    match bytes.get(5) {
        None => true,
        Some(&next) => is_ascii_html_ws(next) || next == b'?',
    }
}

const fn is_ascii_html_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
}

fn trim_leading_ascii_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, tail)) = bytes.split_first() {
        if is_ascii_html_ws(first) {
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

fn has_doctype_target_prefix(bytes: &[u8], target: &[u8]) -> bool {
    let Some(prefix) = bytes.get(..9) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(b"<!doctype") {
        return false;
    }
    let after_doctype = &bytes[9..];
    let after_ws = trim_leading_ascii_ws(after_doctype);
    if after_ws.len() == after_doctype.len() {
        return false;
    }
    let Some(target_slice) = after_ws.get(..target.len()) else {
        return false;
    };
    if !target_slice.eq_ignore_ascii_case(target) {
        return false;
    }
    match after_ws.get(target.len()) {
        None => true,
        Some(&next) => is_ascii_html_ws(next) || matches!(next, b'>' | b'/'),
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
        Some(&next) => is_ascii_html_ws(next) || matches!(next, b'>' | b'/'),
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
    if include_document_types && is_html_draft_file_name(file_name) {
        return "text/html";
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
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
mod tests;
