// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_contracts::{MAX_INLINE_IMAGE_BYTES, is_safe_inline_image};

pub(super) const MAX_MCP_IMAGE_RAW_BYTES: u64 = MAX_INLINE_IMAGE_BYTES;
pub(super) const MAX_MCP_TEXT_BYTES: usize = 256 * 1024;

const MAX_MCP_IMAGE_READ_CAP: u64 = MAX_MCP_IMAGE_RAW_BYTES + 1;
const MAX_UTF8_CHAR_BYTES: usize = 4;

pub(super) enum LoadedInlineImage {
    Inline { size_bytes: u64, data: String },
    Oversized { size_bytes: u64 },
}

pub(super) enum TextPageRead {
    Text {
        content: String,
        truncated: bool,
        next_offset_bytes: Option<u64>,
    },
    Binary,
}

pub(super) enum ReadTextPageError {
    OffsetOutOfRange { offset_bytes: u64, size_bytes: u64 },
    OffsetNotCharBoundary { offset_bytes: u64 },
    MaxBytesTooSmall { max_bytes: usize, offset_bytes: u64 },
    Io(io::Error),
}

pub(super) struct Utf8StrPage<'a> {
    pub(super) content: &'a str,
    pub(super) size_bytes: u64,
    pub(super) offset_bytes: u64,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<u64>,
}

pub(super) enum StrPageError {
    OffsetOutOfRange { offset_bytes: u64, size_bytes: u64 },
    OffsetNotCharBoundary { offset_bytes: u64 },
    MaxBytesTooSmall { max_bytes: usize, offset_bytes: u64 },
    ByteCountOverflow,
}

pub(super) fn paginate_utf8_str(
    text: &str,
    offset_bytes: u64,
    max_bytes: usize,
) -> Result<Utf8StrPage<'_>, StrPageError> {
    let size_bytes = u64::try_from(text.len()).map_err(|_| StrPageError::ByteCountOverflow)?;
    if offset_bytes > size_bytes {
        return Err(StrPageError::OffsetOutOfRange {
            offset_bytes,
            size_bytes,
        });
    }
    let Ok(start) = usize::try_from(offset_bytes) else {
        return Err(StrPageError::OffsetOutOfRange {
            offset_bytes,
            size_bytes,
        });
    };
    if !text.is_char_boundary(start) {
        return Err(StrPageError::OffsetNotCharBoundary { offset_bytes });
    }
    if start == text.len() {
        return Ok(Utf8StrPage {
            content: "",
            size_bytes,
            offset_bytes,
            truncated: false,
            next_offset_bytes: None,
        });
    }
    let remaining = &text[start..];
    if remaining.len() <= max_bytes {
        return Ok(Utf8StrPage {
            content: remaining,
            size_bytes,
            offset_bytes,
            truncated: false,
            next_offset_bytes: None,
        });
    }
    let mut end = max_bytes;
    while end > 0 && !remaining.is_char_boundary(end) {
        end -= 1;
    }
    if end == 0 {
        return Err(StrPageError::MaxBytesTooSmall {
            max_bytes,
            offset_bytes,
        });
    }
    let content = &remaining[..end];
    let consumed = u64::try_from(end).map_err(|_| StrPageError::ByteCountOverflow)?;
    let next_offset = offset_bytes
        .checked_add(consumed)
        .ok_or(StrPageError::ByteCountOverflow)?;
    Ok(Utf8StrPage {
        content,
        size_bytes,
        offset_bytes,
        truncated: true,
        next_offset_bytes: Some(next_offset),
    })
}

enum Utf8PageDecode {
    Valid(String),
    CharExceedsMaxBytes,
    InvalidUtf8,
}

pub(super) fn is_text_candidate_media_type(media_type: &str) -> bool {
    !media_type.eq_ignore_ascii_case("application/pdf") && !is_safe_inline_image(media_type)
}

pub(super) fn read_inline_image(file: &mut File, size_bytes: u64) -> io::Result<LoadedInlineImage> {
    if size_bytes > MAX_MCP_IMAGE_RAW_BYTES {
        return Ok(LoadedInlineImage::Oversized { size_bytes });
    }
    let mut bytes = Vec::new();
    let read_bytes = file
        .by_ref()
        .take(MAX_MCP_IMAGE_READ_CAP)
        .read_to_end(&mut bytes)?;
    let actual_len = usize_to_u64(read_bytes)?;
    if actual_len > MAX_MCP_IMAGE_RAW_BYTES {
        return Ok(LoadedInlineImage::Oversized {
            size_bytes: actual_len,
        });
    }
    Ok(LoadedInlineImage::Inline {
        size_bytes: actual_len,
        data: BASE64_STANDARD.encode(&bytes),
    })
}

pub(super) fn read_bounded_utf8_prefix(
    file: &mut File,
    max_bytes: usize,
) -> io::Result<Option<(String, bool)>> {
    let buf = read_capped_text_window(file, max_bytes)?;
    match decode_utf8_window(&buf, max_bytes) {
        Utf8PageDecode::Valid(content) => {
            let truncated = buf.len() > content.len();
            Ok(Some((content, truncated)))
        }
        Utf8PageDecode::CharExceedsMaxBytes | Utf8PageDecode::InvalidUtf8 => Ok(None),
    }
}

