+++
id = "verifying-work"
title = "Verifying Work"
description = "Verify changes on the real execution path with raw observed evidence and proportional checks."
delivery = "auto"
tier = "coding_core"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security"]
+++

- Prove every change on the real execution path across the full chain. A compiling build alone is not proof that runtime behavior works.
- If a check cannot run the real path, report it as blocked instead of claiming it passed on a mock or stand-in.
- Never build a parallel simulation to re-verify what the real environment already provides.
- Stop spawned processes by exact PID, never by name pattern (`pkill`, `killall`) or listening port.
- Separate evidence categories explicitly in reports: measured (executed and observed), compile-proven (built/typechecked but not executed), proven by reading source, decided, or open with the check needed to resolve it.
- Base every claim on raw command output, exit codes, and diffs you inspected directly, never on a subagent summary or green badge alone.
- Keep verification proportional during iteration (targeted crate tests and checks first), and run the real full verification suite for affected targets before marking work ready for review.
- Verify rendered UI changes visually on real desktop and mobile viewports when visual verification tools are available.
