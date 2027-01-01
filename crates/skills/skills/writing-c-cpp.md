+++
id = "writing-c-cpp"
title = "Writing C & C++"
description = "Explicit memory ownership, RAII, const/constexpr, structured cleanup, typed enums, and zero-overhead debug output."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".hxx"]
+++

- Make memory and resource ownership explicit; free every allocation in one owning place, using RAII types in C++.
- Never let a raw pointer own memory, and never return pointers into a stack frame or freed storage.
- Place immutable data in read-only memory (`const`, `constexpr`, and program memory on embedded targets).
- Align debug output with build rules: compile out any debug instrumentation that imposes measurable overhead when disabled, and allow runtime-toggleable debug diagnostics only when disabled cost imposes zero measurable performance overhead and toggling requires no restart and leaves no stale state.
- Use macros only where the language cannot express the construct; prefer inline functions, `constexpr`, and templates.
- Keep control flow structured; use `goto` only for single-direction cleanup labels at the end of a C function.
- Model closed sets as `enum class` in C++ and `enum` in C; parse external text via one explicit parser returning empty/error on unknown values, and never cast unchecked integers or strings directly to an enum.