pub(super) fn read_utf8_text_page(
    file: &mut File,
    size_bytes: u64,
    offset_bytes: u64,
    max_bytes: usize,
) -> Result<TextPageRead, ReadTextPageError> {
    if offset_bytes > size_bytes {
        return Err(ReadTextPageError::OffsetOutOfRange {
            offset_bytes,
            size_bytes,
        });
    }
    if offset_bytes == size_bytes {
        return Ok(TextPageRead::Text {
            content: String::new(),
            truncated: false,
            next_offset_bytes: None,
        });
    }

    let pos = file
        .seek(SeekFrom::Start(offset_bytes))
        .map_err(ReadTextPageError::Io)?;
    if pos != offset_bytes {
        return Err(ReadTextPageError::Io(io::Error::other(
            "failed to seek file to requested offset",
        )));
    }

    let buf = read_capped_text_window(file, max_bytes).map_err(ReadTextPageError::Io)?;
    if buf.is_empty() {
        let actual_size = file.seek(SeekFrom::End(0)).map_err(ReadTextPageError::Io)?;
        if offset_bytes > actual_size {
            return Err(ReadTextPageError::OffsetOutOfRange {
                offset_bytes,
                size_bytes: actual_size,
            });
        }
        return Ok(TextPageRead::Text {
            content: String::new(),
            truncated: false,
            next_offset_bytes: None,
        });
    }

    if offset_bytes > 0 && is_utf8_continuation_byte(buf[0]) {
        if offset_splits_utf8_char(file, offset_bytes).map_err(ReadTextPageError::Io)? {
            return Err(ReadTextPageError::OffsetNotCharBoundary { offset_bytes });
        }
        return Ok(TextPageRead::Binary);
    }

    match decode_utf8_window(&buf, max_bytes) {
        Utf8PageDecode::Valid(content) => {
            let consumed = usize_to_u64(content.len()).map_err(ReadTextPageError::Io)?;
            let next_offset = offset_bytes.checked_add(consumed).ok_or_else(|| {
                ReadTextPageError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "byte offset overflow",
                ))
            })?;
            let truncated = buf.len() > content.len();
            Ok(TextPageRead::Text {
                content,
                truncated,
                next_offset_bytes: truncated.then_some(next_offset),
            })
        }
        Utf8PageDecode::CharExceedsMaxBytes => Err(ReadTextPageError::MaxBytesTooSmall {
            max_bytes,
            offset_bytes,
        }),
        Utf8PageDecode::InvalidUtf8 => Ok(TextPageRead::Binary),
    }
}

fn read_capped_text_window(file: &mut File, max_bytes: usize) -> io::Result<Vec<u8>> {
    let cap_usize = max_bytes
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "max_bytes overflow"))?
        .max(MAX_UTF8_CHAR_BYTES);
    let read_cap = usize_to_u64(cap_usize)?;
    let mut buf = Vec::new();
    let read_bytes = file.by_ref().take(read_cap).read_to_end(&mut buf)?;
    if read_bytes == 0 {
        return Ok(Vec::new());
    }
    Ok(buf)
}

fn decode_utf8_window(buf: &[u8], max_bytes: usize) -> Utf8PageDecode {
    let window_len = buf.len().min(max_bytes);
    let window = &buf[..window_len];
    if window.contains(&0) {
        return Utf8PageDecode::InvalidUtf8;
    }
    let has_more_after_window = buf.len() > window_len;
    match std::str::from_utf8(window) {
        Ok(valid) => Utf8PageDecode::Valid(valid.to_owned()),
        Err(err) if has_more_after_window && err.error_len().is_none() => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to == 0 {
                if starts_with_valid_utf8_char(buf) {
                    Utf8PageDecode::CharExceedsMaxBytes
                } else {
                    Utf8PageDecode::InvalidUtf8
                }
            } else {
                match std::str::from_utf8(&window[..valid_up_to]) {
                    Ok(valid) => Utf8PageDecode::Valid(valid.to_owned()),
                    Err(_) => Utf8PageDecode::InvalidUtf8,
                }
            }
        }
        Err(_) => Utf8PageDecode::InvalidUtf8,
    }
}

fn starts_with_valid_utf8_char(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(MAX_UTF8_CHAR_BYTES)];
    match std::str::from_utf8(probe) {
        Ok(valid) => !valid.is_empty(),
        Err(err) => err.valid_up_to() > 0,
    }
}

const fn is_utf8_continuation_byte(byte: u8) -> bool {
    (byte & 0b1100_0000) == 0b1000_0000
}

fn offset_splits_utf8_char(file: &mut File, offset_bytes: u64) -> io::Result<bool> {
    let start = offset_bytes.saturating_sub(3);
    let rel_offset = usize::try_from(offset_bytes - start)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "probe offset exceeds usize"))?;
    if rel_offset == 0 {
        return Ok(false);
    }
    let pos = file.seek(SeekFrom::Start(start))?;
    if pos != start {
        return Err(io::Error::other(
            "failed to seek file for UTF-8 boundary check",
        ));
    }
    let mut probe = [0_u8; 6];
    let probe_target = rel_offset + 3;
    let mut filled = 0_usize;
    while filled < probe_target {
        match file.read(&mut probe[filled..probe_target]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    if filled <= rel_offset {
        return Ok(false);
    }
    for lead_idx in 0..rel_offset {
        let Some(&lead_byte) = probe.get(lead_idx) else {
            break;
        };
        if is_utf8_continuation_byte(lead_byte) {
            continue;
        }
        let Some(remaining) = filled.checked_sub(lead_idx) else {
            break;
        };
        let max_len = remaining.min(MAX_UTF8_CHAR_BYTES);
        for char_len in 2..=max_len {
            if lead_idx + char_len <= rel_offset {
                continue;
            }
            if let Some(candidate) = probe.get(lead_idx..lead_idx + char_len)
                && let Ok(text) = std::str::from_utf8(candidate)
                && text.chars().count() == 1
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn usize_to_u64(value: usize) -> io::Result<u64> {
    u64::try_from(value)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "byte count exceeds u64"))
}
