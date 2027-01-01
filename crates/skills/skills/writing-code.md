+++
id = "writing-code"
title = "Writing Code"
description = "Code cleanliness, strict file sizes, strict no-prose comments, continuous runtime-adaptive tunables, typed closed sets, and mergeable changes."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security"]
+++

Follow the language skill for every language you edit.

## File size, naming, and comments
- Keep every source file under 500 lines; split cleanly by owned concern before a file grows past that boundary.
- Do not write prose comments. Make unclear code self-explanatory through structure and naming instead.
- The only allowed comments are:
  - SPDX identifiers and license/legal headers;
  - necessary non-prose technical markers (such as Rust `// SAFETY:` comments explaining safety preconditions);
  - consumer-facing public API documentation explaining caller contracts (never narrating internal implementation).
- Leave untouched comments written by other contributors on lines you do not edit.
- Name every type, value, and function with plain domain words for what it is or does. Start action functions with a verb (`findCartsReferencingProduct`). Avoid metaphors and grab-bag names (`util`, `misc`, `helper`).
- Pass all project formatters and linters with warnings treated as errors. Never silence checks or warnings with suppression attributes, excluded paths, or lowered lint settings; fix the underlying defect instead.

## Continuous runtime-adaptive tunables (zero arbitrary constants)
- Treat any value whose right setting depends on hardware, load, data, or environment (buffer sizes, pool sizes, concurrency counts, intervals, thresholds, timeouts, headroom margins) as a tunable.
- Never hardcode tunables, never move them into environment variables or config knobs, and never copy single-machine benchmark measurements as constants.
- Never rely on fixed headroom reserves (such as "5% buffer" or "10% headroom"), arbitrary timeouts (such as "30s timeout" or "60m fallback"), or one-time startup capacity snapshots (such as reading total memory or total VRAM once at startup).
- Continuously observe live runtime availability and pressure (available memory/VRAM, rate of change, volatility, load, PSI indicators) and adapt working sets and headroom dynamically. When nothing else is using a resource, allow full usage without preallocating; when contention or volatility rises, expand headroom conservatively and handle allocation failures cleanly.
- Replace timeouts with the real lifecycle event, readiness signal, or progress state they wait for.
- Write constants only for true product choices, universal constants that cannot be queried at runtime, or proven external system limits. Never duplicate constants already defined by the language, standard library, or dependencies.

## Typed data and closed sets
- Type data everywhere. Never index raw JSON or untyped maps by string keys when a typed model fits; key constants are still string access.
- Make illegal states unrepresentable. Parse incoming text into closed-set enums once at the boundary, convert back to text only when leaving the program, and never derive meaning from enum declaration order.
- Define each closed set once in its owning domain module and reference that definition everywhere else.
- Convert external requests and responses inside dedicated edge adapters; never assemble wire dictionaries in business logic.
- Represent absence explicitly (`Option`/nullable/empty/error), never with sentinel values or silent defaults for required caller inputs.
- Use, handle, or propagate every returned value and error. Never discard values with `_` bindings.
- Never let an unordered collection determine an observable outcome; sort or fail on ambiguity.
- Stream files and payloads instead of buffering entire payloads in memory, and allocate as data arrives rather than trusting remote claimed lengths.

## Parallel-mergeable changes and dependencies
- Shape edits so parallel work merges without conflicts: put new behavior in new files and minimize edits to shared files.
- Write every piece of logic once and reuse existing project utilities and patterns.
- Be pragmatic about dependencies vs hand-rolling: do not hand-roll parsers or protocols for established formats when a vetted crate/library is appropriate, and when the project already uses an ecosystem (such as `tokio`), using a small matching crate from that ecosystem is preferable to reinventing fragile plumbing. Always check security/maintenance before adding any new dependency.
- Never copy rule-breaking code or cite existing code as "house style" to justify new violations.
- Never include repository-local paths in strings meant for a model.
- When delegating gnarly low-level implementation details (syscalls, wire or binary formats, FFI, concurrency or lock-free mechanics, thorny edge-case algorithms) to a `low_level_engineering` subagent, define the architecture and interfaces first, never delegate architectural design or module boundaries to it, and always review, clean up, and reshape its returned output into the project's proper architecture and abstractions before landing it.
