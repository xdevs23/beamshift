// SPDX-License-Identifier: AGPL-3.0-only

mod v066_llm_foundations;

use beamshift_core::store::Migration;

use crate::migrations::MIGRATIONS;
use v066_llm_foundations::V066_LLM_FOUNDATIONS;

pub const FORWARD_MIGRATIONS: &[Migration] = &[V066_LLM_FOUNDATIONS];

#[must_use]
pub fn all_migrations() -> Vec<Migration> {
    let mut combined = Vec::with_capacity(MIGRATIONS.len() + FORWARD_MIGRATIONS.len());
    combined.extend_from_slice(MIGRATIONS);
    combined.extend_from_slice(FORWARD_MIGRATIONS);
    combined
}
