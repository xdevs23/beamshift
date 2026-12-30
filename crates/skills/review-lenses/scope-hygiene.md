+++
id = "scope-hygiene"
title = "Scope, Rules & Hygiene"
description = "Compliance with board task scope, verbatim user requirements, approved design drafts, repository AGENTS.md, claim accuracy, hygiene, and production/test separation."
always = true
include_language_skills = false
include_board_context = true
include_agents_md = true
extensions = []
path_patterns = []
signal_terms = []
+++

Audit compliance with task requirements, repository rules, claim honesty, hygiene, and production/test boundaries.

## Task scope, drafts & repository rules
- Cross-check the diff against the board task description, every verbatim user requirement or snippet, and any approved design draft; flag missing requirements, silent omissions, deviations from approved designs, or unrequested edits outside scope.
- Verify strict compliance with every rule in repository `AGENTS.md` (including forbidden file edits, commit format rules, comment prohibitions, and project constraints).
- Never excuse new violations in touched code as "existing house style" or because untouched legacy code broke the same rule; every touched line and new file must obey active rules.

## Claim accuracy & verification honesty
- Verify every claimed behavior, file edit, public API signature, and verification statement against the raw diff and code; flag overclaims, unexecuted checks presented as verified, or mocked checks presented as real-path proof.
- Flag stubs, placeholder text, dead links, or half-migrated changes missing updates in affected layers.

## Hygiene & boundary cleanliness
- Flag secrets, credentials, personal data, private conversation text, verbatim private user quotes, local absolute paths, host internals, session narration, AI model names used for authoring, or ignored/scratch files appearing in tracked files, tests, or commit history.
- Verify third-party licenses, copyright notices, and author attributions are preserved without silent relicensing.
- Verify strict production/test separation: flag test-only constructors, hooks, feature flags, widened visibility, or `#[cfg(test)]` branches inside non-test production code, and flag tests reading or mutating real user data instead of synthetic throwaway fixtures.
