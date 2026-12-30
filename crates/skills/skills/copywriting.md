+++
id = "copywriting"
title = "User-Facing Copywriting"
description = "Product screens, marketing pages, and native locale copy — strictly for user-facing text, never developer prose."
delivery = "auto"
tier = "scoped"
roles = ["copywriter", "designer", "coding", "implementer", "quick_mechanical"]
default_for_roles = ["copywriter"]
actions = ["copywriting"]
touched_path_patterns = ["locales/", "i18n/", "*.ftl", "*.po", "messages*.json", "landing/", "marketing/"]
signal_terms = ["user-facing copy", "microcopy", "marketing", "landing page", "i18n", "translation", "translations"]
+++

Use this skill strictly for user-facing product screens, marketing pages, and localized UI strings (not internal developer notes or code comments).

## Core craft
- Write directly for the person using the product in second person, present tense.
- Prefer concrete nouns, active verbs, and real numbers over adjectives, hype, or hedging filler.
- Make every button label complete "I want to ___" using plain domain verbs and objects.
- Cut every word you can remove without losing the fact. Never add explanatory copy telling users how to use self-evident controls.
- State observable outcome before mechanism; put actionable next steps in every state or error message.
- Use commas, colons, or two short sentences instead of em dashes, semicolons, or "not just X, it is Y" phrasing.
- Give objects literal verbs (`is`, `has`, `contains`, `shows`, `sends`, `returns`, `fails`), never anthropomorphic verbs.
- Keep one consistent name for every product concept across all screens.
- Avoid generic filler words (`utilize`, `leverage`, `facilitate`, `numerous`, `in the event that`, `rather than`) when plain words fit.

## Marketing, voice, and variants
- Give each marketing page one clear action and a headline stating the concrete outcome for the reader (if swapping in a competitor's name still fits, rewrite it).
- Place verifiable proof beside every claim and trace every factual claim to a real source; drop unsupported claims.
- Match the project's voice and natural sentence-length rhythm for the target locale while respecting slot length limits.
- When asked for variants of key strings (headline, hero, primary CTA), deliver structurally distinct sentence shapes rather than synonym swaps.

## Locales
- Write every locale natively from the slot intent — never translate literally from a pivot language.
- Never rewrite or translate invariant data (product names, proper nouns, identifiers, numerals).
- Escape string-library interpolation and plural syntax properly, and store strings in normal case (applying uppercase via CSS so locale casing rules never break).
