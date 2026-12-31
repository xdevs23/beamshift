// SPDX-License-Identifier: AGPL-3.0-only

use super::{
    CodeReviewTaskSource, ParameterOrigin, ParameterProvenance, SubagentCodeReviewInvocation,
    SubagentEffortSource, SubagentInvocation, SubagentInvocationSource,
    SubagentInvocationValidationError, SubagentModelSource,
};
use crate::HarnessId;
use crate::board::TaskId;
use crate::ledger::ReasoningEffort;
use crate::model_roles::ModelRole;

#[test]
fn invocation_enums_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    for &source in SubagentInvocationSource::ALL {
        let parsed: SubagentInvocationSource = source.as_str().parse()?;
        assert_eq!(parsed, source);
        assert_eq!(source.to_string(), source.as_str());
    }
    assert!("unknown".parse::<SubagentInvocationSource>().is_err());

    for &prov in ParameterProvenance::ALL {
        let parsed: ParameterProvenance = prov.as_str().parse()?;
        assert_eq!(parsed, prov);
        assert_eq!(prov.to_string(), prov.as_str());
    }
    assert!("unknown".parse::<ParameterProvenance>().is_err());

    for &effort_src in SubagentEffortSource::ALL {
        let parsed: SubagentEffortSource = effort_src.as_str().parse()?;
        assert_eq!(parsed, effort_src);
        assert_eq!(effort_src.to_string(), effort_src.as_str());
    }
    assert!("unknown".parse::<SubagentEffortSource>().is_err());

    for &task_src in CodeReviewTaskSource::ALL {
        let parsed: CodeReviewTaskSource = task_src.as_str().parse()?;
        assert_eq!(parsed, task_src);
        assert_eq!(task_src.to_string(), task_src.as_str());
    }
    assert!("unknown".parse::<CodeReviewTaskSource>().is_err());
    Ok(())
}

#[test]
fn validates_invocation_invariants() -> Result<(), Box<dyn std::error::Error>> {
    let base = SubagentInvocation {
        source_tool: SubagentInvocationSource::SubagentSpawn,
        raw_arguments_json: String::from(r#"{"role":"designer","prompt":"polish"}"#),
        harness: HarnessId::parse("cc")?,
        requested_model: Some(String::from(" claude-opus-4-6 ")),
        resolved_model: String::from(" claude-opus-4-6 "),
        initial_resolved_model: Some(String::from(" claude-opus-4-6 ")),
        model_source: SubagentModelSource::ExplicitOverride,
        reasoning_effort: ReasoningEffort::High,
        reasoning_effort_source: SubagentEffortSource::ExplicitOverride,
        requested_reasoning_effort: Some(ReasoningEffort::High),
        skill_role: String::from(" designer "),
        skill_role_origin: ParameterOrigin::Explicit,
        actions: vec![
            String::from("design_ui"),
            String::from("design_drafts"),
            String::from("design_ui"),
        ],
        explicit_actions: vec![String::from("design_ui"), String::from("design_drafts")],
        workspace_subdir: String::from("./crates/web/"),
        workspace_subdir_origin: ParameterOrigin::Explicit,
        read_only: false,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenance::Explicit,
        scoped_task_id: Some(TaskId::new(373)),
        scoped_task_id_origin: ParameterOrigin::Explicit,
        allowed_permissions: None,
        allowed_permissions_provenance: ParameterProvenance::Defaulted,
        allowed_tracks: None,
        allowed_target_statuses: None,
        allowed_subtask_target_statuses: None,
        code_review: None,
    };
    let validated = base.validate()?;
    assert_eq!(validated.resolved_model, "claude-opus-4-6");
    assert_eq!(validated.initial_resolved_model, None);
    assert_eq!(validated.skill_role, "designer");
    assert_eq!(validated.workspace_subdir, "crates/web");
    assert_eq!(validated.actions, vec!["design_drafts", "design_ui"]);

    let mut adjusted_missing = base.clone();
    adjusted_missing.reasoning_effort_source = SubagentEffortSource::AdjustedForModel;
    adjusted_missing.requested_reasoning_effort = None;
    assert_eq!(
        adjusted_missing.validate(),
        Err(SubagentInvocationValidationError::MissingRequestedEffortForAdjustedSource)
    );

    let mut bad_json = base.clone();
    bad_json.raw_arguments_json = String::from("[]");
    assert_eq!(
        bad_json.validate(),
        Err(SubagentInvocationValidationError::InvalidRawArgumentsJson)
    );

    let mut missing_review = base.clone();
    missing_review.source_tool = SubagentInvocationSource::CodeReview;
    assert_eq!(
        missing_review.validate(),
        Err(SubagentInvocationValidationError::MissingCodeReviewMetadata)
    );

    let mut unexpected_review = base;
    unexpected_review.code_review = Some(SubagentCodeReviewInvocation {
        lens_id: String::from("correctness"),
        lens_title: String::from("Correctness"),
        base_ref: Some(String::from("main")),
        task_id: Some(TaskId::new(373)),
        task_id_source: Some(CodeReviewTaskSource::Explicit),
        requested_lenses: None,
        author_model: None,
        author_model_origin: ParameterOrigin::Defaulted,
        focus: None,
        has_author_summary: false,
        has_previous_findings: false,
    });
    assert_eq!(
        unexpected_review.validate(),
        Err(SubagentInvocationValidationError::UnexpectedCodeReviewMetadata)
    );

    unexpected_review.source_tool = SubagentInvocationSource::CodeReview;
    unexpected_review.model_source = SubagentModelSource::RoleDefault(ModelRole::CodeReviewer);
    assert!(unexpected_review.validate().is_ok());

    if let Some(ref mut cr) = unexpected_review.code_review {
        cr.task_id_source = None;
    }
    assert_eq!(
        unexpected_review.validate(),
        Err(SubagentInvocationValidationError::InconsistentCodeReviewTaskSource)
    );
    Ok(())
}
