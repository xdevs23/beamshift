// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

pub mod private_files;
pub mod tls;

// Product choice: default listen port shared by the server and authorize CLI.
pub const DEFAULT_SERVER_PORT: u16 = 8787;
