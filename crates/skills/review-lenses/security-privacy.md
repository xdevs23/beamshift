+++
id = "security-privacy"
title = "Security & Privacy"
description = "Fail-closed access control, authority vs consent, cryptography, secret redaction, sandbox/mount isolation, injection defenses, and allowlisted boundary payloads."
always = false
include_language_skills = true
include_board_context = false
include_agents_md = false
actions = ["security_and_privacy"]
extensions = [".sql"]
path_patterns = ["*auth*", "*access*", "*perm*", "*sec*", "*crypto*", "*token*", "*secret*", "*oauth*", "*policy*", "*api*", "*route*", "*http*", "*ws*", "*mcp*", "*store*", "*db*", "*sql*", "*migration*", "*vm*", "*sandbox*", "*mount*", "*git*", "*bridge*", "*agentd*", "*harness*", "flake.nix", "Cargo.toml", "*.sql", "guest/*"]
signal_terms = ["auth", "authentication", "authorization", "permission", "permissions", "secret", "secrets", "token", "tokens", "crypto", "cryptography", "tls", "cors", "sandbox", "mount", "sql", "cookie", "session", "oauth", "privacy", "rbac", "shell", "exec"]
+++

Audit trust boundaries, access control, cryptography, secret handling, isolation, and privacy across touched security and I/O surfaces.

## Access control, authority & defaults
- Verify every trust boundary fails closed: unknown, missing, expired, or malformed identities must be denied, and refusals must never reveal whether a hidden resource exists.
- Verify permissions are enforced by exact resource identifier and scope without widening through implied permissions or ambient state.
- Verify authority and consent stay strictly separated: consent must never grant authority, authority must never count as consent, and auto-approval must never bypass access control.
- Flag insecure defaults: default passwords, automatic logins, shared cross-installation keys, or hardcoded seeds/UUIDs.

## Cryptography, transport & secrets
- Verify cryptographic records (password hashes, encrypted blobs, tokens) store their algorithm and parameters and validate parameters against minimums before trusting them.
- Flag disabled TLS, skipped certificate verification, permissive CORS/origin bypasses, or unsafe cookie/session flags.
- Flag secrets or credentials appearing in CLI arguments, environment variables, logs, error strings, panic messages, or unredacted `Display`/`Debug` implementations; verify credentials are stripped before logging or truncating diagnostics and passed only via stdin/stdout or private file descriptors.

## Injection, isolation & privacy
- Check SQL parameterization, shell/subprocess argument escaping and quoting, path confinement and symlink traversal across VM, sandbox, mount, bridge, and git boundaries, and treating untrusted external text strictly as data rather than instructions.
- Verify outgoing API, telemetry, and cross-boundary payloads are constructed from explicit field allowlists so internal or sensitive fields cannot leak.
- Flag unauthorized third-party network calls leaking user IP addresses or metadata, or unnecessary personal data retention.
