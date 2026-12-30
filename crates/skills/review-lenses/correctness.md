+++
id = "correctness"
title = "Correctness, Completeness & Performance"
description = "Logic bugs, edge cases, concurrency races, type safety, runtime cost, error-handling discipline, and persistence invariants."
always = false
inherit_language_extensions = true
include_language_skills = true
include_board_context = false
include_agents_md = false
extensions = [".js", ".jsx", ".mjs", ".cjs", ".sh", ".bash", ".zsh", ".sql"]
path_patterns = ["migrations/", "*store*", "*db*"]
signal_terms = []
+++

Audit functional correctness, completeness, concurrency safety, error handling, persistence invariants, and runtime cost.

## Logic, edge cases & completeness
- Trace boundary conditions: empty inputs, single-element inputs, truncated streams, malformed UTF-8 or binary bytes, integer overflow/underflow/truncation, path normalization edge cases, and partial-failure cleanup.
- Flag unfinished paths, stubs, dead branches, unhandled enum variants, broken caller assumptions, or missing updates across affected layers.
- Verify every returned value and error is handled or propagated; flag silent fallbacks, sentinel values masking absence, or unordered collections determining observable output.

## Concurrency & lifecycle safety
- Check for data races, lock-ordering deadlocks, holding locks across `.await` or blocking I/O, check-then-act race windows, lost wakeups, leaked tasks or handles, and stale state after cancellation or crash recovery.
- Verify peers, child processes, and remote resources are torn down only on real lifecycle or fatal signals rather than merely because they are slow.

## Type safety, errors & persistence
- Flag raw JSON or untyped map string indexing where a typed model fits, stringly-typed closed sets, reliance on enum declaration order, unchecked casts/assertions, or type-safety holes.
- Enforce `handling-errors`: fail-loud typed errors naming the failed operation and preserving underlying `source()` causes (never flattened into strings), zero `.unwrap()`/`.expect()`/`panic!`/swallowed failures, retries restricted to known-transient errors on idempotent operations with explicit lifecycle stop conditions, and active retries reported honestly without silently discarding good state.
- Enforce `storing-data`: queries confined to the owning store component with no raw database handles leaked outward, logical mutations executed in one transaction without network I/O inside transactions, partial updates writing only caller-supplied fields with conditional SQL guards/CAS instead of application check-then-act, forward-only migrations leaving settled migrations untouched, and no persisted columns duplicating read-derivable values.

## Runtime cost & resource discipline
- Flag quadratic or unbounded scans on hot paths, redundant allocations or full-tree copies, blocking calls inside async contexts, buffering entire files/payloads when streaming applies, and pre-allocating buffers from untrusted remote lengths.
