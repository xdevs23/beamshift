# Beamshift

Beamshift is a self-hosted web workspace for running software projects, local shells, and isolated NixOS microVMs from a browser.

## Current features

- **Project workspace:** Add, edit, and switch between local project folders using a built-in server directory browser.
- **Interactive terminals:** Open local host login shells (`$SHELL -l`) or launch and reattach to isolated `agentic-vm` microVMs in browser tabs.
- **Clipboard bridge:** Copy and paste text and images between browser tabs and microVMs through a built-in `wl-copy` and `wl-paste` shim.
- **Clickable project links:** Open `file://` links printed in terminal output directly in the browser.
- **Project goals and MCP endpoint:** Create, prioritize (`P0` to `P9`), link dependencies, mark done with evidence, attach `TODO.md` entries, and expose tools at `/mcp`.
- **Responsive web UI:** Works on desktop and mobile browsers with dark, light, and system themes, live WebSocket updates, and clean URL path routing.

## Quickstart

Requires Nix with flakes enabled.

```bash
nix run github:xdevs23/beamshift
```

Open `http://127.0.0.1:8787` in a browser.

To bind to another address or store the SQLite database in a specific directory:

```bash
nix run github:xdevs23/beamshift -- --bind 0.0.0.0:8787 --data-dir ./beamshift-data
```

From a local checkout, build the release binary or run formatting and clippy checks:

```bash
nix build .
nix flake check
```

## License

Licensed under the GNU Affero General Public License v3.0 only (`AGPL-3.0-only`). See [LICENSE](LICENSE).
