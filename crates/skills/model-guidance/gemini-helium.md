+++
models = ["gemini-helium", "gemini-4-helium"]
+++

- **Best suited for:** fast, tightly scoped mechanical tasks, title generation, narrow targeted code edits, and applying well-defined review fixes inside an already sound diff.
- **Premature-guessing caution:** shares Gemini's tendency to guess, assume surrounding code works a certain way, and jump to conclusions without reading enough source code or searching thoroughly enough for exact details.
- **Boundaries:** give explicit file paths, exact symbols, and concrete acceptance criteria; require reading full target files before editing, and do not delegate open-ended system architecture or multi-subsystem redesigns without a concrete skeleton.
