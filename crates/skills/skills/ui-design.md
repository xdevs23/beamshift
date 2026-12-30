+++
id = "ui-design"
title = "UI Design"
description = "oklch() semantic token system, deliberate anti-generic design choices, readable line length, typography, contrast, and layout polish."
delivery = "auto"
tier = "scoped"
roles = ["designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["designer"]
actions = ["design_ui"]
touched_path_patterns = ["*.css", "*.scss", "*.html", "*.tsx", "*.jsx", "*.vue", "*.svelte", "crates/web/", "frontend/", "ui/", "components/", "screens/", "styles/"]
signal_terms = ["ui", "screen", "screens", "layout", "css", "tailwind", "styling", "dialog", "modal", "mobile", "responsive", "theme", "frontend"]
+++

## Anti-default pre-code check
- Make deliberate choices along every visual axis (surface hierarchy, typography, density, contrast, motion) before writing UI code; never settle for generic template defaults, purple-gradient bloat, or flat undifferentiated boxes.
- Match visual weight to daily usage: high-frequency engineering tools need calm, neutral, fast-scanning surfaces with sharp hierarchy and zero decorative noise.
- Make it clear within two seconds what the screen is and what the user can do on it. Finish every secondary panel, list, empty state, and control to the same standard as the focal area.

## Color and typography (`oklch()` token system)
- Define every color in `oklch()` using private lightness ladders mapped to surface-named semantic CSS tokens; components consume semantic tokens only, never raw palette values.
- Maintain full dark and light theme parity via root semantic token overrides only.
- Ensure WCAG AA contrast in both themes: at least 4.5:1 for normal text and 3:1 for large text (18 pt / 24 px regular, or 14 pt bold and above).
- Give each text role a distinct size, weight, and color; keep reading prose around ~80 characters per line for comfortable scanning.
- Use tabular digits (`tabular-nums`) for counters, timers, metrics, and columns. Reserve monospace for code, commands, paths, diffs, and precision numeric readouts.
- Never style standard action buttons as full pills, never wrap quiet secondary metadata in noisy boxed chips, and never use eyebrows above headings.

## Layout, surfaces, and motion
- Fill the viewport cleanly across the target project's phone and desktop breakpoints and every width in between, with zero overlap, zero horizontal overflow, zero double borders/frames, and zero edge clipping.
- Keep gaps between groups wider than gaps inside a group; align repeated controls to shared edges and baselines.
- Display each fact once per screen; omit redundant legends and self-evident captions.
- Keep shadows, rims, and glows contained inside their emitting surface; never put single-side accent borders (`border-l-2`) on rounded containers.
- Respect `prefers-reduced-motion: reduce`: use calm liveness indicators rather than ambient spinning loaders, let state animations settle cleanly, and never replay entrance animations on already-visible items.
- Build custom pickers matching the design system instead of unstyled native browser `<select>` elements when choice presentation matters.

## Micro-grammar on screens
- Keep labels short, literal, and consistent: drop unnecessary articles ("a"/"the") in headings and buttons, avoid stacked jargon, and never add prose explaining what adjacent controls already show.
