+++
id = "writing-go"
title = "Writing Go"
description = "Idiomatic Go interfaces, error wrapping, transaction closures, resource defers, and typed closed sets."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".go"]
+++

- Assert interface conformance at compile time (`var _ Handler = (*Service)(nil)`).
- Wrap every returned error with the attempted operation using `%w` (`fmt.Errorf("store session: %w", err)`).
- Execute database mutations inside a single transaction closure (`db.Update(func(tx) error { ... })`).
- Release every acquired resource with `defer` immediately after checking the acquisition error.
- Use `recover` only at top-level boundaries (request handlers, goroutine roots, FFI edges), never as a library error mechanism, and ensure deferred recovery cannot panic.
- Put codecs behind small interfaces and give each handler dedicated typed request and response structs.
- Use pointer receivers on mutating methods and prefer generics/interfaces over type switches on concrete types.
- Model closed sets as structs with an unexported field and exported package values so callers cannot fabricate arbitrary strings; parse once via a dedicated parse function and serialize via `MarshalText`.
