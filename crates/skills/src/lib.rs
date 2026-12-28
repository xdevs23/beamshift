// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod detect;
mod matchers;
mod resolve;
mod types;

#[cfg(test)]
mod tests;

include!(concat!(env!("OUT_DIR"), "/embedded_registry.rs"));

pub use detect::{
    WorkspacePathScan, parse_nul_delimited_paths, parse_porcelain_v1_z_touched_paths,
    scan_directory_paths,
};
pub use resolve::{
    find_on_demand_skill_for_role, on_demand_skills_for_role, render_model_guidance_prompt,
    render_skills_prompt, render_turn_skills_addendum, resolve_guidance_for_models,
    resolve_model_guidance, resolve_skills, role_uses_context_triggers, role_uses_language_skills,
};
pub use types::{
    ModelGuidanceEntry, ResolvedSkills, SkillAction, SkillActionParseError, SkillDelivery,
    SkillEntry, SkillResolutionRequest, SkillRole, SkillRoleParseError, SkillTier,
};
