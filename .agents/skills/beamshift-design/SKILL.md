---
name: beamshift-design
description: Apply the Beamshift design language when designing UI screens, building visual drafts, editing CSS/Tailwind styles, or implementing views in crates/web.
---

# Beamshift Design Language

Machined smoked glass, tonal elevation, 1px specular rims, and calm liveness. All shared component primitives live in `@layer components` in `crates/web/style.css`.

## Tokens & Theming

- Define raw lightness ladders in `oklch()` (`--base-*`, `--sage-*`, `--honey-*`, `--coral-*`, `--iris-*`, `--violet-*`, `--glacier-*`) only on `:root`.
- Map every color used by components to a semantic token (`--canvas`, `--dock-top`, `--dock-fill`, `--dock-fill-solid`, `--dock-seg-well`, `--glass-sheet`, `--glass-sheet-solid`, `--scroll-fade-bg`, `--rim-specular`, `--card-bg`, `--row-bg-hover`, `--text`, `--text-strong`, `--text-muted`, `--text-faint`, `--info`, `--done`, `--warn`, `--danger-text`, `--review`, `--diff-add-*`, `--diff-del-*`, `--diff-hunk-*`, `--diff-conflict-*`). Components never reference raw colors or palette steps directly.
- Maintain full Dark/Light parity across all three theme blocks in `crates/web/style.css`:
  1. `:root` (dark default)
  2. `@media (prefers-color-scheme: light) { :root:not([data-theme="dark"]) { ... } }`
  3. `:root[data-theme="light"] { ... }`
- Expose semantic tokens in `@theme` (`--color-*`) whenever Tailwind utilities need them.
- Never use Tailwind `dark:` variants; all theme switching flows through semantic CSS custom properties.

## Surfaces, Lighting & Motion

- **Smoked-glass elevation hierarchy**:
  - Layer 0: `--canvas` / `--canvas-deep` backdrop.
  - Layer 1: smoked-glass containers (`.bs-glass-chassis`, `.bs-glass-bar`, `.bs-glass-sheet`) with top-edge specular highlight (`inset 0 1px 0 0`) and 1px inner border. `.bs-glass-chassis` binds `--scroll-fade-bg: var(--dock-fill-solid)` and `.bs-glass-sheet` binds `--scroll-fade-bg: var(--glass-sheet-solid)` so scroll-fade overlays match their container surface in Dark and Light themes.
  - Layer 2: recessed wells (`.bs-seg-well`, `.bs-gauge-pill`, `.bs-search-field`) using `--dock-seg-well`.
  - Layer 3: interactive items — elevated `.bs-rim-card`, flat-at-rest `.bs-rim-row`, or left-lit `.bs-rim-left`.
- **1px specular outline rim**: bind `on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)` on `.bs-rim-card`, `.bs-rim-row`, and `.bs-rim-left` to update `--mx` and `--my`. The `::before` layer masks illumination (blending `--card-tint` with `--rim-specular`) to a crisp 1px outer ring with zero face wash.
- **Resting catchlight**: `.bs-rim-card` shows an ultra-weak top-left `::after` catchlight only on active (`data-tone="running"` / `"info"`) and failed (`data-tone="failed"`) states. Completed (`done`), warning (`warn`), background (`bg`), and `neutral` cards remain neutral at rest. Pass `data-tone` values through `crate::styles::RimTone::as_data_tone()` rather than raw string literals.
- **Left-aligned rim shine**: use `.bs-rim-left` for notification cards, callouts, and quoted blocks on rounded containers.
- **Calm liveness**: pair `.bs-shimmer-live` (`4s` tonal sweep) with the flush `1.5px` `.bs-progress-rail` (determinate `--progress` / `.bs-progress-fill` or `.is-indeterminate` sweep).
- **Honest async states**: disable sibling action controls while an operation is in flight, show in-flight progress via shimmer and rail, and render errors inline with dismiss or retry actions.
- **Reduced motion**: honor `prefers-reduced-motion: reduce` everywhere — disable transitions, fall back `.bs-shimmer-live` to steady `--text-muted`, render `.bs-progress-rail.is-indeterminate` as a static translucent bar, and skip pointer tracking (`update_rim_pointer` enforces this automatically).

