// SPDX-License-Identifier: AGPL-3.0-only

use super::{ReviewVerdict, ReviewVerdictKind, parse_review_verdict};
use crate::subagent::SubagentStatus;

#[test]
fn parses_verdicts_across_running_clean_findings_failed_and_stopped() {
    assert_eq!(
        parse_review_verdict(SubagentStatus::Running, None, None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Pending,
            finding_count: 0,
        }
    );
    assert_eq!(
        parse_review_verdict(SubagentStatus::Failed, None, None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Failed,
            finding_count: 0,
        }
    );
    assert_eq!(
        parse_review_verdict(SubagentStatus::Stopped, None, None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Stopped,
            finding_count: 0,
        }
    );

    let clean_body = "## Verdict\n\nClean pass. Inspected:\n- `crates/web/src/manager.rs`\n- `crates/store/src/subagent.rs`\n";
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Clean pass across 2 files"),
            Some(clean_body)
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        }
    );

    let heading_findings = "## Findings\n\n### Finding 1: Missing permission check\n`crates/server/src/subagent_api.rs:210`\n\n### Finding 2: Stale URL state\n`crates/web/src/url_state/mod.rs:42`\n";
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Reported 2 defects"),
            Some(heading_findings)
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );

    let numbered_cited = "1. `crates/store/src/subagent.rs:88` drops review_group_id on update.\n2. `crates/web/src/manager/spine.rs:2010` duplicates card.\n";
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Found defects in persistence and rendering"),
            Some(numbered_cited)
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );

    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Found 1 blocking issue in auth guard"),
            Some("Details in summary.")
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 1,
        }
    );

    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Reviewed changes"),
            Some("Checked the implementation.")
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Unknown,
            finding_count: 0,
        }
    );
}

#[test]
fn rejects_negated_clean_phrases_and_fails_closed() {
    for summary in [
        "Not a clean pass",
        "No longer clean after rebase",
        "Isn't clean yet",
        "Failed",
        "Review failed; theme tokens: no issues.",
        "Not a clean pass. Theme tokens: no issues.",
    ] {
        assert_eq!(
            parse_review_verdict(SubagentStatus::Completed, Some(summary), None),
            ReviewVerdict {
                kind: ReviewVerdictKind::Unknown,
                finding_count: 0,
            },
            "expected Unknown for {summary:?}"
        );
    }
}

#[test]
fn requires_word_boundaries_for_zero_and_counts_multi_digit_findings() {
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, Some("10 issues"), None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 10,
        }
    );
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, Some("20 defects"), None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 20,
        }
    );
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, Some("0 issues"), None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        }
    );
}

#[test]
fn ignores_task_keys_prefixed_with_hash() {
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, Some("#372: findings"), None),
        ReviewVerdict {
            kind: ReviewVerdictKind::Unknown,
            finding_count: 0,
        }
    );
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("#372: findings — clean pass"),
            None
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        }
    );
}

#[test]
fn ignores_resolved_and_previous_findings_on_clean_rereviews() {
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("All 3 findings resolved; clean pass"),
            None
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        }
    );

    let prior_sections = "\
## Previous Findings

### Finding 1: Race condition on stop
Fixed in `crates/server/src/subagent_manager/mod.rs:1500`.

1. Old finding in parser.

## Prior Findings

- Earlier UI contrast issue resolved.

## Resolved Findings

2 issues were fixed and verified.

## Verdict

Clean pass.
";
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("All 3 findings resolved; clean pass"),
            Some(prior_sections)
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        }
    );
}

#[test]
fn preserves_findings_whose_prose_mentions_clean_phrases() {
    let body = "\
## Findings

1. Parser returns \"no findings\" when a numbered item quotes that phrase.
2. Theme check falsely logs \"no violations\" on missing tokens.
";
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, None, Some(body)),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );

    let mixed_prose = "Two defects in verdict parser. Theme tokens: no issues.";
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, None, Some(mixed_prose)),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );
    assert_eq!(
        parse_review_verdict(
            SubagentStatus::Completed,
            Some("Theme tokens: no issues"),
            Some(mixed_prose)
        ),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );
}

#[test]
fn counts_numbered_subheadings_under_findings_without_resetting_section() {
    let h2_numbered = "\
## Findings

## 1. Missing lock guard
Details about missing guard.

## 2. Unchecked conversion
Details about unchecked conversion.
";
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, None, Some(h2_numbered)),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );

    let h3_numbered = "\
## Findings

### 1. Missing lock guard
- `crates/server/src/subagent_manager/mod.rs:1470`

### 2. Unchecked conversion
- `crates/core/src/code_review/verdict.rs:50`
";
    assert_eq!(
        parse_review_verdict(SubagentStatus::Completed, None, Some(h3_numbered)),
        ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: 2,
        }
    );
}
