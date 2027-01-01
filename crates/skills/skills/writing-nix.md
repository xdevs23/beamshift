+++
id = "writing-nix"
title = "Writing Nix"
description = "Flake builds, declarative pkgs.formats generation, typed module options, and clean local evaluation."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".nix"]
+++

- Build and lock dependencies with Nix flakes (`flake.nix` + `flake.lock`).
- Generate structured configuration files declaratively with `pkgs.formats` (JSON, TOML, YAML, INI) instead of hand-interpolating config strings.
- Override flake inputs cleanly via `inputs.<name>.follows` or `--override-input`.
- Evaluate uncommitted local trees carefully (`path:.` copies untracked files including large build directories; prefer clean fileset filtering or `git+file://` when large untracked build dirs exist, and never stage files solely for Nix).
- Declare module traits and choices as typed `lib.types.enum` options defined once, read optional attributes safely with `or null`, derive overridable defaults with `lib.mkDefault`, and keep evaluated trait state printable.
