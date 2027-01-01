+++
id = "designing-architecture"
title = "Designing Architecture"
description = "Structure modules, layers, ownership, durable truth, adaptive limits, and clean scope."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "quick_mechanical", "security"]
+++

## Separation and ownership
- Keep data, business logic, storage, transport, and presentation in distinct layers.
- Place each part of a feature into the project's existing layer for that kind rather than creating feature folders that fuse multiple layers.
- Partition modules by owned knowledge, never by execution order (load, validate, transform, save).
- Keep boundaries (HTTP handlers, CLI commands, RPC endpoints) thin: parse input, call domain logic, encode output.
- Write business decisions as pure functions; apply state changes inside the owning entity with transactional or version checks, keeping I/O at the edges.
- Let each entity own its state and lifecycle. Avoid god objects, loose shared bags of state, and global mutable state behind locks.
- Keep task-shared state inside one owning actor/task and communicate via typed messages.
- Never let a shared infrastructure component wait for or depend on a specific consumer's setup.

## Truth, state, and decisions
- Make each decision in one place, record it once, and let all other code read that record. Delete duplicate checks that re-derive the same decision.
- Define any value shared across programs or languages once.
- Keep truth in durable storage. Events carry change signals (IDs and flags), never source payload copies; receivers fetch current state by ID and recover from crashes cleanly.
- Derive read-time projections (display keys, order, hierarchy) from durable links rather than storing redundant counters or copies.
- Never treat a cache or optimization as truth; everything must still work correctly with caches disabled.
- Prefer reactive, event-driven, demand-driven designs with backpressure over polling or imperative chains.
- Persist the target record before executing an external side effect so crash recovery can replay idempotently. Never compute first and predict future IDs.

## No hacks
- Fix hazards structurally, never with band-aids, defensive sleeps, compensating transforms, or extra catch blocks.
- Redesign any shape that keeps accumulating protective conditionals.
- Fix review findings by deleting, rewriting, or refactoring so code gets cleaner and smaller rather than bolting on patches.

## Limits and machine resources
- Never invent artificial caps, quotas, throttling, fixed headroom reserves, or arbitrary timeouts unless the product explicitly requires a product limit.
- Treat machine hardware as fixed; make code fit by profiling, streaming, parallelizing, and adapting working sets continuously at runtime.
- Never serialize or queue approved independent work behind unrelated work, locks, or self-imposed concurrency caps.

## Scope and invariants
- Never roll back settled migrations, revive retired patterns, or relax invariants for a single change.
- Build only what the task requires; delete unused, dead, or speculative code and ship changes across all affected layers in the same pass.
- Never ship stubs, placeholder text, or dead links in a completed unit.

## Low-level delegation
- Delegate gnarly low-level implementation details (syscalls, wire or binary formats, FFI, concurrency or lock-free mechanics, thorny edge-case algorithms) to the `low_level_engineering` subagent role only after you have defined the architecture, module boundaries, and interfaces.
- Never delegate architectural design, module boundaries, or API structure to `low_level_engineering`.
- Always reshape `low_level_engineering` output when it comes back: review, clean up, and integrate the result into the project's proper architecture and abstractions before landing it.
