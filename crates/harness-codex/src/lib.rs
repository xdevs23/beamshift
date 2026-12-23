// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod approvals;
mod auth;
mod compact;
mod descriptor;
mod discovery;
mod events;
mod mcp;
mod pending_op;
mod protocol;
pub mod register;
mod session;
mod streams;
#[cfg(feature = "terminal-session-import")]
mod terminal_sessions;
mod tools;
mod wire_items;

#[cfg(test)]
mod tests;

pub use descriptor::{CODEX_DESCRIPTOR, CodexDriver};
