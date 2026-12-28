# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

from dataclasses import dataclass, field
from datetime import date, datetime, time
from enum import Enum
import json
import os
from pathlib import Path
import sys
import tomllib


class RecordKind(Enum):
    SHARE = "share"
    RULE = "rule"
    ENV = "env"


class RuleMode(Enum):
    RO = "ro"
    RW = "rw"
    HIDDEN = "hidden"


class ExpectedHarness(Enum):
    AGY = "agy"
    CC = "cc"
    CODEX = "codex"
    PI = "pi"


@dataclass(frozen=True)
class RawRecord:
    fields: tuple[str, ...]


@dataclass(frozen=True)
class ShareRecord:
    source: str
    guest_path: str
    mode: str
    namespace_override: str | None


@dataclass(frozen=True)
class RuleRecord:
    mode: RuleMode
    path: str
    target: str | None


@dataclass
class DiscoveredMounts:
    gemini_dir: str | None = None
    gemini_state_dir: str | None = None
    claude_dir: str | None = None
    claude_namespaces: list[str] = field(default_factory=list)
    claude_project_paths: list[str] = field(default_factory=list)
    codex_state_dir: str | None = None
    codex_host_config_toml: str | None = None
    pi_agent_dir: str | None = None
    pi_has_mcp_override: bool = False


CODEX_STRIPPED_KEYS = frozenset(
    {
        "mcp_servers",
        "instructions",
        "developer_instructions",
        "model_instructions_file",
        "notify",
        "compact_prompt",
        "experimental_compact_prompt_file",
    }
)

PI_SETTINGS_STRIPPED_KEYS = frozenset(
    {
        "packages",
        "extensions",
        "skills",
        "prompts",
        "themes",
    }
)

FORBIDDEN_FIELD_CHARS = frozenset(
    {"\t", "\n", "\r", "|", "\x0b", "\x0c", "\x1c", "\x1d", "\x1e", "\x85", "\u2028", "\u2029"}
)


def validate_record_field(value: str, label: str) -> None:
    if any(ch in FORBIDDEN_FIELD_CHARS for ch in value):
        raise ValueError(f"unsafe control character in {label}: {value!r}")


def format_toml_string(value: str) -> str:
    return json.dumps(value, ensure_ascii=False).replace("\x7f", "\\u007f")


def format_toml_scalar(value: object) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return repr(value)
    if isinstance(value, str):
        return format_toml_string(value)
    if isinstance(value, (datetime, date, time)):
        return value.isoformat()
    if isinstance(value, list):
        return "[" + ", ".join(format_toml_scalar(item) for item in value) + "]"
    if isinstance(value, dict):
        pairs = [f"{format_toml_key(str(k))} = {format_toml_scalar(v)}" for k, v in value.items()]
        return "{ " + ", ".join(pairs) + " }"
    raise TypeError(f"unsupported TOML scalar type: {type(value).__name__}")


def format_toml_key(key: str) -> str:
    if key and key.isascii() and all(ch.isalnum() or ch in ("_", "-") for ch in key):
        return key
    return format_toml_string(key)


def strip_codex_table(table: dict[str, object]) -> dict[str, object]:
    out: dict[str, object] = {}
    for key, value in table.items():
        if key in CODEX_STRIPPED_KEYS:
            continue
        if key == "profiles" and isinstance(value, dict):
            cleaned_profiles: dict[str, object] = {}
            for prof_name, prof_val in value.items():
                if isinstance(prof_val, dict):
                    cleaned_profiles[prof_name] = strip_codex_table(prof_val)
                else:
                    cleaned_profiles[prof_name] = prof_val
            out[key] = cleaned_profiles
        else:
            out[key] = value
    return out


