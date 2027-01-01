+++
id = "hygiene"
title = "Hygiene"
description = "Control what enters tracked files, commits, secrets, scratch directories, and external outputs."
delivery = "auto"
tier = "universal"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "designer", "copywriter", "reviewer", "project_manager", "scratch"]
+++

Apply these rules to everything that leaves the machine or enters tracked files: commits, branches, pull requests, issues, comments, published docs, packages, and tests. Project rules in `AGENTS.md` apply on top.

## Tracked files and history
- Keep private conversation text, verbatim user quotes, local setup facts, machine internals, local absolute paths, AI model names used to author code or commits, session facts, personal data, and secrets out of every tracked file and commit message.
- Write every tracked file and commit message so an external reader who never saw the session understands it cleanly.
- Rewrite only unpushed history while preserving commit authors. Never rewrite pushed history or delete remote refs unless explicitly requested.
- Never commit scratch files, private specs, prompts containing private text, or ignored directories.

## Secrets and personal data
- Never put secrets in chat messages, CLI arguments, environment variables, logs, error messages, or screenshots.
- Pass secrets to helper processes only over stdin/stdout or private file descriptors, never via CLI arguments or environment variables visible to other processes.
- Keep secrets only in owner-readable protected storage and load them at runtime.
- Strip credentials from diagnostics and outputs before logging or truncating.
- Discard single-operation passwords immediately after use.
- Never read credential files or personal data into the conversation.

## Scratch storage and cleanup
- Use `.cache/` at the project root (verify with `git check-ignore` first) for ephemeral scratch files, drafts, downloaded research material, and throwaway worktrees.
- Use `.local/` (verify with `git check-ignore` first) only for local files needed later that cannot be reproduced; delete them as soon as they are no longer needed.
- Treat `/tmp` as disposable; never store large files or needed artifacts there.
- Clean up temporary build outputs, scratch files, test captures, and finished throwaway worktrees when a task completes. Keep deliverables created for the user to inspect.
- Reading and review stages must not write files into the project tree, `.cache/`, or `.local/`.

## Host and third-party material
- Never modify or delete user configuration files on the host.
- Never commit proprietary upstream code or proprietary prompt text into a public repository.
- Preserve all licenses, copyright notices, and author attributions on adopted third-party code. Never silently relicense adopted code or put third-party trademarks under the project license.
- Never pass git identity flags (`-c user.name=...`, `--author`) or add `Co-Authored-By` lines mentioning an LLM unless explicitly requested.
