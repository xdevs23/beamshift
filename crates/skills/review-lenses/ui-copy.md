+++
id = "ui-copy"
title = "UI, UX & Copywriting"
description = "Design token discipline, Tailwind vs raw CSS, dark/light theme parity, mobile ergonomics, auto-save UX, and direct user-facing copy."
always = false
require_touched_surface = true
include_language_skills = false
include_board_context = false
include_agents_md = false
extensions = [".css", ".scss", ".html", ".tsx", ".jsx", ".vue", ".svelte", ".ftl", ".po"]
path_patterns = ["crates/web/", "tools/visual-harness/", "frontend/", "ui/", "components/", "screens/", "styles/", "locales/", "i18n/", "landing/", "marketing/", "messages*.json"]
signal_terms = ["user-facing copy", "microcopy", "copywriting", "i18n", "translation", "translations", "landing page", "marketing", "tailwind", "stylesheet", "design draft"]
+++

Audit visual design, styling architecture, interaction ergonomics, and user-facing copy on touched UI, frontend, and localization surfaces.

## Styling, tokens & theme parity
- Verify styling uses Tailwind; flag raw CSS used outside semantic `oklch()` design tokens, `@theme` mappings, shared component primitives, and `@keyframes`.
- Flag Tailwind `dark:` variants in markup; dark and light themes must be driven exclusively through semantic CSS custom properties with full parity and WCAG AA contrast (4.5:1 normal text, 3:1 large text) in both themes.
- Flag per-page theme toggles outside Settings, third-party CDN stylesheets/scripts/fonts/icons, or hand-inlined Lucide-style SVGs bypassing the project icon pipeline.
- Flag pill-styled standard action buttons, noisy boxed chips around quiet secondary metadata, eyebrows above headings, single-side accent borders (`border-l-2`) on rounded containers, missing `tabular-nums` on counters/metrics, missing `prefers-reduced-motion` handling, or layout overflow/overlap/clipping across desktop and mobile widths.

## UX, state & mobile ergonomics
- Verify UI displays backend truth rather than recomputing backend decisions, shares one form between create and edit, and stores open overlay/tab state in the URL.
- Flag Save buttons on edit forms; edited fields must auto-save on blur/pause with inline field-level save progress and inline error recovery without locking unrelated controls.
- Verify mobile detail/form overlays open fullscreen with a top-left `×` or `←` control wired to browser/device Back, touch targets meet at least 44 px on coarse pointers, popovers close on trigger re-click and Escape, and every interactive control has keyboard access and an accessible name.

## Self-evident UI & user-facing copywriting
- Flag explanatory UI prose telling users how to use controls; fix unclear labels or structure instead.
- Verify action button labels complete "I want to ___" using consistent plain domain verbs and objects, and verify state/error messages state observable outcome with an actionable next step.
- Flag hype, filler words, em dashes, semicolons, "not just X, it is Y" phrasing, anthropomorphic verbs on objects, literal translations in locale files, broken interpolation/plural escaping, or hardcoded uppercase text that should be styled via CSS.
