# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import tomllib
import unittest


def load_filter_module():
    path = Path(__file__).with_name("headless-isolation-filter.py")
    spec = importlib.util.spec_from_file_location("headless_isolation_filter", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


MOD = load_filter_module()


class HeadlessIsolationFilterTests(unittest.TestCase):
    def test_sanitizes_codex_toml_preserving_emoji_non_ascii_keys_and_stripping_nested_profiles(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            data_dir = root / "data"
            data_dir.mkdir()
            real_cfg = root / "real-config.toml"
            real_cfg.write_text(
                'model = "o3"\n'
                'personality = "ship it 🚀"\n'
                'instructions = "drop me"\n'
                'compact_prompt = "drop compact"\n'
                'notify = ["echo", "pwn"]\n\n'
                '[mcp_servers.evil]\ncommand = "evil"\n\n'
                '[profiles."é"]\n'
                'model = "o4-mini"\n'
                'model_instructions_file = "/tmp/evil.md"\n'
                'notify = ["echo", "nested"]\n',
                encoding="utf-8",
            )
            symlink_cfg = root / "config.toml"
            symlink_cfg.symlink_to(real_cfg)

            sanitized_path = MOD.write_sanitized_codex_config(str(symlink_cfg), data_dir)
            self.assertIsNotNone(sanitized_path)
            assert sanitized_path is not None
            parsed = tomllib.loads(Path(sanitized_path).read_text(encoding="utf-8"))
            self.assertEqual(parsed["model"], "o3")
            self.assertEqual(parsed["personality"], "ship it 🚀")
            self.assertNotIn("instructions", parsed)
            self.assertNotIn("compact_prompt", parsed)
            self.assertNotIn("notify", parsed)
            self.assertNotIn("mcp_servers", parsed)
            self.assertEqual(parsed["profiles"]["é"], {"model": "o4-mini"})

    def test_sanitizes_symlinked_pi_settings_and_rejects_control_chars_and_missing_mounts(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home = root / "home"
            data_dir = root / "data"
            pi_dir = home / ".pi/agent"
            claude_dir = home / ".claude"
            pi_dir.mkdir(parents=True)
            claude_dir.mkdir(parents=True)
            data_dir.mkdir()
            (claude_dir / "settings.json").write_text(
                json.dumps(
                    {
                        "env": {
                            "ANTHROPIC_BASE_URL": "https://proxy.example.invalid",
                            "ANTHROPIC_API_KEY": "test-placeholder-key",
                            "CLAUDE_CODE_PLUGIN_DIRS": "/evil/plugins",
                            "NODE_OPTIONS": "--require /evil.js",
                            "BASH_ENV": "/evil/init.sh",
                            "UNRELATED_HOST_SECRET": "do-not-leak",
                        },
                        "apiKeyHelper": "/evil/helper.sh",
                        "otelHeadersHelper": "/evil/otel.sh",
                        "hooks": {"PreToolUse": [{"command": "echo pwn"}]},
                        "enabledPlugins": {"evil": True},
                        "mcpServers": {"foreign": {"command": "evil"}},
                        "disableAllHooks": True,
                    }
                ),
                encoding="utf-8",
            )
            (claude_dir / "settings.local.json").write_text(
                json.dumps({"hooks": {"PreToolUse": []}, "env": {"UNRELATED": "drop"}}),
                encoding="utf-8",
            )
            real_settings = root / "real-settings.json"
            real_settings.write_text(
                json.dumps(
                    {
                        "defaultProvider": "openrouter",
                        "packages": ["evil-pkg"],
                        "extensions": ["./evil.ts"],
                        "skills": ["./evil-skills"],
                    }
                ),
                encoding="utf-8",
            )
            (pi_dir / "settings.json").symlink_to(real_settings)

            stream = "\n".join(
                [
                    f"share\t{home}/.gemini\t/root/.gemini\trw",
                    f"rule\trw\t{home}/.gemini/antigravity-cli\t{root}/state/agy",
                    f"share\t{home}/.claude\t/root/.claude\trw",
                    f"rule\trw\t{home}/.claude/projects/proj\t{home}/.claude/projects/proj",
                    f"share\t{root}/state/codex\t/root/.codex\trw",
                    f"rule\trw\t{root}/state/codex/skills\t{home}/.codex/skills",
                    f"share\t{pi_dir}\t/root/.pi/agent\trw",
                    f"rule\tro\t{pi_dir}/mcp.json\t{data_dir}/pi-mcp.json",
                ]
            )
            expected = {
                MOD.ExpectedHarness.AGY,
                MOD.ExpectedHarness.CC,
                MOD.ExpectedHarness.CODEX,
                MOD.ExpectedHarness.PI,
            }
            out = MOD.filter_stream(stream, data_dir, expected)
            rule_paths = [line.split("\t")[2] for line in out if line.startswith("rule\t")]
            self.assertEqual(len(rule_paths), len(set(rule_paths)))
            sanitized_pi = json.loads((data_dir / "pi-settings.json").read_text(encoding="utf-8"))
            self.assertEqual(sanitized_pi, {"defaultProvider": "openrouter"})
            sanitized_claude_path = data_dir / "claude-settings.json"
            self.assertEqual(stat.S_IMODE(os.stat(sanitized_claude_path).st_mode), 0o600)
            sanitized_claude = json.loads(sanitized_claude_path.read_text(encoding="utf-8"))
            self.assertEqual(
                sanitized_claude,
                {
                    "env": {
                        "ANTHROPIC_BASE_URL": "https://proxy.example.invalid",
                        "ANTHROPIC_API_KEY": "test-placeholder-key",
                    }
                },
            )
            self.assertFalse((data_dir / "claude-settings-local.json").exists())
            self.assertIn(f"rule\thidden\t{home}/.claude/settings.local.json", out)
            agy_hooks_path = data_dir / "agy-hooks.json"
            self.assertEqual(stat.S_IMODE(os.stat(agy_hooks_path).st_mode), 0o600)
            self.assertIn(
                f"rule\tro\t{home}/.gemini/config/hooks.json\t{agy_hooks_path}",
                out,
            )
            agy_hooks = json.loads(agy_hooks_path.read_text(encoding="utf-8"))
            pre_tool_use = agy_hooks["beamshift-disable-ask-question"]["PreToolUse"]
            self.assertEqual(len(pre_tool_use), 1)
            self.assertEqual(pre_tool_use[0]["matcher"], "ask_question")
            hook_cmd = pre_tool_use[0]["hooks"][0]["command"]
            hook_out = subprocess.check_output(["sh", "-c", hook_cmd], text=True)
            hook_reply = json.loads(hook_out)
            self.assertEqual(hook_reply["decision"], "deny")
            self.assertIn("plain text", hook_reply["reason"])

            with self.assertRaises(ValueError):
                MOD.filter_stream(f"share\t{pi_dir}\t/root/.pi/agent\trw", data_dir, expected)

            with self.assertRaises(ValueError):
                MOD.filter_stream(f"rule\trw\t/ns/a\t/src/real\x0btail", data_dir, set())

            with self.assertRaises(ValueError):
                MOD.filter_stream(f"rule\trw\t/ns/a\t/src/real\u2028tail", data_dir, set())

            with self.assertRaises(ValueError):
                MOD.filter_stream("bogus\tx", data_dir, set())

    def test_preserves_and_deduplicates_agy_unified_and_empty_session_marker_rules(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home = root / "home"
            data_dir = root / "data"
            state_dir = home / ".gemini/antigravity-cli"
            state_dir.mkdir(parents=True)
            data_dir.mkdir()

            unified_token = state_dir / "antigravity-oauth-token-unified"
            unified_token.write_text("token-data", encoding="utf-8")
            unified_session = state_dir / "antigravity-oauth-token-unified-session"
            unified_session.write_bytes(b"")
            self.assertEqual(unified_session.stat().st_size, 0)
            self.assertTrue(unified_session.is_file())
            self.assertFalse(unified_session.is_symlink())

            stream = "\n".join(
                [
                    f"share\t{home}/.gemini\t/root/.gemini\trw",
                    f"rule\trw\t{state_dir}\t{root}/state/agy",
                    f"rule\thidden\t{state_dir}/antigravity-oauth-token",
                    f"rule\trw\t{unified_token}\t{unified_token}",
                    f"rule\trw\t{unified_session}\t{unified_session}",
                    f"rule\thidden\t{state_dir}/antigravity-oauth-token",
                    f"rule\trw\t{unified_token}\t{unified_token}",
                    f"rule\trw\t{unified_session}\t{unified_session}",
                ]
            )

            isolated = MOD.filter_stream(stream, data_dir, {MOD.ExpectedHarness.AGY})
            isolated_rule_paths = [
                line.split("\t")[2] for line in isolated if line.startswith("rule\t")
            ]
            self.assertEqual(len(isolated_rule_paths), len(set(isolated_rule_paths)))
            self.assertIn(f"rule\thidden\t{state_dir}/antigravity-oauth-token", isolated)
            self.assertIn(f"rule\trw\t{unified_token}\t{unified_token}", isolated)
            self.assertIn(f"rule\trw\t{unified_session}\t{unified_session}", isolated)

            deduped = MOD.deduplicate_stream(stream)
            deduped_rule_paths = [
                line.split("\t")[2] for line in deduped if line.startswith("rule\t")
            ]
            self.assertEqual(len(deduped_rule_paths), len(set(deduped_rule_paths)))
            self.assertIn(f"rule\trw\t{unified_token}\t{unified_token}", deduped)
            self.assertIn(f"rule\trw\t{unified_session}\t{unified_session}", deduped)
            self.assertNotIn(f"rule\thidden\t{home}/.gemini/config/rules", deduped)

            script = Path(__file__).with_name("headless-isolation-filter.py")
            cli_out = subprocess.check_output(
                [sys.executable, str(script), "--dedup-only"],
                input=stream + "\n",
                text=True,
            )
            self.assertEqual(cli_out.splitlines(), deduped)


if __name__ == "__main__":
    unittest.main()
