// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod auth;
mod command;
mod driver;
pub mod register;
#[cfg(feature = "terminal-session-import")]
mod terminal_sessions;
mod transcript_notices;
mod transcript_search;
mod transcript_tail;
mod transcript_watch;
mod yaml_leak_guard;

pub use driver::{AGY_DESCRIPTOR, AgyDriver};
