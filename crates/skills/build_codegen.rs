// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::{Debug, Write as _};

use crate::{ParsedGuidanceDoc, ParsedSkillDoc, SkillsBuildError};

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
) -> Result<String, SkillsBuildError> {
    let mut out = String::new();
    writeln!(
        &mut out,
        "pub static BUILTIN_SKILLS: &[crate::SkillEntry] = &["
    )
    .map_err(SkillsBuildError::Format)?;
    for doc in skills {
        writeln!(&mut out, "    crate::SkillEntry {{").map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        id: {:?},", doc.id).map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        title: {:?},", doc.title).map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        description: {:?},", doc.description)
            .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        delivery: crate::SkillDelivery::{:?},",
            doc.delivery
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        tier: crate::SkillTier::{:?},", doc.tier)
            .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        roles: {},",
            render_enum_slice("crate::SkillRole", &doc.roles)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        default_for_roles: {},",
            render_enum_slice("crate::SkillRole", &doc.default_for_roles)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        actions: {},",
            render_enum_slice("crate::SkillAction", &doc.actions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        extensions: {},",
            render_str_slice(&doc.extensions)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        repo_path_patterns: {},",
            render_str_slice(&doc.repo_path_patterns)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        touched_path_patterns: {},",
            render_str_slice(&doc.touched_path_patterns)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        signal_terms: {},",
            render_str_slice(&doc.signal_terms)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        body: {:?},", doc.body).map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "    }},").map_err(SkillsBuildError::Format)?;
    }
    writeln!(&mut out, "];").map_err(SkillsBuildError::Format)?;
    writeln!(&mut out).map_err(SkillsBuildError::Format)?;

    writeln!(
        &mut out,
        "pub static BUILTIN_MODEL_GUIDANCE: &[crate::ModelGuidanceEntry] = &["
    )
    .map_err(SkillsBuildError::Format)?;
    for doc in guidance {
        writeln!(&mut out, "    crate::ModelGuidanceEntry {{").map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        id: {:?},", doc.id).map_err(SkillsBuildError::Format)?;
        writeln!(
            &mut out,
            "        models: {},",
            render_str_slice(&doc.models)
        )
        .map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "        body: {:?},", doc.body).map_err(SkillsBuildError::Format)?;
        writeln!(&mut out, "    }},").map_err(SkillsBuildError::Format)?;
    }
    writeln!(&mut out, "];").map_err(SkillsBuildError::Format)?;
    Ok(out)
}