def emit_toml_table(table: dict[str, object], prefix: tuple[str, ...], lines: list[str]) -> None:
    scalar_items: list[tuple[str, object]] = []
    nested_tables: list[tuple[str, dict[str, object]]] = []
    array_tables: list[tuple[str, list[dict[str, object]]]] = []
    for key, value in table.items():
        if isinstance(value, dict):
            nested_tables.append((key, value))
        elif isinstance(value, list) and value and all(isinstance(item, dict) for item in value):
            array_tables.append((key, value))
        else:
            scalar_items.append((key, value))

    if prefix and (scalar_items or (not nested_tables and not array_tables)):
        header = ".".join(format_toml_key(part) for part in prefix)
        lines.append(f"[{header}]")
    for key, value in scalar_items:
        lines.append(f"{format_toml_key(key)} = {format_toml_scalar(value)}")
    if scalar_items and (nested_tables or array_tables):
        lines.append("")
    for key, subtable in nested_tables:
        emit_toml_table(subtable, prefix + (key,), lines)
        lines.append("")
    for key, entries in array_tables:
        header = ".".join(format_toml_key(part) for part in (prefix + (key,)))
        for entry in entries:
            lines.append(f"[[{header}]]")
            entry_scalars = [(k, v) for k, v in entry.items() if not isinstance(v, dict)]
            entry_nested = [(k, v) for k, v in entry.items() if isinstance(v, dict)]
            for sub_key, sub_val in entry_scalars:
                lines.append(f"{format_toml_key(sub_key)} = {format_toml_scalar(sub_val)}")
            for sub_key, sub_val in entry_nested:
                emit_toml_table(sub_val, prefix + (key, sub_key), lines)
            lines.append("")


def write_sanitized_codex_config(host_path: str, data_dir: Path) -> str | None:
    src = Path(host_path)
    if not src.is_file():
        return None
    try:
        parsed = tomllib.loads(src.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError) as err:
        sys.stderr.write(
            f"headless-isolation-filter: hiding unreadable or invalid codex config {host_path}: {err}\n"
        )
        return None
    filtered = strip_codex_table(parsed)
    lines: list[str] = []
    try:
        emit_toml_table(filtered, (), lines)
        rendered = "\n".join(lines).rstrip() + "\n"
        tomllib.loads(rendered)
    except (TypeError, tomllib.TOMLDecodeError) as err:
        sys.stderr.write(
            f"headless-isolation-filter: hiding codex config {host_path} after sanitization error: {err}\n"
        )
        return None
    out_path = data_dir / "codex-config.toml"
    out_path.write_text(rendered, encoding="utf-8")
    os.chmod(out_path, 0o600)
    return str(out_path)


