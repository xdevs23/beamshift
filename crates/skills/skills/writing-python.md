+++
id = "writing-python"
title = "Writing Python"
description = "Idiomatic Python, strict enum closed sets, typed dataclasses/models, and zero untyped dict boundaries."
delivery = "auto"
tier = "language"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
extensions = [".py", ".pyi"]
+++

- Use idiomatic Python: context managers, dataclasses, generators, comprehensions, and clear type annotations.
- Model closed sets as `enum.Enum` — never use `Literal` string unions or `str`/`StrEnum` mixins whose members compare equal to plain strings.
- Parse incoming text into closed sets with `EnumType(text)` once at arrival, handling `ValueError` explicitly as unknown.
- Define typed request and response models using dataclasses or the project's validation library; treat bare `dict`/`Mapping`, `list[dict]`, `dict[str, Any]`, and aliases over them as untyped defects.
- Never write silent fallbacks like `value or {}` or `value or []` for caller-supplied inputs; require explicit values or explicit `None` handling.
- Keep all imports at the top of the file.
