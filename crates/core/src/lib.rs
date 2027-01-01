// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

pub mod access;
pub mod attachment;
pub mod auth;
pub mod board;
pub mod board_comment;
pub mod board_draft;
pub mod board_event;
pub mod board_evidence;
pub mod board_ledger;
pub mod board_request;
pub mod change;
pub mod code_review;
pub mod harness_consent;
pub mod host_command;
#[cfg(not(target_arch = "wasm32"))]
pub mod host_shell;
pub mod imported_terminal_session;
pub mod ledger;
pub mod llm;
pub mod manager_catalog;
pub mod manager_session;
pub mod mcp_auth;
pub mod model_curation;
pub mod model_roles;
pub mod namespace;
pub mod project;
pub mod schedule;
pub mod server_draft;
pub mod session_mutex;
pub mod store;
pub mod subagent;
pub mod subagent_invocation;
pub mod task_checkout;
pub mod task_claim;
pub mod task_snippet;
pub mod terminal;
pub mod worktree;

pub use beamshift_contracts::{HarnessId, InvalidHarnessId, is_placeholder_model_id};
