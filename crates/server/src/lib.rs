// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

pub mod access_links;
pub mod baked_paths;
pub mod build_info;
#[cfg(test)]
mod build_info_tests;
pub mod component_rollout;
pub mod control;
pub mod ctl;
pub mod ledger_projection;
pub mod model_execution_seam;
pub mod private_files;
pub mod server_urls;
pub mod tls;

pub const DEFAULT_SERVER_PORT: u16 = 8787;
