// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

#[derive(Debug)]
pub enum HarnessError {
    MissingLauncherEnv {
        missing: &'static str,
    },
    WrongWorkingDirectory {
        marker: &'static str,
        cwd: PathBuf,
    },
    ScratchPathTooLong {
        path: PathBuf,
        byte_len: usize,
        limit: usize,
    },
    InvalidName {
        kind: &'static str,
        value: String,
    },
    InvalidPort {
        value: String,
    },
    ConflictingArgs {
        detail: String,
    },
    ExistingOutput {
        path: PathBuf,
    },
    InvalidOutputPath {
        path: PathBuf,
        reason: String,
    },
    SceneNotFound {
        name: String,
    },
    VariantNotFound {
        requested: String,
        available: Vec<String>,
    },
    MissingCapture {
        name: String,
    },
    InvalidReceipt {
        capture: String,
        reason: String,
    },
    IncompatibleCaptures {
        before: String,
        after: String,
        reasons: Vec<String>,
    },
    DifferentDimensions {
        checkpoint: String,
        before: (u32, u32),
        after: (u32, u32),
    },
    SheetSizeLimitExceeded {
        path: PathBuf,
        size_bytes: u64,
        limit_bytes: u64,
    },
    Overflow {
        detail: String,
    },
    MutexPoisoned {
        detail: String,
    },
    Interrupted {
        signal: &'static str,
    },
    Io {
        operation: String,
        source: std::io::Error,
    },
    Json {
        operation: String,
        source: serde_json::Error,
    },
    PngDecode {
        operation: String,
        source: png::DecodingError,
    },
    PngEncode {
        operation: String,
        source: png::EncodingError,
    },
    WebSocket {
        operation: String,
        source: Box<tokio_tungstenite::tungstenite::Error>,
    },
    Cdp {
        operation: String,
        detail: String,
    },
    DataBoundary {
        detail: String,
    },
    FixtureValidation {
        detail: String,
    },
    Assertion {
        detail: String,
    },
    CommandFailed {
        command: String,
        detail: String,
    },
    SelfTestFailed {
        failures: Vec<String>,
    },
}

impl HarnessError {
    pub fn io(operation: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            operation: operation.into(),
            source,
        }
    }

    pub fn json(operation: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            operation: operation.into(),
            source,
        }
    }

    pub fn png_decode(operation: impl Into<String>, source: png::DecodingError) -> Self {
        Self::PngDecode {
            operation: operation.into(),
            source,
        }
    }

    pub fn png_encode(operation: impl Into<String>, source: png::EncodingError) -> Self {
        Self::PngEncode {
            operation: operation.into(),
            source,
        }
    }

    pub fn ws(operation: impl Into<String>, source: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::WebSocket {
            operation: operation.into(),
            source: Box::new(source),
        }
    }

    pub fn cdp(operation: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Cdp {
            operation: operation.into(),
            detail: detail.into(),
        }
    }

    pub fn boundary(detail: impl Into<String>) -> Self {
        Self::DataBoundary {
            detail: detail.into(),
        }
    }

    pub fn fixture(detail: impl Into<String>) -> Self {
        Self::FixtureValidation {
            detail: detail.into(),
        }
    }

    pub fn assertion(detail: impl Into<String>) -> Self {
        Self::Assertion {
            detail: detail.into(),
        }
    }

    pub fn overflow(detail: impl Into<String>) -> Self {
        Self::Overflow {
            detail: detail.into(),
        }
    }

    pub fn poisoned(detail: impl Into<String>) -> Self {
        Self::MutexPoisoned {
            detail: detail.into(),
        }
    }
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(res) = self.fmt_config_or_capture(f) {
            return res;
        }
        self.fmt_runtime_or_io(f)
    }
}

