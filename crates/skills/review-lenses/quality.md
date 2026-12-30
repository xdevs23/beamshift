+++
id = "quality"
title = "Code Quality & Maintainability"
description = "Changeability, naming, strict no-prose comments, file size limits, duplicate logic, test integrity, dependency pragmatism, and senior-engineer catch-all."
always = false
inherit_language_extensions = true
include_language_skills = true
include_board_context = false
include_agents_md = false
extensions = [".js", ".jsx", ".mjs", ".cjs", ".sh", ".bash", ".zsh", ".css", ".scss", ".html", ".vue", ".svelte", ".sql"]
path_patterns = ["tests/", "*_test.*", "*_tests.*", "*.test.*", "*.spec.*", "test_*.py", "tests.rs"]
signal_terms = []
+++

Audit maintainability, clarity, test integrity, and dependency pragmatism with senior-engineer judgment.

## File size, comments, naming & lints
- Flag any source file reaching or exceeding 500 lines that should be split cleanly by owned concern, or modules partitioned by execution order rather than owned knowledge.
- Enforce strict no-prose comments: flag any prose comments added or edited in the diff. Only SPDX/license headers, necessary non-prose technical markers (such as Rust `// SAFETY:` preconditions), and consumer-facing public API contracts are permitted.
- Flag vague, misleading, or grab-bag names (`util`, `misc`, `helper`), action functions not starting with a verb, unused/dead code, and lint suppressions (`#[allow]`, `#[expect]`, linter disables, excluded paths) hiding underlying defects.

## Duplicate logic & changeability
- Flag copy-pasted logic that duplicates an existing project utility or repeats the same rule across multiple places.
- Flag tangled control flow, overly deep nesting, or fragile implicit coupling that makes future changes hazardous.

## Test integrity
- Flag hollow tests that grep stored source files, prompts, docs, or configs for substrings, or tests that assert shipped constants/configuration values back against themselves.
- Flag bug-asserting tests that lock in broken behavior, tests using wall-clock sleeps or arbitrary timeouts instead of deterministic progress signals, and tests that rely on mocks or simulations where real local infrastructure (such as SQLite) should run.
- Flag redundant tests duplicating assertions already proven at the right layer, or tests named after ticket IDs instead of failure mechanisms.

## Dependencies vs hand-rolling & catch-all
- Evaluate dependencies pragmatically rather than dogmatically: adding a vetted dependency—especially a small matching crate or package from an ecosystem the project already uses—is often preferable to fragile hand-rolled parsers, protocols, or plumbing (unless replacing a dependency is the explicit task).
- Flag unpinned/unlocked dependency versions, vendored external assets, or bloated/unvetted dependencies pulled in for trivial tasks.
- Report any other concrete maintainability defect a senior engineer would block before merge.