def write_sanitized_pi_settings(pi_agent_dir: str, data_dir: Path) -> str | None:
    src = Path(pi_agent_dir) / "settings.json"
    if not src.is_file():
        return None
    try:
        parsed = json.loads(src.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as err:
        sys.stderr.write(
            f"headless-isolation-filter: hiding unreadable or invalid pi settings {src}: {err}\n"
        )
        return None
    if not isinstance(parsed, dict):
        sys.stderr.write(
            f"headless-isolation-filter: hiding non-object pi settings {src}\n"
        )
        return None
    filtered = {
        key: value for key, value in parsed.items() if key not in PI_SETTINGS_STRIPPED_KEYS
    }
    out_path = data_dir / "pi-settings.json"
    out_path.write_text(json.dumps(filtered, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    os.chmod(out_path, 0o600)
    return str(out_path)


class RuleTable:
    def __init__(self) -> None:
        self._order: list[str] = []
        self._by_path: dict[str, RuleRecord] = {}

    def set(self, mode: RuleMode, path: str, target: str | None = None) -> None:
        validate_record_field(path, "rule path")
        if target is not None:
            validate_record_field(target, "rule target")
        if path not in self._by_path:
            self._order.append(path)
        self._by_path[path] = RuleRecord(mode=mode, path=path, target=target)

    def records(self) -> list[RawRecord]:
        out: list[RawRecord] = []
        for path in self._order:
            rec = self._by_path[path]
            if rec.mode is RuleMode.HIDDEN:
                out.append(RawRecord((RecordKind.RULE.value, rec.mode.value, rec.path)))
            else:
                if rec.target is None:
                    raise ValueError(f"missing target for {rec.mode.value} rule {rec.path}")
                out.append(RawRecord((RecordKind.RULE.value, rec.mode.value, rec.path, rec.target)))
        return out


def parse_share_record(fields: tuple[str, ...]) -> ShareRecord:
    if len(fields) not in (4, 5):
        raise ValueError(f"malformed share record: {fields!r}")
    for field_val in fields[1:]:
        validate_record_field(field_val, "share field")
    return ShareRecord(
        source=fields[1],
        guest_path=fields[2],
        mode=fields[3],
        namespace_override=fields[4] if len(fields) == 5 else None,
    )


def parse_and_discover(
    lines: list[str],
) -> tuple[list[RawRecord], RuleTable, DiscoveredMounts]:
    non_rule_records: list[RawRecord] = []
    rules = RuleTable()
    mounts = DiscoveredMounts()

    for raw_line in lines:
        line = raw_line.rstrip("\r")
        if not line:
            continue
        fields = tuple(line.split("\t"))
        kind = RecordKind(fields[0])
        if kind is RecordKind.SHARE:
            share = parse_share_record(fields)
            if share.guest_path == "/root/.gemini":
                mounts.gemini_dir = share.source
            elif share.guest_path == "/root/.claude":
                mounts.claude_dir = share.source
                if share.source not in mounts.claude_namespaces:
                    mounts.claude_namespaces.append(share.source)
            elif (
                mounts.claude_dir is not None
                and share.source == mounts.claude_dir
                and share.namespace_override
            ):
                if share.namespace_override not in mounts.claude_namespaces:
                    mounts.claude_namespaces.append(share.namespace_override)
            elif share.guest_path == "/root/.codex":
                mounts.codex_state_dir = share.source
            elif share.guest_path == "/root/.pi/agent":
                mounts.pi_agent_dir = share.source
            non_rule_records.append(RawRecord(fields))
        elif kind is RecordKind.RULE:
            if len(fields) not in (3, 4):
                raise ValueError(f"malformed rule record: {fields!r}")
            mode = RuleMode(fields[1])
            path = fields[2]
            target = fields[3] if len(fields) == 4 else None
            if mode is RuleMode.HIDDEN and target is not None:
                raise ValueError(f"hidden rule must not specify a target: {fields!r}")
            if mode is not RuleMode.HIDDEN and target is None:
                raise ValueError(f"{mode.value} rule requires a target: {fields!r}")
            rules.set(mode, path, target)
            if mounts.gemini_dir and path == f"{mounts.gemini_dir}/antigravity-cli":
                mounts.gemini_state_dir = path
            for ns in mounts.claude_namespaces:
                prefix = f"{ns}/projects/"
                if mode is RuleMode.RW and path.startswith(prefix) and not path.endswith("/*"):
                    if path not in mounts.claude_project_paths:
                        mounts.claude_project_paths.append(path)
            if mounts.codex_state_dir and path == f"{mounts.codex_state_dir}/config.toml":
                mounts.codex_host_config_toml = target
            if mounts.pi_agent_dir and mode is RuleMode.RO and path == f"{mounts.pi_agent_dir}/mcp.json":
                mounts.pi_has_mcp_override = True
        elif kind is RecordKind.ENV:
            if len(fields) != 3:
                raise ValueError(f"malformed env record: {fields!r}")
            for field_val in fields[1:]:
                validate_record_field(field_val, "env field")
            non_rule_records.append(RawRecord(fields))

    return non_rule_records, rules, mounts


def verify_expected_mounts(
    mounts: DiscoveredMounts, expected_harnesses: set[ExpectedHarness]
) -> None:
    missing: list[str] = []
    if ExpectedHarness.AGY in expected_harnesses:
        if not mounts.gemini_dir:
            missing.append("agy (/root/.gemini share)")
        if not mounts.gemini_state_dir:
            missing.append("agy (antigravity-cli state rule)")
    if ExpectedHarness.CC in expected_harnesses and not mounts.claude_namespaces:
        missing.append("cc (/root/.claude share)")
    if ExpectedHarness.CODEX in expected_harnesses and not mounts.codex_state_dir:
        missing.append("codex (/root/.codex share)")
    if ExpectedHarness.PI in expected_harnesses and not mounts.pi_agent_dir:
        missing.append("pi (/root/.pi/agent share)")
    if missing:
        raise ValueError(
            "headless isolation failed closed: missing expected upstream mounts: "
            + ", ".join(missing)
        )


def apply_headless_isolation(rules: RuleTable, mounts: DiscoveredMounts, data_dir: Path) -> None:
    if mounts.gemini_dir:
        g = mounts.gemini_dir
        for rel in (
            "config/rules",
            "config/skills",
            "config/agents",
            "config/workflows",
            "config/global_workflows",
            "config/workflows.json",
            "config/hooks.json",
            "config/sidecars",
            "config/mcp_config.json",
            "config/plugins/*",
            "GEMINI.md",
            "AGENTS.md",
        ):
            rules.set(RuleMode.HIDDEN, f"{g}/{rel}")
        if mounts.gemini_state_dir:
            rules.set(RuleMode.HIDDEN, f"{mounts.gemini_state_dir}/hooks.json")

    for ns in mounts.claude_namespaces:
        for rel in (
            "CLAUDE.md",
            "CLAUDE.local.md",
            "AGENTS.md",
            "rules",
            "skills",
            "plugins",
            "agents",
            "commands",
            "hooks",
            "settings.json",
            "settings.local.json",
        ):
            rules.set(RuleMode.HIDDEN, f"{ns}/{rel}")
    for project_path in mounts.claude_project_paths:
        rules.set(RuleMode.HIDDEN, f"{project_path}/memory")

    if mounts.codex_state_dir:
        c = mounts.codex_state_dir
        rules.set(RuleMode.HIDDEN, f"{c}/skills")
        rules.set(RuleMode.HIDDEN, f"{c}/AGENTS.md")
        rules.set(RuleMode.HIDDEN, f"{c}/AGENTS.override.md")
        if mounts.codex_host_config_toml:
            sanitized = write_sanitized_codex_config(mounts.codex_host_config_toml, data_dir)
            if sanitized is not None:
                rules.set(RuleMode.RO, f"{c}/config.toml", sanitized)
            else:
                rules.set(RuleMode.HIDDEN, f"{c}/config.toml")
        else:
            rules.set(RuleMode.HIDDEN, f"{c}/config.toml")

    if mounts.pi_agent_dir:
        p = mounts.pi_agent_dir
        for rel in (
            "AGENTS.override.md",
            "AGENTS.md",
            "AGENTS.MD",
            "CLAUDE.md",
            "CLAUDE.MD",
            "SYSTEM.md",
            "APPEND_SYSTEM.md",
            "skills",
            "prompts",
            "themes",
            "extensions/*",
            "npm",
            "git",
        ):
            rules.set(RuleMode.HIDDEN, f"{p}/{rel}")
        if not mounts.pi_has_mcp_override:
            rules.set(RuleMode.HIDDEN, f"{p}/mcp.json")
        sanitized_pi = write_sanitized_pi_settings(p, data_dir)
        if sanitized_pi is not None:
            rules.set(RuleMode.RO, f"{p}/settings.json", sanitized_pi)
        else:
            rules.set(RuleMode.HIDDEN, f"{p}/settings.json")


def filter_stream(
    raw_input: str, data_dir: Path, expected_harnesses: set[ExpectedHarness]
) -> list[str]:
    lines = raw_input.split("\n")
    non_rule_records, rules, mounts = parse_and_discover(lines)
    verify_expected_mounts(mounts, expected_harnesses)
    apply_headless_isolation(rules, mounts, data_dir)
    emitted: list[str] = []
    for rec in non_rule_records:
        emitted.append("\t".join(rec.fields))
    for rec in rules.records():
        emitted.append("\t".join(rec.fields))
    return emitted


def parse_expected_harnesses(raw: str) -> set[ExpectedHarness]:
    harnesses: set[ExpectedHarness] = set()
    for part in raw.split(","):
        trimmed = part.strip()
        if trimmed:
            harnesses.add(ExpectedHarness(trimmed))
    return harnesses


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 4) or (len(argv) == 4 and argv[2] != "--expected-harnesses"):
        sys.stderr.write(
            "usage: headless-isolation-filter.py <data-dir> [--expected-harnesses h1,h2]\n"
        )
        return 2
    data_dir = Path(argv[1])
    if not data_dir.is_dir():
        sys.stderr.write(f"headless-isolation-filter: data dir missing: {data_dir}\n")
        return 1
    expected = parse_expected_harnesses(argv[3]) if len(argv) == 4 else set()
    output = filter_stream(sys.stdin.read(), data_dir, expected)
    if output:
        sys.stdout.write("\n".join(output) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
