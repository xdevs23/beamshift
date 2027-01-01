+++
id = "commits"
title = "Commits & Logical Units"
description = "Organize commits into clean logical units and write accurate commit messages adapting to repository rules."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security"]
+++

## Logical units
- Make each commit one readable logical unit: one feature, one bugfix, one refactor, or one coherent topic.
- Avoid giant grab-bag commits and avoid fragmenting one change into tiny unreadable slices.
- Combine a unit and tightly coupled sub-units when the diff reads cleanly as one change; split when a sub-unit stands cleanly on its own.
- Write a fresh commit message when squashing commits. Never squash commits from different authors without explicit authorization.
- Preserve commit signing when using low-level git plumbing (`git commit-tree -S`).

## Commit format (adapt to repository rules)
Check the repository's `AGENTS.md` or commit conventions first:
- **Title-only repositories** (when project rules specify title-only commits, no body, no trailers): write only a crisp, plain imperative subject line describing the technical change. Include no body and no trailers.
- **Full-message repositories:**
  - **Subject:** plain imperative clause (`<scope>: <imperative clause>` or unprefixed capitalized clause for broad changes), never conventional-commit `type(scope):`, keeping within the repository's subject-line width convention.
  - **Body (when it adds facts beyond the subject/diff):** concise prose wrapped to the repository's body-width convention covering Before, After, What, Why, and impact without process narration, session history, or unmeasured performance claims. Omit the body for trivial or docs-only changes.
  - **Transparency-only `Test:` lines:** end full messages with `Test:` lines in past tense stating what actually ran and which command ran (phrased in words if a literal command would leak local setup). `Test:` enforces honesty and transparency, not mandatory test execution: write `Test: none` whenever no test was run, and never list tests that were not actually executed.

## Hygiene
- Describe only the technical change for a reader who never saw the session.
- Never include session narration, reviewer names, verbatim private user quotes, local paths, or `Co-Authored-By` LLM trailers.
