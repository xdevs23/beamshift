+++
id = "hollow-lattice"
title = "Hollow Lattice Architecture"
description = "Slot new modules and features cleanly into empty cells of a honeycomb lattice without editing core."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "quick_mechanical", "security"]
+++

Design systems as a hollow lattice: a stable honeycomb structure where new features, drivers, providers, or skills slot cleanly into empty cells without modifying the lattice itself.

## Core principles
- Core code containing knowledge of plugged-in implementations is defective. Never name concrete implementations, providers, or domain cases in shared core code.
- Add new kinds of components by registering them into a layer registry, never by editing a shared `switch`, `match`, or central enum.
- Dispatch incoming data to handlers via explicit identifiers carried in the data, never by probing keys or guessing from string names.
- Let data flow express intent. Before adding imperative orchestration steps, check whether adjusting the data flow produces the outcome directly.
- Design and name each platform concept independently of its first consumer; plug consumers in as subsystems beneath that concept.
- Unify parallel mechanisms into one simpler general primitive whenever they differ only in input source, cadence, or scope.
- Express narrow cases as values of one general type with an unrestricted default rather than separate modes or redundant enum variants.
- Never pass data across a layer boundary unchanged. Convert incoming data into typed domain models at the boundary without leaking peer-layer details, and convert back on return.
- Connect subsystems that must collaborate through one small named bridge interface; inject collaborators instead of fetching from global singletons.
- Keep contracts small: one or two required methods, with convenience behavior built on top. Hide substantial work behind a deep module interface instead of scattering shallow call chains across layers.

## Pluggable modules and existing manifests
- Give each project one registration mechanism and register every module through it.
- Reuse existing declarative manifests (such as `Cargo.toml` or package manifests) to bundle modules together and discover them at build time. Do not invent custom manifest file formats when existing project manifests already express membership.
- Generate registrations at build time from existing manifests or directory scans instead of maintaining hand-written registration lists.
- Deleting one entry from the declarative manifest or deleting a module file must be the only edit required to remove that implementation, and the build must still pass.
- Give each layer its own small registry for the modules in that layer instead of one global catch-all registry.
- Compile implementations in and select active ones at runtime by capability checks; never let sibling implementations reference each other.
