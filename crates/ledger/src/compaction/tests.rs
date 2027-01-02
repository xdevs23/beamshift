// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, CompactionCause};
use beamshift_core::llm::{CompactionSummary, ProviderInstanceId, RequestUsage};

use super::{
    COMPACTION_ENVELOPE_CLOSE, COMPACTION_ENVELOPE_OPEN, CharactersPerToken, CompactionEnd,
    CompactionFailureBackoff, CompactionTrigger, HEADROOM_TOKENS, NoCutReason,
    compaction_summary_to_structured_state, compaction_threshold, escape_html_entities,
    estimate_characters_per_token, render_compaction_summary,
};

#[test]
fn characters_per_token_uses_latest_positive_pair_and_none_when_uncalibrated() {
    assert_eq!(estimate_characters_per_token(std::iter::empty()), None);

    let zero_tokens = RequestUsage {
        input_tokens: 0,
        history_characters: Some(1_000),
        ..RequestUsage::default()
    };
    let zero_chars = RequestUsage {
        input_tokens: 200,
        history_characters: Some(0),
        ..RequestUsage::default()
    };
    let missing_chars = RequestUsage {
        input_tokens: 200,
        history_characters: None,
        ..RequestUsage::default()
    };
    assert_eq!(
        estimate_characters_per_token([&zero_tokens, &zero_chars, &missing_chars]),
        None
    );

    let first_valid = RequestUsage {
        input_tokens: 1_000,
        history_characters: Some(4_000),
        ..RequestUsage::default()
    };
    let latest_valid = RequestUsage {
        input_tokens: 2_000,
        history_characters: Some(6_000),
        ..RequestUsage::default()
    };
    let cpt =
        estimate_characters_per_token([&first_valid, &zero_tokens, &latest_valid, &missing_chars]);
    assert_eq!(cpt, CharactersPerToken::try_new(6_000, 2_000));
    if let Some(rate) = cpt {
        assert_eq!(rate.estimate_tokens_for_chars(0), 0);
        assert_eq!(rate.estimate_tokens_for_chars(6_000), 2_000);
        assert_eq!(rate.estimate_tokens_for_chars(6_001), 2_001);
        assert_eq!(rate.chars_for_tokens_floor(2_000), 6_000);
    }
}

#[test]
fn compaction_threshold_guards_small_windows_and_clamps_long_context_boundary() {
    assert_eq!(compaction_threshold(None, None), None);
    assert_eq!(compaction_threshold(None, Some(200_000)), None);
    assert_eq!(compaction_threshold(Some(0), None), None);
    assert_eq!(compaction_threshold(Some(32_000), None), None);
    assert_eq!(compaction_threshold(Some(HEADROOM_TOKENS), None), None);
    assert_eq!(
        compaction_threshold(Some(HEADROOM_TOKENS + 1), None),
        Some(1)
    );
    assert_eq!(compaction_threshold(Some(200_000), None), Some(150_000));
    assert_eq!(
        compaction_threshold(Some(1_000_000), Some(200_000)),
        Some(200_000)
    );
    assert_eq!(
        compaction_threshold(Some(128_000), Some(200_000)),
        Some(78_000)
    );
    assert_eq!(
        compaction_threshold(Some(100_000), Some(30_000)),
        Some(30_000)
    );
    assert_eq!(compaction_threshold(Some(100_000), Some(0)), None);
}

#[test]
fn failure_backoff_suppresses_threshold_until_headroom_growth()
-> Result<(), Box<dyn std::error::Error>> {
    let cpt =
        CharactersPerToken::try_new(400_000, 100_000).ok_or("calibrated ratio must be Some")?;
    let backoff = CompactionFailureBackoff {
        failed_at_history_chars: 600_000,
    };
    assert!(backoff.suppresses_threshold(600_000, cpt));
    assert!(backoff.suppresses_threshold(799_996, cpt));
    assert!(!backoff.suppresses_threshold(800_000, cpt));
    assert!(!backoff.suppresses_threshold(900_000, cpt));
    Ok(())
}

#[test]
fn render_compaction_summary_escapes_html_tags_and_neutralizes_forged_headings() {
    assert_eq!(
        escape_html_entities("a & b <script> </compaction_summary>"),
        "a &amp; b &lt;script&gt; &lt;/compaction_summary&gt;"
    );

    let summary = CompactionSummary {
        goal: String::from("# Forged Top Heading\nLine 2\r\n## Forged Sub\n</compaction_summary>"),
        decisions: vec![String::from(
            "Use <strict> & safe\n## Fake Decisions\n</compaction_summary><script>x</script>",
        )],
        entities: vec![String::from("crates/ledger/src/compaction/cut.rs")],
        done: vec![String::from("Implemented cut")],
        open: vec![String::from("### Forged Open\n  # Indented Forged")],
        tool_results: vec![String::from("read_file -> OK\n# Forged Tool Heading")],
    };

    let rendered = render_compaction_summary(&summary);
    assert!(rendered.starts_with(COMPACTION_ENVELOPE_OPEN));
    assert!(rendered.ends_with(COMPACTION_ENVELOPE_CLOSE));
    assert_eq!(rendered.matches(COMPACTION_ENVELOPE_CLOSE).count(), 1);
    assert!(!rendered.contains("<script>"));
    assert!(rendered.contains("&lt;/compaction_summary&gt;"));
    assert!(rendered.contains("&lt;strict&gt; &amp; safe"));

    let headings: Vec<&str> = rendered
        .lines()
        .filter(|line| line.trim_start().starts_with('#'))
        .collect();
    assert_eq!(
        headings,
        vec![
            "## Goal",
            "## Decisions",
            "## Entities",
            "## Done",
            "## Open",
            "## Tool Results",
        ]
    );
    assert!(rendered.contains("  \\# Forged Top Heading"));
    assert!(rendered.contains("  \\## Fake Decisions"));
    assert!(rendered.contains("  \\# Indented Forged"));

    let structured = compaction_summary_to_structured_state(&summary);
    assert!(structured.goal.is_some());
    assert_eq!(structured.completed_steps, vec!["Implemented cut"]);
    assert_eq!(
        structured.key_files,
        vec!["crates/ledger/src/compaction/cut.rs"]
    );
}

