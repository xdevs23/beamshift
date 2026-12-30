+++
id = "architecture"
title = "Architecture & Boundaries"
description = "Hollow Lattice compliance, layer separation, domain ownership, generality, and abstraction quality."
always = false
inherit_language_extensions = true
include_language_skills = true
include_board_context = false
include_agents_md = false
extensions = [".js", ".jsx", ".mjs", ".cjs", ".sql", ".toml"]
path_patterns = ["Cargo.toml", "flake.nix", "package.json", "go.mod", "pyproject.toml", "CMakeLists.txt"]
signal_terms = []
+++

Audit architecture, module boundaries, ownership, and abstraction discipline across the diff and surrounding code.

## Hollow Lattice & extensibility
- Flag shared core code that knows about concrete implementations, providers, drivers, lenses, or domain cases.
- Flag hand-maintained central `match`/`switch` tables, catch-all enums, or registration lists where a layer registry generated from existing manifests or directory discovery belongs.
- Flag dispatching by probing keys or guessing from string names instead of explicit typed identifiers carried in data.
- Flag sibling implementations referencing each other directly instead of plugging into a shared neutral contract.

## Layer separation & ownership
- Verify data, business logic, storage, transport, and presentation remain in distinct layers; flag handlers, CLI commands, or RPC boundaries that embed domain logic or raw storage access instead of parsing input, calling domain logic, and encoding output.
- Flag god objects, loose shared bags of state, global mutable state behind locks, or shared infrastructure depending on a specific consumer's setup.
- Verify incoming data is converted into typed domain models at layer boundaries rather than passing raw wire dictionaries or database handles unchanged across layers.

## Truth, generality & abstraction quality
- Flag duplicate decision logic re-deriving choices already recorded elsewhere, events carrying source payload copies instead of change signals (IDs/flags), cached/derived values persisted as truth, or external side effects executed before persisting durable records.
- Single-caller indirection is acceptable when it forms a real abstraction boundary for future consumers or isolates a genuine domain, storage, or transport seam; flag hollow pass-through wrappers, empty forwarding layers, and speculative indirection that add no real abstraction or invariant.
- Flag parallel mechanisms that differ only in input source, cadence, or scope and should be unified into one simpler general primitive, or redundant modes/enum variants that should be values of one general type.
- Flag band-aids, defensive sleeps, compensating transforms, or stacked protective conditionals where a structural fix is required.
