+++
id = "web-design"
title = "Web Design"
description = "Concept-driven web layouts, navigation, visual scenes, and smooth 3D/AudioContext media."
delivery = "auto"
tier = "scoped"
roles = ["designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["designer"]
actions = ["design_ui"]
touched_path_patterns = ["*.css", "*.scss", "*.html", "*.tsx", "*.jsx", "*.vue", "*.svelte", "crates/web/", "frontend/", "ui/", "components/", "screens/", "styles/"]
signal_terms = ["ui", "screen", "screens", "layout", "css", "tailwind", "styling", "dialog", "modal", "mobile", "responsive", "theme", "frontend"]
+++

- Derive layout, headers, navigation, and section rhythm directly from the page's subject rather than dropping in a generic hero + stacked-cards template.
- Keep navigation immediately recognizable with clear labels; place primary actions where the content flow naturally leads.
- Carry one cohesive visual idea, palette, and font pairing across the page; vary section composition with clear surface or lightness shifts rather than repetitive boxed cards.
- Give each viewport height one clear focus with generous breathing room; keep opening screens uncluttered and place detailed tables, forms, and FAQs lower down.
- Close public web pages with required legal footer links (imprint, privacy policy, contact) appropriate to the site's jurisdiction.

## Interactive media, 3D, and audio (when used)
- Model 3D objects completely from every visible angle with proper depth, proportions, antialiasing at device pixel ratio, and clean alpha edges.
- Keep rendering smooth on ordinary laptops and phones: render 3D only while visible, pause when static, and fall back to a static image on WebGL failure or context loss instead of an empty box.
- Reuse a single `AudioContext` and prebuilt audio buffers; fade out the oldest voice when overlapping sounds exceed sustainable polyphony.
