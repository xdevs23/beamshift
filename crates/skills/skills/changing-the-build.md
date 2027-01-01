+++
id = "changing-the-build"
title = "Changing The Build"
description = "Proportional local vs full verification, zero-overhead runtime debug toggles, reproducible builds, and no vendored assets."
delivery = "auto"
tier = "scoped"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security"]
actions = ["changing_the_build"]
touched_path_patterns = ["flake.nix", "flake.lock", "*.nix", "Cargo.toml", "Cargo.lock", "build.rs", "package.json", "Makefile", "CMakeLists.txt", "Dockerfile*", ".github/workflows/*", "justfile", "pyproject.toml", "go.mod"]
signal_terms = ["build", "nix", "flake", "cargo", "ci", "release", "packaging", "dependency", "dependencies", "debug build", "debug toggle", "debug toggles"]
+++

## Reproducibility and dependencies
- Build critical paths (boot, packaging, deployment) on declarative build mechanisms rather than fragile ad-hoc shell scripts.
- Keep builds reproducible: lock every dependency to an exact version verified by checksum so a clean checkout builds with one command and zero manual steps.
- Put only generator output into generated build artifacts, never diagnostic noise.
- Never download or commit external assets (fonts, icons, third-party files) into the repository. Fetch them through locked build inputs or official package dependencies with original licenses and notices preserved.
- Before adding a dependency or choosing a version, verify the current release, documentation, and security status.

## Proportional target and platform testing
- Split verification cleanly into fast local checks (targeted crates, unit tests, lints for what actually changed) and full checks (workspace/platform coverage before shipping).
- Do not rebuild every declared platform or target on every small edit; test the exact platform-specific differences that actually matter for each change.

## Debug instrumentation
- Compile out any debug instrumentation that carries measurable runtime overhead when disabled.
- Runtime-toggleable debug options are welcome in release builds if and only if they impose zero measurable performance overhead while disabled, toggle live without a restart, and leave no unexpected side effects or stale state when toggled back off.
