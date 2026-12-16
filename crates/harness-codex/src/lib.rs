// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod approvals;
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
mod tools;
mod wire_items;

#[cfg(test)]
mod tests;

pub use descriptor::{CODEX_DESCRIPTOR, CodexDriver};
