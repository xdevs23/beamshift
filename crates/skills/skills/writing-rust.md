+++
id = "writing-rust"
title = "Writing Rust"
description = "Rust idioms, actors and message passing, strict lints, typed errors, safe concurrency, and workspace hygiene."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".rs"]
+++

- Use idiomatic Rust: iterators, exhaustive pattern matching, `Result`/`Option` combinators, and trait implementations.
- Prefer single-owner actors and typed message passing (channels + oneshot replies) over shared mutable state behind locks.
- When a lock is genuinely needed, wrap it in a short closure-scoped accessor so the guard always drops on return; never hold a lock across `.await`, acquire a second lock inside it, or call back into the same resource.
- Define shared capabilities as small traits in a neutral definitions crate; build convenience helpers as default methods. Register implementations through build-time manifest generation rather than hand-edited central lists.
- Use `#![forbid(unsafe_code)]` in every crate that does not require `unsafe`. Where `unsafe` is unavoidable, keep blocks minimal, never silence `unsafe_code`, place a `// SAFETY:` comment directly above every `unsafe` block/impl justifying necessity and every precondition, and document `# Safety` on every `unsafe fn`/`unsafe trait`.
- Inherit `[lints] workspace = true` in every member crate. Treat warnings and clippy pedantic lints as errors; never silence lints with `#[allow]`/`#[expect]`.
- Never use `.unwrap()`, `.expect()`, `panic!`, `todo!`, or `unimplemented!` in production code, and never discard values with `let _ =` or underscore-prefixed bindings. Propagate typed errors cleanly with `?` and `map_err`.
- Give each fallible crate a typed error `enum` implementing `std::error::Error` with `source()` preserving underlying causes — never flatten errors into `String` or `Box<dyn Error>`.
- Model closed domain sets as `enum`s parsed via `FromStr` at boundaries; never derive semantics from declaration position.
- Declare every external dependency once in `[workspace.dependencies]` with an exact `=` version and inherit via `.workspace = true`. Keep test-only features strictly in `[dev-dependencies]`.
- Write `#[cfg(test)]` only on `mod` declarations — never place `cfg(test)`, `cfg!(test)`, or test-support features inside production code.
- Restore stateful invariants automatically via `Drop` guards.
