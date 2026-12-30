// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::{Debug, Write as _};

use crate::{ParsedGuidanceDoc, ParsedReviewLensDoc, ParsedSkillDoc, SkillsBuildError};

fn render_enum_slice<T: Debug>(type_path: &str, items: &[T]) -> String {
    let rendered: Vec<String> = items
        .iter()
        .map(|item| format!("{type_path}::{item:?}"))
        .collect();
    format!("&[{}]", rendered.join(", "))
}

fn render_str_slice(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|item| format!("{item:?}")).collect();
    format!("&[{}]", quoted.join(", "))
}

pub(crate) fn render_generated_source(
    skills: &[ParsedSkillDoc],
    guidance: &[ParsedGuidanceDoc],
    review_protocol: &str,
    review_lenses: &[ParsedReviewLensDoc],
) -> Result<String, SkillsBuildError> {
    let mut out = String::new();
    render_skills(&mut out, skills)?;
    writeln!(&mut out).map_err(SkillsBuildError::Format)?;
    render_model_guidance(&mut out, guidance)?;
    writeln!(&mut out).map_err(SkillsBuildError::Format)?;
    writeln!(
        &mut out,
        "pub static BUILTIN_REVIEW_PROTOCOL: &str = {review_protocol:?};"
    )
    .map_err(SkillsBuildError::Format)?;
    writeln!(&mut out).map_err(SkillsBuildError::Format)?;
    render_review_lenses(&mut out, review_lenses)?;
    Ok(out)
}

fn render_skills(out: &mut String, skills: &[ParsedSkillDoc]) -> Result<(), SkillsBuildError> {
    writeln!(out, "pub static BUILTIN_SKILLS: &[crate::SkillEntry] = &[")
        .map_err(SkillsBuildError::Format)?;
    for doc in skills {
        writeln!(out, "    crate::SkillEntry {{").map_err(SkillsBuildError::Format)?;
        writeln!(out, "        id: {:?},", doc.id).map_err(SkillsBuildError::Format)?;
        writeln!(out, "        title: {:?},", doc.title).map_err(SkillsBuildError::Format)?;
        writeln!(out, "        description: {:?},", doc.description)
            .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        delivery: crate::SkillDelivery::{:?},",
            doc.delivery
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        tier: crate::SkillTier::{:?},", doc.tier)
            .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        roles: {},",
            render_enum_slice("crate::SkillRole", &doc.roles)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        default_for_roles: {},",
            render_enum_slice("crate::SkillRole", &doc.default_for_roles)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        actions: {},",
            render_enum_slice("crate::SkillAction", &doc.actions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        extensions: {},",
            render_str_slice(&doc.extensions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        repo_path_patterns: {},",
            render_str_slice(&doc.repo_path_patterns)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        touched_path_patterns: {},",
            render_str_slice(&doc.touched_path_patterns)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        signal_terms: {},",
            render_str_slice(&doc.signal_terms)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        body: {:?},", doc.body).map_err(SkillsBuildError::Format)?;
        writeln!(out, "    }},").map_err(SkillsBuildError::Format)?;
    }
    writeln!(out, "];").map_err(SkillsBuildError::Format)
}

fn render_model_guidance(
    out: &mut String,
    guidance: &[ParsedGuidanceDoc],
) -> Result<(), SkillsBuildError> {
    writeln!(
        out,
        "pub static BUILTIN_MODEL_GUIDANCE: &[crate::ModelGuidanceEntry] = &["
    )
    .map_err(SkillsBuildError::Format)?;
    for doc in guidance {
        writeln!(out, "    crate::ModelGuidanceEntry {{").map_err(SkillsBuildError::Format)?;
        writeln!(out, "        id: {:?},", doc.id).map_err(SkillsBuildError::Format)?;
        writeln!(out, "        models: {},", render_str_slice(&doc.models))
            .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        body: {:?},", doc.body).map_err(SkillsBuildError::Format)?;
        writeln!(out, "    }},").map_err(SkillsBuildError::Format)?;
    }
    writeln!(out, "];").map_err(SkillsBuildError::Format)
}

fn render_review_lenses(
    out: &mut String,
    review_lenses: &[ParsedReviewLensDoc],
) -> Result<(), SkillsBuildError> {
    writeln!(
        out,
        "pub static BUILTIN_REVIEW_LENSES: &[crate::ReviewLensEntry] = &["
    )
    .map_err(SkillsBuildError::Format)?;
    for doc in review_lenses {
        writeln!(out, "    crate::ReviewLensEntry {{").map_err(SkillsBuildError::Format)?;
        writeln!(out, "        id: {:?},", doc.id).map_err(SkillsBuildError::Format)?;
        writeln!(out, "        title: {:?},", doc.title).map_err(SkillsBuildError::Format)?;
        writeln!(out, "        description: {:?},", doc.description)
            .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        always: {},", doc.always).map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        require_touched_surface: {},",
            doc.require_touched_surface
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        context: crate::ReviewLensContext {{")
            .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "            include_language_skills: {},",
            doc.context.include_language_skills
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "            include_board_context: {},",
            doc.context.include_board_context
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "            include_agents_md: {},",
            doc.context.include_agents_md
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        }},").map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        actions: {},",
            render_enum_slice("crate::SkillAction", &doc.actions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        extensions: {},",
            render_str_slice(&doc.extensions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        path_patterns: {},",
            render_str_slice(&doc.path_patterns)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            out,
            "        signal_terms: {},",
            render_str_slice(&doc.signal_terms)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(out, "        body: {:?},", doc.body).map_err(SkillsBuildError::Format)?;
        writeln!(out, "    }},").map_err(SkillsBuildError::Format)?;
    }
    writeln!(out, "];").map_err(SkillsBuildError::Format)
}
