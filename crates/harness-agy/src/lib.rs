// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod driver;
pub mod register;

pub use driver::{AGY_DESCRIPTOR, AgyDriver};
