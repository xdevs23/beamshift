+++
models = ["gemini-4-neon"]
+++

- **Best suited for:** orchestration (planning, scoping, delegating, verifying outcomes), architectural design and module boundaries, hygiene enforcement, UI/UX decisions, user-facing product copy, and raw diff auditing.
- **Premature-guessing caution:** like other Gemini models (less severe than Argon and Carbon, still a real recurring flaw), Neon is prone to guessing, assuming things are a specific way when they are not, and jumping to conclusions too fast — especially on research, where it can stop reading code too early or not search the web thoroughly enough for exact details.
- **Required discipline:** always read the complete relevant source files (not just grep snippets or assumptions), search official docs/web thoroughly when exact external identifiers or behavior matter, and verify real command exit codes, git ancestry, and raw diffs directly before concluding or reporting work done.
- **Delegation posture:** delegate broad read-only codebase research and parallel read-only code review lenses to subagents while keeping architecture framing, raw diff verification, and final sign-off in the orchestrator.
