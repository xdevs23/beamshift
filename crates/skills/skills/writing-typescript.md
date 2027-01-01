+++
id = "writing-typescript"
title = "Writing TypeScript"
description = "Strict TypeScript typing, closed enums, discriminated unions, boundary narrowing, and typed error handling."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".ts", ".tsx", ".mts", ".cts"]
+++

- Use TypeScript idioms: discriminated unions, `as const` assertions, template literal types, and exhaustive `Record<Enum, ...>` dispatch tables.
- Model closed sets as string enums (or `as const` objects referenced everywhere when `erasableSyntaxOnly` is enabled) so bare string literals are rejected by the type checker.
- Parse external text into closed sets once at system boundaries by checking against the set definition, treating unrecognized values explicitly as unknown.
- Never use `any`, type assertions (`as`, except `as const`), or non-null assertions (`!`). Narrow values with type guards (`instanceof`) or runtime validation schemas.
- Restrict `unknown` strictly to system boundaries where external data enters and decode immediately into typed models; never expose `unknown` in internal parameters, fields, or return types.
- Catch only expected errors checked via `instanceof`, map each into a typed error result, and rethrow everything else. Never return `undefined` or a silent default on failure.
- Return `undefined` only for genuine absence; return a discriminated union for multi-cause failure outcomes.
- Keep `strict`, `noUncheckedIndexedAccess`, and `exactOptionalPropertyTypes` enabled, with `no-explicit-any`, `no-unsafe-*`, and `no-non-null-assertion` enforced as errors.
