+++
id = "building-screens"
title = "Building Screens"
description = "Backend truth, URL-driven overlays, responsive desktop dialogs vs mobile fullscreen views, Settings-only theme control, and Tailwind styling."
delivery = "auto"
tier = "scoped"
roles = ["designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["designer"]
actions = ["design_ui"]
touched_path_patterns = ["*.css", "*.scss", "*.html", "*.tsx", "*.jsx", "*.vue", "*.svelte", "crates/web/", "frontend/", "ui/", "components/", "screens/", "styles/"]
signal_terms = ["ui", "screen", "screens", "layout", "css", "tailwind", "styling", "dialog", "modal", "mobile", "responsive", "theme", "frontend"]
+++

- Display backend decisions on screen instead of recomputing them in UI code. Avoid duplicate copies of backend truth.
- Submit mutations cleanly and synchronize updated state through the same reload or live subscription path (WebSocket, SSE, or query reload) used on full reload.
- Build entity creation and editing on one shared form so create and edit never diverge.
- Store open overlay state (drawers, sheets, dialogs, panels, active tabs) in the URL rather than ephemeral memory alone so browser reload and Back restore the exact view.

## Responsive overlays and navigation
- On desktop, modal dialogs and side drawers are fine when they fit the workflow.
- On mobile, never show cramped or awkwardly sized dialogs: present detail and form overlays as a fullscreen view with a top-left close (`×`) or back (`←`) control wired directly to the device/browser Back action.

## Theme and styling
- Support both dark and light themes on every screen following the system preference by default.
- Place the theme switcher in Settings only — never clutter every page with a per-page theme toggle.
- Whenever CSS is involved, use Tailwind. Write raw CSS only for semantic design tokens (`oklch()`), `@theme` mappings, shared component primitives, and `@keyframes` utilities cannot express.
- Never use Tailwind `dark:` variants in markup; drive dark and light themes exclusively through semantic CSS custom properties.
- Pass runtime-varying visual values (such as pointer coordinates or progress percentages) through CSS custom properties.
- Serve all stylesheets, scripts, icons, and fonts from the product host itself, never from third-party CDNs.
- Never hand-draw or hand-inline Lucide-style SVGs; always use the project's official icon package pipeline with original licenses preserved.
