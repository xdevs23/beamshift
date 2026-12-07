// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod delta;
mod engine;
mod error;
mod memory;
mod model;

pub use engine::{RecognizerLease, SampleRate, VoiceRuntime, VoiceSession};
pub use error::{AudioRejected, ModelStoreError, UnsafeEntryReason, VoiceError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoicePrepProgress {
    Downloading { bytes_done: u64, bytes_total: u64 },
    Loading,
}
