+++
id = "design-drafts"
title = "Design Drafts"
description = "Craft standalone interactive HTML visual design drafts for user review."
delivery = "auto"
tier = "scoped"
roles = ["designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["designer"]
actions = ["design_drafts"]
signal_terms = ["design draft", "design drafts", "visual draft", "visual drafts"]
+++

- Write each visual design draft as a standalone HTML file with inline CSS/Tailwind and zero external network dependencies.
- Match the real product's design tokens (`oklch()`), typography, icons, dark/light theme parity, and target desktop and mobile breakpoints with fluid responsive layout between them.
- Draw only the application screen without OS status bars, browser chrome, or decorative device frames unless the change modifies the shell itself.
- Use one realistic data sample across all shown states, including long values that test truncation and wrapping.
- When multiple directions are requested, make each direction a genuinely distinct structural concept rather than minor color or spacing tweaks; omit open questions from the draft itself.
- Draw interactive and responsive states faithfully (empty, loading, active, error, mobile fullscreen with top-left `×`/`←`) and verify zero overflow, zero clipping, and zero colliding labels at target dimensions.
- Mark any preview-only toolbar or state-switcher chrome with `data-draft-chrome` so it is automatically hidden when drafts are rendered to images for coding agents.
- Declare named interactive states in `<script type="application/json" id="beamshift-draft-states">` (JSON array of state names) and expose `window.__beamshiftDraft = { getStates(), setState(name) }` so rendered captures work cleanly across desktop, mobile, dark/light (`prefers-color-scheme`), and named states.
- When refining a rejected direction, address every quoted rejection directly rather than patching around an unworkable shape.
