+++
id = "writing-kotlin"
title = "Writing Kotlin"
description = "Idiomatic Kotlin, value types, sealed state machines, small mockable interfaces, coroutines, and strict boundary typing."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".kt", ".kts"]
+++

- Use Kotlin idioms: scope functions, coroutines, channels, flows, extension functions, sealed classes with exhaustive `when`, delegated properties, value classes, and `@DslMarker` builders.
- Keep data typed until the smallest leaf rendering boundary; represent domain quantities as value types rather than raw numbers across API boundaries.
- Model closed sets as `enum class` with a serialized property parsed once at arrival; never dispatch on raw strings.
- Model finite states as sealed hierarchies (exposed as `StateFlow` when observed) and immutable records as `data class`es validating invariants in `init` with `require`.
- Type errors as `@Serializable` structures/enums and convert them centrally rather than scattering ad-hoc `try`/`catch` blocks.
- Split capabilities into small, clean, mockable interfaces so business logic never calls client libraries directly; keep fakes and test doubles strictly inside test modules when needed rather than polluting production packages.
- Decode every database or RPC payload into typed `@Serializable` models; never assemble untyped JSON maps in business logic.
- Mark internal implementations `internal`, wrap resource lifetimes in scoped blocks (`database.transaction { }`), and keep debug logging zero-overhead or stripped in release builds.
- Override `hashCode` to match whenever overriding `equals`, and never delegate via `by obj::prop` to a replaceable reference.
