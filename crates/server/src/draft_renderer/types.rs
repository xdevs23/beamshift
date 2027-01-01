// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::str::FromStr;

use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

pub const MAX_HTML_DRAFT_BYTES: u64 = 4 * 1024 * 1024;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_IHDR_TAG: [u8; 4] = *b"IHDR";
const PNG_IHDR_MIN_BYTES: usize = 24;

pub struct AbortOnDrop(JoinHandle<()>);

impl AbortOnDrop {
    #[must_use]
    pub const fn new(handle: JoinHandle<()>) -> Self {
        Self(handle)
    }

    pub fn abort(&self) {
        self.0.abort();
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftRenderLayout {
    Desktop,
    Mobile,
}

impl DraftRenderLayout {
    pub const ALL: [Self; 2] = [Self::Desktop, Self::Mobile];
    pub const ALL_NAMES: [&'static str; 2] = ["desktop", "mobile"];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
        }
    }

    #[must_use]
    pub const fn viewport(self) -> (u32, u32) {
        match self {
            Self::Desktop => (1920, 960),
            Self::Mobile => (390, 844),
        }
    }

    #[must_use]
    pub const fn is_mobile(self) -> bool {
        matches!(self, Self::Mobile)
    }
}

impl fmt::Display for DraftRenderLayout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRenderLayoutParseError {
    pub raw: String,
}

impl fmt::Display for DraftRenderLayoutParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft layout '{}'", self.raw)
    }
}

impl Error for DraftRenderLayoutParseError {}

impl FromStr for DraftRenderLayout {
    type Err = DraftRenderLayoutParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "desktop" => Ok(Self::Desktop),
            "mobile" => Ok(Self::Mobile),
            other => Err(DraftRenderLayoutParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DraftRenderTheme {
    #[default]
    Dark,
    Light,
}

impl DraftRenderTheme {
    pub const ALL: [Self; 2] = [Self::Dark, Self::Light];
    pub const ALL_NAMES: [&'static str; 2] = ["dark", "light"];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

impl fmt::Display for DraftRenderTheme {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftRenderThemeParseError {
    pub raw: String,
}

impl fmt::Display for DraftRenderThemeParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft theme '{}'", self.raw)
    }
}

impl Error for DraftRenderThemeParseError {}

impl FromStr for DraftRenderTheme {
    type Err = DraftRenderThemeParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "dark" => Ok(Self::Dark),
            "light" => Ok(Self::Light),
            other => Err(DraftRenderThemeParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DraftRenderRequest<'a> {
    pub html_bytes: &'a [u8],
    pub layouts: Vec<DraftRenderLayout>,
    pub theme: DraftRenderTheme,
    pub state: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedDraftImage {
    pub layout: DraftRenderLayout,
    pub theme: DraftRenderTheme,
    pub state: Option<String>,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedDraftBatch {
    pub renders: Vec<RenderedDraftImage>,
    pub available_states: Vec<String>,
}

#[derive(Debug)]
pub enum DraftRenderError {
    ChromiumNotFound,
    BlankState,
    HtmlOversized {
        size_bytes: u64,
    },
    ImageOversized {
        layout: DraftRenderLayout,
        size_bytes: u64,
    },
    UnknownState {
        requested: String,
        available: Vec<String>,
    },
    TimedOut {
        timeout_secs: u64,
    },
    InvalidPng,
    LoopbackServer(io::Error),
    ProfileDir(io::Error),
    CacheIo(io::Error),
    ChromiumSpawn(io::Error),
    ChromiumExited {
        detail: String,
    },
    Pipe(io::Error),
    Json(serde_json::Error),
    Protocol {
        method: String,
        detail: String,
    },
    StateScriptFailed {
        state: String,
        detail: String,
    },
    SemaphoreClosed,
}

impl fmt::Display for DraftRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChromiumNotFound => formatter.write_str(
                "HTML draft rendering is unavailable: no Chromium executable was found (set BEAMSHIFT_CHROMIUM_BIN or install chromium on PATH).",
            ),
            Self::BlankState => {
                formatter.write_str("Invalid tool arguments: state cannot be blank.")
            }
            Self::HtmlOversized { size_bytes } => write!(
                formatter,
                "HTML draft ({size_bytes} bytes) exceeds the {MAX_HTML_DRAFT_BYTES}-byte render limit."
            ),
            Self::ImageOversized { layout, size_bytes } => write!(
                formatter,
                "Rendered PNG for layout '{}' ({size_bytes} bytes) exceeds the inline image limit.",
                layout.as_str()
            ),
            Self::UnknownState {
                requested,
                available,
            } => {
                if available.is_empty() {
                    write!(
                        formatter,
                        "Unknown draft state '{requested}'. This draft declares no named states (available_states: [])."
                    )
                } else {
                    write!(
                        formatter,
                        "Unknown draft state '{requested}'. Available states: {}.",
                        available.join(", ")
                    )
                }
            }
            Self::TimedOut { timeout_secs } => write!(
                formatter,
                "HTML draft rendering timed out after {timeout_secs}s."
            ),
            Self::InvalidPng => formatter.write_str("Draft renderer produced invalid PNG output."),
            Self::LoopbackServer(_) => {
                formatter.write_str("Failed to start isolated loopback draft server.")
            }
            Self::ProfileDir(_) => {
                formatter.write_str("Failed to prepare isolated renderer profile directory.")
            }
            Self::CacheIo(_) => formatter.write_str("Failed to access draft render cache."),
            Self::ChromiumSpawn(_) => formatter.write_str("Failed to launch headless Chromium."),
            Self::ChromiumExited { detail } => {
                write!(formatter, "Headless Chromium exited unexpectedly: {detail}")
            }
            Self::Pipe(_) => formatter.write_str("DevTools pipe communication failed."),
            Self::Json(_) => formatter.write_str("Failed to encode or decode DevTools payload."),
            Self::Protocol { method, detail } => {
                write!(formatter, "DevTools command '{method}' failed: {detail}")
            }
            Self::StateScriptFailed { state, detail } => {
                write!(formatter, "Failed to apply draft state '{state}': {detail}")
            }
            Self::SemaphoreClosed => {
                formatter.write_str("Draft renderer concurrency gate is closed.")
            }
        }
    }
}

impl Error for DraftRenderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LoopbackServer(err)
            | Self::ProfileDir(err)
            | Self::CacheIo(err)
            | Self::ChromiumSpawn(err)
            | Self::Pipe(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::ChromiumNotFound
            | Self::BlankState
            | Self::HtmlOversized { .. }
            | Self::ImageOversized { .. }
            | Self::UnknownState { .. }
            | Self::TimedOut { .. }
            | Self::InvalidPng
            | Self::ChromiumExited { .. }
            | Self::Protocol { .. }
            | Self::StateScriptFailed { .. }
            | Self::SemaphoreClosed => None,
        }
    }
}

#[must_use]
pub fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < PNG_IHDR_MIN_BYTES {
        return None;
    }
    if bytes.get(..8) != Some(&PNG_MAGIC[..]) {
        return None;
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 || bytes.get(12..16) != Some(&PNG_IHDR_TAG[..]) {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

#[must_use]
pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}
