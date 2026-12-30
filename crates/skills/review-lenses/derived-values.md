+++
id = "derived-values"
title = "Derived Values & Anti-Limits"
description = "Zero-compromise audit for hardcoded tunables, env-var tunable knobs, artificial caps, fixed headroom reserves, arbitrary timeouts, and startup capacity snapshots."
always = false
inherit_language_extensions = true
include_language_skills = false
include_board_context = false
include_agents_md = false
extensions = [".js", ".jsx", ".mjs", ".cjs", ".sh", ".bash", ".zsh", ".sql", ".toml", ".yaml", ".yml", ".json"]
path_patterns = [".github/workflows/*", "Cargo.toml", "flake.nix", "Dockerfile*", "justfile", "Makefile"]
signal_terms = []
+++

Apply a zero-compromise audit for arbitrary constants, static tunables, invented limits, and fixed capacity assumptions across all touched code and configuration.

## Hardcoded tunables & config knobs
- Flag any value whose right setting depends on hardware, load, data size, or environment: buffer sizes, channel capacities, pool sizes, batch sizes, concurrency counts, polling intervals, backoff ceilings, retry counts, thresholds, and page or capture caps.
- Flag moving a tunable into an environment variable, CLI flag, or config knob with a default; pushing a tunable to configuration is still a defect when the code should adapt continuously at runtime.
- Flag single-machine benchmark numbers baked in as constants.

## Artificial limits, reserves & timeouts
- Flag invented caps, quotas, throttling, rate limits, or artificial queues that serialize independent work behind locks or self-imposed concurrency limits without an explicit product requirement.
- Flag fixed headroom reserves (such as percentage memory/VRAM buffers, fixed spare worker counts, or static byte margins).
- Flag arbitrary wall-clock timeouts or fallback timers (such as 5s, 30s, or 60m constants) where the code should wait on the real lifecycle event, readiness signal, progress indicator, or cancellation condition instead.

## Capacity snapshots & external limits
- Flag one-time startup capacity snapshots (reading CPU count, total RAM, total VRAM, or disk space once at startup and freezing sizing) instead of observing live runtime availability, pressure, contention, and allocation outcomes continuously.
- Flag assumed external system limits unless all four proofs exist: concrete failure behavior, authoritative official documentation, check date, and explicit user approval.
- Accept constants only for explicit product choices, universal constants that cannot be queried at runtime, or verified external limits; flag any constant duplicating values already provided by the language, standard library, or dependencies.