## Typography, Density & Responsive Layout

- **Fonts**:
  - `Figtree` (`font-display`) for section and sheet headings.
  - `Mona Sans` (`font-sans`) for body copy, card titles, controls, and inline metadata.
  - `IosevkaTerm Nerd Font Mono` (`font-mono`) with `tabular-nums` strictly for code, commands, file paths, diffs, git branch/ahead-behind indicators, timers, and numeric gauges.
- **High-efficiency density**: prefer 2-line compact cards (`.bs-compact-card`) and flat single-line rows (`.bs-rim-row`). Keep secondary metadata (model names, phase labels, elapsed time) inline in `--text-muted` / `--text-faint`.
- **Collapsed-first unified activity strip**: render at most one live activity chassis (`.bs-glass-chassis`) above the chat composer containing the `38px` (`max-sm:40px`) activity strip and at most one expanded tray above it (separated by `border-b border-divider`); `.bs-glass-bar` remains available for standalone horizontal bars.
- **Content-hugging dynamic bounds**: apply `.bs-tray-bounds` (`flex: 0 1 auto`, `min-height: 0`, desktop `max-height: max(160px, min(max(360px, calc((100dvh - 304px) * 0.5)), calc(100dvh - 400px)))`, mobile `@media (max-width: 767px)` `max-height: max(160px, min(50dvh, calc(100dvh - var(--mobile-top-bar-h) - 220px)))`) to expanded tray containers so short lists hug content with zero dead air, short wide viewports stay above a `160px` floor, and long lists scroll inside `.bs-scroll-inner` within a `.bs-scroll-well`.
- **Adaptive split sheets**: collapse split views to a narrow single column when no detail pane is selected.
- **Mobile ergonomics**: use horizontal-scroll pill rows (`.board-hscroll-row`) with edge masks, full-width detail navigation on small screens, safe-area offsets (`--mobile-top-bar-h`), `16px` mobile/coarse-pointer font size on `.bs-search-field input` to prevent iOS Safari focus zoom, `44px` (`min-h-11`) touch heights on `.bs-seg-btn` and `.bs-search-field` under `@media (max-width: 767px), (pointer: coarse)`, and touch-visible quiet destructive controls (`@media (hover: none), (pointer: coarse)`).

## Never List

- **Never put single-side accent borders (`border-l-2`, `border-left`) on rounded containers (`rounded-*`)**, where the stroke bends visibly around corner radii — use `.bs-rim-left` or `.bs-rim-card`.
- **Never use rotating spinners for ambient running or status indicators** — reserve `.css-spinner` strictly for explicit transient button or form loading states; use `.bs-shimmer-live`, `.bs-progress-rail`, or static dots for ongoing work.
- **Never add glowing or pulsing ambient halos**, bloom shadows, or tinted face washes.
- **Never wrap secondary metadata in boxed chips** (model names, phases, timestamps stay quiet inline text).
- **Never render loud resting danger buttons** in lists or trays — use `.bs-ghost-danger`.
- **Never nest bordered boxes inside bordered boxes** — separate hierarchy with tonal surfaces and flat-at-rest `.bs-rim-row` items.
- **Never hand-draw or hand-inline Lucide-style SVGs** — register official icons in `crates/web/lucide-icons.json` and render them through `crates/web/src/icons.rs`.
- **Never stack multiple expanded panels** above the chat composer.

## Class Reference (`crates/web/style.css` `@layer components`)