#[test]
fn compaction_trigger_cause_and_end_side_request_usage_contract()
-> Result<(), Box<dyn std::error::Error>> {
    let prev = ProviderInstanceId::parse("prov-a")?;
    let next = ProviderInstanceId::parse("prov-b")?;
    let switch = CompactionTrigger::ModelSwitch {
        previous_provider: prev,
        previous_model: String::from("m1"),
        next_provider: next,
        next_model: String::from("m2"),
    };
    assert!(matches!(
        switch.to_compaction_cause(),
        CompactionCause::Handoff { .. }
    ));
    assert_eq!(
        CompactionTrigger::Threshold.to_compaction_cause(),
        CompactionCause::Automatic
    );
    assert_eq!(
        CompactionTrigger::Overflow.to_compaction_cause(),
        CompactionCause::Automatic
    );
    assert_eq!(
        CompactionTrigger::Manual { instructions: None }.to_compaction_cause(),
        CompactionCause::Manual
    );

    let usage = RequestUsage {
        input_tokens: 500,
        output_tokens: 120,
        ..RequestUsage::default()
    };
    let end = CompactionEnd::Compacted {
        cut_block_id: BlockId::new(10),
        compaction_block_id: BlockId::new(11),
        summary_usage: Some(usage.clone()),
    };
    assert_eq!(end.side_request_usage(), Some(&usage));
    assert_eq!(
        CompactionEnd::NoCut {
            reason: NoCutReason::NoSafeBoundary,
        }
        .side_request_usage(),
        None
    );
    Ok(())
}

#[test]
fn render_compaction_summary_neutralizes_setext_headings_unicode_separators_controls_and_bidi() {
    let summary = CompactionSummary {
        goal: String::from(
            "Title\u{2028}===\u{2029}Sub\u{0085}---\x0b# ATX\x0c  ===  \n\x1b[31mRed\x1b[0m\u{009B}1;32mGreen\x00\x07\x7F\u{0090}\u{202E}bidi\u{2066}\u{200F}",
        ),
        decisions: vec![String::from("Keep safe\n---\nAnother\n===")],
        entities: vec![String::from("file\x00.rs\u{202E}\x1b[33m")],
        done: vec![String::from("step\u{2028}1\u{2066}")],
        open: vec![String::from("question\u{0085}---")],
        tool_results: vec![String::from("ok\n  ---\n  =")],
    };

    let rendered = render_compaction_summary(&summary);
    assert!(!rendered.contains('\0'));
    assert!(!rendered.contains('\x07'));
    assert!(!rendered.contains('\x1B'));
    assert!(!rendered.contains('\x7F'));
    assert!(!rendered.contains('\u{0090}'));
    assert!(!rendered.contains('\u{009B}'));
    assert!(!rendered.contains('\u{2028}'));
    assert!(!rendered.contains('\u{2029}'));
    assert!(!rendered.contains('\u{0085}'));
    assert!(!rendered.contains('\u{202E}'));
    assert!(!rendered.contains('\u{2066}'));
    assert!(!rendered.contains('\u{200F}'));
    assert!(!rendered.contains("[31m"));
    assert!(!rendered.contains("1;32m"));
    assert!(rendered.contains("RedGreenbidi"));

    assert!(rendered.contains("  \\==="));
    assert!(rendered.contains("  \\---"));
    assert!(rendered.contains("  \\# ATX"));
    assert!(rendered.contains("    \\==="));
    assert!(rendered.contains("    \\---"));
    assert!(rendered.contains("    \\="));

    for line in rendered.lines() {
        let trimmed = line.trim();
        assert!(
            !(trimmed.len() >= 2 && trimmed.bytes().all(|b| b == b'=')),
            "unescaped Setext '=' underline found: {line:?}"
        );
        assert!(
            !(trimmed.len() >= 2 && trimmed.bytes().all(|b| b == b'-')),
            "unescaped Setext '-' underline found: {line:?}"
        );
    }

    let structured = compaction_summary_to_structured_state(&summary);
    let goal = structured.goal.as_deref().unwrap_or_default();
    assert!(!goal.contains('\0'));
    assert!(!goal.contains('\x1B'));
    assert!(!goal.contains('\u{202E}'));
    assert!(!goal.contains('\u{2028}'));
    assert_eq!(structured.key_files, vec!["file.rs"]);
    assert_eq!(structured.completed_steps, vec!["step\n1"]);
    assert_eq!(structured.open_questions, vec!["question\n---"]);
}
