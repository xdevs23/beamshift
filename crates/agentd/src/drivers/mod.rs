// SPDX-License-Identifier: AGPL-3.0-only

pub mod agy;
mod attachments;
pub mod claude;
pub mod pi;

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;

use crate::driver::DriverRegistry;

const CC_MCP_CONFIG_ENV: &str = "BEAMSHIFT_CC_MCP_CONFIG";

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

#[must_use]
pub fn resolve_harness_program(env_var: &str, default_program: &'static str) -> OsString {
    std::env::var_os(env_var)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from(default_program))
}

#[must_use]
pub fn resolve_mcp_config_path(explicit: Option<&str>) -> Option<String> {
    if let Some(path) = explicit.filter(|value| !value.trim().is_empty()) {
        return Some(path.to_owned());
    }
    std::env::var(CC_MCP_CONFIG_ENV)
        .ok()
        .filter(|path| !path.trim().is_empty() && Path::new(path).is_file())
}
