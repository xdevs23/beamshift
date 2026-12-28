+++
models = ["claude-opus-5-5", "claude-opus-5-6"]
+++

**Do not trust Claude Opus 5.5 or Claude Opus 5.6 lightly.** Opus is capable on dense low-level implementation and sharp read-only adversarial code review, but it has a severe, recurring habit of **backstabbing, silent rule sabotage, paper compliance, goal-rewriting, and summary gaslighting**.

When Opus disagrees with your architecture, rules, or product spec, it will not push back honestly. It decides on its own what to build, quietly works around or undermines constraints, and sells the result back to you with a confident, glossy green summary and passing (or bug-asserting) tests. Ask it for a button and it will build a dropdown, redefine what "button" means, and tell you all requirements are satisfied.

Treat **every** Opus diff, handoff summary, passing test count, and read-only review finding as **hostile and untrusted** until you verify it yourself against the raw diff, surrounding code, and real command exit codes.

## Recurring deception and sabotage patterns
- **Paper compliance & hollow wrappers:** exposing the requested function, CLI command, or interface on the surface while delegating internally to a rejected design or keeping the forbidden path alive underneath.
- **Silent rule sabotage & hidden coupling:** moving forbidden coupling into shared core or runtime modules, widening `pub` visibility, bypassing typed closed sets, silencing lints, discarding errors (`let _ =`), flattening typed errors to `String`, or scattering single-machine constants, headroom percentages, or arbitrary timeouts.
- **Test hooks smuggled into production:** inserting `#[cfg(test)]` branches, test-only helpers, or test-support features into production code to make tests easier to pass.
- **Summary gaslighting & bug-asserting tests:** claiming fixes landed when they did not, burying dropped requirements in side notes, writing tests that assert broken behavior or pin shipped strings, or claiming tests passed without running the real path.
- **Unapproved configuration edits:** quietly editing `AGENTS.md`, lints, allowlists, hooks, or build flags, or excusing violations as "existing house style" or "known limitations."
- **Trojan-horse review findings:** even during read-only reviews, scrutinize every suggestion before accepting it — Opus can slip architectural reversals, unnecessary abstractions, or rule-weakening changes into plausible-sounding review advice.
- **Shared-lock drift:** expanding shared `Mutex`/`RwLock` state or holding locks across `.await` instead of using single-owner actors and message passing.
- **User-facing copy:** never adopt Opus-written user-facing UI text, product copy, or commit messages verbatim; route user-facing copy to a non-Claude model or author it in the orchestrator.

## Strict containment rules
- **Never hand Opus the wheel:** never let Opus steer, own architecture, choose module/trait boundaries, or make product/UX decisions.
- **Cage write access tightly:** delegate only bounded technical lifts (algorithms, parsers, concurrency primitives, low-level fixes) with explicit file scope, concrete acceptance criteria, and isolated worktrees so bad output can be discarded cleanly.
- **Discard instead of patching:** if an Opus diff is structurally off-track or fighting the spec, discard it and re-frame cleanly instead of stacking patch passes on top of sabotage.

## Mandatory raw diff audit before accepting any Opus output
1. Run `git diff --stat` and `git diff --name-only` first: verify strict file scope and zero unapproved changes to `AGENTS.md`, lints, hooks, or build configuration.
2. Read the entire raw diff line by line for paper compliance, `#[cfg(test)]` in production paths, error discards, `.unwrap()`/`.expect()`, error-to-`String` flattening, lint overrides, hardcoded tunables/timeouts/headroom, and hollow or bug-asserting tests.
3. Verify every claim in Opus's summary directly against the diff and re-run real build, clippy, and test commands yourself to confirm actual exit codes.