impl HarnessError {
    fn fmt_config_or_capture(&self, f: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        match self {
            Self::MissingLauncherEnv { missing } => Some(write!(
                f,
                "missing launcher environment variable {missing}; run via `nix run .#visual-harness -- <verb>`"
            )),
            Self::WrongWorkingDirectory { marker, cwd } => Some(write!(
                f,
                "visual harness must run from repository root containing {marker} (current directory: {})",
                cwd.display()
            )),
            Self::ScratchPathTooLong {
                path,
                byte_len,
                limit,
            } => Some(write!(
                f,
                "scratch directory path {} is {byte_len} bytes, exceeding the {limit}-byte limit; override base directory with BEAMSHIFT_VH_SCRATCH_BASE",
                path.display()
            )),
            Self::InvalidName { kind, value } => Some(write!(
                f,
                "invalid {kind} {value:?}; use a short name starting with a letter or digit followed by up to 100 letters, digits, hyphens, or underscores"
            )),
            Self::InvalidPort { value } => Some(write!(
                f,
                "invalid --port value {value:?}; expected an integer from 1024 to 65535"
            )),
            Self::ConflictingArgs { detail } => Some(write!(f, "conflicting arguments: {detail}")),
            Self::ExistingOutput { path } => Some(write!(
                f,
                "refusing to overwrite existing output {}; choose a new path or capture name",
                path.display()
            )),
            Self::InvalidOutputPath { path, reason } => Some(write!(
                f,
                "invalid output path {}: {reason}",
                path.display()
            )),
            Self::SceneNotFound { name } => Some(write!(
                f,
                "unknown scene {name:?}; run `nix run .#visual-harness -- list` to list registered scenes"
            )),
            Self::VariantNotFound {
                requested,
                available,
            } => Some(write!(
                f,
                "variant {requested:?} is not present; available variants: {}",
                available.join(", ")
            )),
            Self::MissingCapture { name } => Some(write!(
                f,
                "capture {name:?} does not exist; capture it first with `nix run .#visual-harness -- scene <scene> --capture {name}`"
            )),
            Self::InvalidReceipt { capture, reason } => Some(write!(
                f,
                "receipt for capture {capture:?} is invalid ({reason}); capture the complete scene again"
            )),
            Self::IncompatibleCaptures {
                before,
                after,
                reasons,
            } => Some(write!(
                f,
                "captures {before:?} and {after:?} are incompatible: {}; take both captures with identical controlled inputs or inspect them with `sheet`",
                reasons.join("; ")
            )),
            Self::DifferentDimensions {
                checkpoint,
                before,
                after,
            } => Some(write!(
                f,
                "checkpoint {checkpoint:?} has different dimensions: before={}x{}, after={}x{}; capture identical checkpoint bounds",
                before.0, before.1, after.0, after.1
            )),
            Self::SheetSizeLimitExceeded {
                path,
                size_bytes,
                limit_bytes,
            } => Some(write!(
                f,
                "evidence sheet {} is {size_bytes} bytes, exceeding the {limit_bytes}-byte limit; split with --variant",
                path.display()
            )),
            _ => None,
        }
    }

    fn fmt_runtime_or_io(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overflow { detail } => write!(f, "numeric overflow: {detail}"),
            Self::MutexPoisoned { detail } => write!(f, "internal lock poisoned: {detail}"),
            Self::Interrupted { signal } => write!(f, "interrupted by {signal}"),
            Self::Io { operation, source } => write!(f, "{operation}: {source}"),
            Self::Json { operation, source } => write!(f, "{operation}: {source}"),
            Self::PngDecode { operation, source } => write!(f, "{operation}: {source}"),
            Self::PngEncode { operation, source } => write!(f, "{operation}: {source}"),
            Self::WebSocket { operation, source } => write!(f, "{operation}: {source}"),
            Self::Cdp { operation, detail } => write!(f, "CDP {operation} failed: {detail}"),
            Self::DataBoundary { detail } => write!(f, "data boundary: {detail}"),
            Self::FixtureValidation { detail } => write!(f, "fixture validation: {detail}"),
            Self::Assertion { detail } => write!(f, "{detail}"),
            Self::CommandFailed { command, detail } => write!(f, "{command} failed: {detail}"),
            Self::SelfTestFailed { failures } => write!(
                f,
                "self-test failed ({} failure(s)):\n- {}",
                failures.len(),
                failures.join("\n- ")
            ),
            Self::MissingLauncherEnv { .. }
            | Self::WrongWorkingDirectory { .. }
            | Self::ScratchPathTooLong { .. }
            | Self::InvalidName { .. }
            | Self::InvalidPort { .. }
            | Self::ConflictingArgs { .. }
            | Self::ExistingOutput { .. }
            | Self::InvalidOutputPath { .. }
            | Self::SceneNotFound { .. }
            | Self::VariantNotFound { .. }
            | Self::MissingCapture { .. }
            | Self::InvalidReceipt { .. }
            | Self::IncompatibleCaptures { .. }
            | Self::DifferentDimensions { .. }
            | Self::SheetSizeLimitExceeded { .. } => Ok(()),
        }
    }
}

impl Error for HarnessError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Json { source, .. } => Some(source),
            Self::PngDecode { source, .. } => Some(source),
            Self::PngEncode { source, .. } => Some(source),
            Self::WebSocket { source, .. } => Some(source.as_ref()),
            Self::MissingLauncherEnv { .. }
            | Self::WrongWorkingDirectory { .. }
            | Self::ScratchPathTooLong { .. }
            | Self::InvalidName { .. }
            | Self::InvalidPort { .. }
            | Self::ConflictingArgs { .. }
            | Self::ExistingOutput { .. }
            | Self::InvalidOutputPath { .. }
            | Self::SceneNotFound { .. }
            | Self::VariantNotFound { .. }
            | Self::MissingCapture { .. }
            | Self::InvalidReceipt { .. }
            | Self::IncompatibleCaptures { .. }
            | Self::DifferentDimensions { .. }
            | Self::SheetSizeLimitExceeded { .. }
            | Self::Overflow { .. }
            | Self::MutexPoisoned { .. }
            | Self::Interrupted { .. }
            | Self::Cdp { .. }
            | Self::DataBoundary { .. }
            | Self::FixtureValidation { .. }
            | Self::Assertion { .. }
            | Self::CommandFailed { .. }
            | Self::SelfTestFailed { .. } => None,
        }
    }
}

pub type HarnessResult<T> = Result<T, HarnessError>;
