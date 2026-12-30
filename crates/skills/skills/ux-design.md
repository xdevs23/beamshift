+++
id = "ux-design"
title = "UX Design"
description = "Auto-save on blur/pause with no Save buttons, mobile fullscreen back/close, consistent action naming, and zero explanatory UI copy."
delivery = "auto"
tier = "scoped"
roles = ["designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["designer"]
actions = ["design_ui"]
touched_path_patterns = ["*.css", "*.scss", "*.html", "*.tsx", "*.jsx", "*.vue", "*.svelte", "crates/web/", "frontend/", "ui/", "components/", "screens/", "styles/"]
signal_terms = ["ui", "screen", "screens", "layout", "css", "tailwind", "styling", "dialog", "modal", "mobile", "responsive", "theme", "frontend"]
+++

## Saving and state feedback
- Never add a Save button to edit forms: save edited fields automatically on blur and after a typing pause when appropriate.
- Show field-save progress directly beside the edited field without locking unrelated controls, and disable only controls that could resubmit the same in-flight mutation.
- Show errors inline on the exact failing UI region with a clear retry or recovery action.
- Show honest async states (loading, in-flight, empty, error) and leave the view unchanged when an optional feature does not apply.

## Layout, navigation, and mobile ergonomics
- Give the primary workspace the center and majority of viewport space; keep secondary tools in collapsible rails/drawers on desktop and fullscreen views opened on demand on mobile.
- On mobile, open detail/editor views fullscreen with a top-left `×` or `←` button wired to the browser/device Back action so back navigation returns cleanly to the parent view without history ping-pong.
- Ensure at least 44 px touch targets on mobile/coarse pointers, full keyboard navigation, and accessible names on every interactive control (never hover-only meaning).
- Close popovers and menus when clicking their trigger again or pressing Escape, and preserve native scroll, zoom, and trackpad behavior.

## Self-evident UI and consistent action naming
- Never write text explaining how to use the product. If an interaction feels unclear without explanatory copy, fix the label, grouping, or control instead.
- Name every action button with a plain domain verb + object (completing "I want to ___") and use identical action names consistently throughout a flow.
- Add section headings only when they communicate information not already obvious from context.
- Show sensitive data with a one-click visibility toggle and require explicit confirmation naming what will be destroyed before destructive actions.
