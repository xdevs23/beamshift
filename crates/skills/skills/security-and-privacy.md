+++
id = "security-and-privacy"
title = "Security & Privacy"
description = "Fail-closed access control, authority vs consent, cryptography, secret redaction, TLS, and allowlisted outputs."
delivery = "auto"
tier = "scoped"
roles = ["security", "coding", "implementer", "low_level_engineering", "quick_mechanical", "reviewer"]
default_for_roles = ["security"]
actions = ["security_and_privacy"]
touched_path_patterns = ["*auth*", "*access*", "*perm*", "*sec*", "*crypto*", "*token*", "*secret*", "*oauth*", "*policy*"]
signal_terms = ["auth", "authentication", "authorization", "permission", "permissions", "access control", "token", "tokens", "secret", "secrets", "crypto", "cryptography", "tls", "cors", "origin", "sandbox", "mount isolation", "privacy", "credential", "credentials"]
+++

- Fail closed on every trust boundary. Deny access for unknown, missing, expired, or malformed identities. Never reveal in a refusal whether a hidden resource exists.
- Enforce permissions by exact resource identifier and scope. Never widen scope through implied permissions or ambient state.
- Never ship insecure defaults, default passwords, automatic logins, shared cross-installation keys, or shared seeds/UUIDs. Leave per-installation security values without defaults.
- Separate authority from consent: authority proves whether a caller may act on a resource; consent proves whether a person approved the action. Never let consent grant authority, authority count as consent, or auto-approval bypass access control.
- Store cryptographic records (password hashes, encrypted blobs, tokens) alongside their algorithm and parameters, and validate parameters against minimums before trusting them.
- Wrap secrets in types with redacted `Display` and `Debug` implementations so secrets can never leak into logs, errors, or panic output. Strip credentials before truncating diagnostics.
- Never disable transport security or certificate verification; add private CAs to the trust store instead.
- Construct all outgoing API, telemetry, and cross-boundary payloads using an explicit field allowlist so internal or sensitive fields cannot leak by accident.
- Minimize personal data retention and avoid third-party network requests that leak user IP addresses or metadata unless explicitly authorized.