| Class | Modifiers / Attributes | Purpose |
| --- | --- | --- |
| `.bs-glass-chassis` | Sets `--scroll-fade-bg: var(--dock-fill-solid)` | Primary smoked-glass container for trays, unified activity strip/tray cards, panels, and top headers (`--dock-top` to `--dock-fill` gradient, 28px blur, top specular). |
| `.bs-glass-bar` | — | Compact `38px` standalone horizontal smoked-glass live strip for collapsed status segments. |
| `.bs-glass-sheet` | Sets `--scroll-fade-bg: var(--glass-sheet-solid)`; re-exported as `styles::GLASS_SHEET` / `styles::POP_SHEET` | Elevated translucent popover, drawer, and modal surface (`--glass-sheet`, `backdrop-blur-2xl`). |
| `.bs-rim-card` | `data-tone` via `RimTone` (`info\|running\|done\|warn\|failed\|bg\|neutral`), `data-type="bug\|feature\|todo\|chore\|research"`, `data-done="true"` | Elevated interactive card with pointer-tracked 1px specular rim (`--mx`/`--my`, `--rim-specular`) and whisper resting catchlight on `running`/`info`/`failed` only. |
| `.bs-rim-row` | Same `data-tone`, `data-type`, `data-done` | Flat, borderless-at-rest list row with `--row-bg-hover` and pointer-tracked 1px hover rim. |
| `.bs-rim-left` | `data-tone` via `RimTone` (`info\|done\|warn\|failed\|neutral`) | Rounded card with left-aligned 1px resting rim shine and pointer-tracked hover rim for notifications and callouts. |
| `.bs-shimmer-live` | — | Calm `4s` tonal sweep across running status copy; falls back to steady muted text under reduced motion. |
| `.bs-progress-rail` | `.is-indeterminate`, `.is-review`, `.is-strip`, `--progress`, child `.bs-progress-fill` | Flush `1.5px` hairline progress rail; supports determinate fill via `--progress` or `.bs-progress-fill` width, indeterminate sweep, `--review` tone, and tinted strip bottom rail. |
| `.bs-compact-card` | Composable with `.bs-rim-card` | Compact 2-line card padding and vertical flex spacing (`8px 10px`, `3px` gap). |
| `.bs-gauge-pill` | `.is-info`, `.is-warn`, `.is-danger`, `.is-done` | Monospace `tabular-nums` count badge (`18px` height) for live strip gauges and headers. |
| `.bs-seg-well` | — | Recessed container (`--dock-seg-well`) holding segmented tab or toggle buttons. |
| `.bs-seg-btn` | `[aria-pressed="true"]`, `[aria-selected="true"]`, `[aria-checked="true"]` | Compact `26px` segmented control button inside `.bs-seg-well`; expands to `44px` (`min-h-11`) on `@media (max-width: 767px), (pointer: coarse)`. |
| `.bs-search-field` | Contains `<input>` | Recessed `26px` inline filter input with focus ring on `:focus-within`; expands to `44px` (`min-h-11`) with `16px` `<input>` text on `@media (max-width: 767px), (pointer: coarse)`. |
| `.bs-ghost-danger` | `.is-confirming`, `:disabled` | Quiet muted destructive trigger that reveals coral tint on hover, focus, or confirmation; touch-visible (`min-h-[30px] px-2.5`) on `@media (hover: none), (pointer: coarse)`. |
| `.bs-scroll-well` | `data-scroll-fade="true\|false"`, children `.bs-scroll-inner`, `.bs-scroll-fade` | Non-scrolling `position: relative` wrapper; `.bs-scroll-inner` owns vertical scrolling (`overflow-y: auto; overscroll-behavior: contain`) and thin scrollbar, while `.bs-scroll-fade` renders the bottom dissolve using `--scroll-fade-bg` (synced via `crate::manager::scroll_fade::install_scroll_fade_observer` and `sync_scroll_fade_refs`). |
| `.bs-tray-bounds` | — | Content-hugging tray sizing (`flex: 0 1 auto`, `min-height: 0`), desktop `max-height: max(160px, min(max(360px, calc((100dvh - 304px) * 0.5)), calc(100dvh - 400px)))`, mobile (`<= 767px`) `max-height: max(160px, min(50dvh, calc(100dvh - var(--mobile-top-bar-h) - 220px)))`. |
