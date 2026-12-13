// SPDX-License-Identifier: AGPL-3.0-only

pub mod agy;
pub mod claude;
pub mod pi;

use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;

use crate::driver::DriverRegistry;

#[must_use]
pub fn build_default_registry() -> DriverRegistry {
    let mut registry = DriverRegistry::new();
    registry.register(Arc::new(claude::ClaudeDriver));
    registry.register(Arc::new(agy::AgyDriver));
    registry.register(Arc::new(pi::PiDriver));
    registry
}

#[must_use]
pub fn parse_effort_token(token: &str) -> Option<ReasoningEffortLevel> {
    match token.trim().to_ascii_lowercase().as_str() {
        "none" | "off" => Some(ReasoningEffortLevel::None),
        "minimal" => Some(ReasoningEffortLevel::Minimal),
        "low" => Some(ReasoningEffortLevel::Low),
        "medium" => Some(ReasoningEffortLevel::Medium),
        "high" => Some(ReasoningEffortLevel::High),
        "xhigh" => Some(ReasoningEffortLevel::XHigh),
        "max" | "maximum" => Some(ReasoningEffortLevel::Maximum),
        _ => None,
    }
}

pub fn sort_and_dedup_efforts(efforts: &mut Vec<ReasoningEffortLevel>) {
    efforts.sort_by_key(|level| level.rank());
    efforts.dedup();
}

#[must_use]
pub fn pick_preferred_effort(
    supported: &[ReasoningEffortLevel],
    preferred: Option<ReasoningEffortLevel>,
) -> ReasoningEffortLevel {
    if let Some(level) = preferred
        && supported.contains(&level)
    {
        return level;
    }
    if supported.contains(&ReasoningEffortLevel::High) {
        return ReasoningEffortLevel::High;
    }
    if supported.contains(&ReasoningEffortLevel::Medium) {
        return ReasoningEffortLevel::Medium;
    }
    supported
        .first()
        .copied()
        .unwrap_or(ReasoningEffortLevel::None)
}
