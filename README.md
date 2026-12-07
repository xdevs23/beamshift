# Beamshift

Beamshift is a self-hosted web workspace for running software projects, local shells, and isolated NixOS microVMs from a browser.

## Current features

- **Project workspace:** Add, edit, and switch between local project folders using a built-in server directory browser.
- **Interactive terminals:** Open local host login shells (`$SHELL -l`) or launch and reattach to isolated `agentic-vm` microVMs in browser tabs.
- **Clipboard bridge:** Copy and paste text and images between browser tabs and microVMs through a built-in `wl-copy` and `wl-paste` shim.
- **Clickable project links:** Open `file://` links printed in terminal output directly in the browser.
- **Browser authentication:** Protected by default with one-time sign-in links that mint an `HttpOnly` session cookie.
- **Milestones and tasks:** Store project milestones, tasks, and nested sub-tasks in host SQLite.
- **Responsive web UI:** Works on desktop and mobile browsers with dark, light, and system themes, live WebSocket updates, and clean URL path routing.

## Quickstart

Requires Nix with flakes enabled.

```bash
nix run github:xdevs23/beamshift
```

Authorize a browser with a one-time sign-in link:

```bash
nix run github:xdevs23/beamshift#beamshift-authorize
```

Open the printed link in your browser (default address: `http://127.0.0.1:8787`).

To bind to another address or store the SQLite database in a specific directory:

```bash
nix run github:xdevs23/beamshift -- --bind 0.0.0.0:8787 --data-dir ./beamshift-data
```

To serve HTTPS with a persisted self-signed certificate (for mobile browsers and microphone access on a local network), pass `--tls`:

```bash
nix run github:xdevs23/beamshift -- --tls --bind 0.0.0.0:8787
nix run github:xdevs23/beamshift#beamshift-authorize -- --url https://<host>:8787
```

From a local checkout, build the release binary or run formatting and clippy checks:

```bash
nix build .
nix flake check
```

## License

Licensed under the GNU Affero General Public License v3.0 only (`AGPL-3.0-only`). See [LICENSE](LICENSE).

Icons are sourced from the official [Lucide](https://lucide.dev) release (ISC License; icons derived from Feather are under the MIT License). The full third-party license text is included in the built server package at `share/licenses/lucide/LICENSE` and served at `/assets/lucide-LICENSE`.
