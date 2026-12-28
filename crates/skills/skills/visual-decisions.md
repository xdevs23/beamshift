+++
id = "visual-decisions"
title = "Visual Decisions"
description = "On-demand standalone HTML visual drafts and diagrams for PM conversations when explicitly requested by the user."
delivery = "on_demand"
tier = "scoped"
roles = ["project_manager"]
+++

Load and use this skill only when the user explicitly asks the Project Manager for a visual draft, comparison, or decision diagram.

- Produce one standalone dark-mode HTML file with inline CSS and zero external network fetches, saved in the conversation workspace and attached as a visual design draft (`board_attach_draft`) when tied to a board task.
- Open with the change title and a concise subtitle stating the scope and states shown, followed by a plain-words summary of the concrete problem, proposed outcome, and explicit boundaries.
- Show before-and-after states side by side using one realistic sample across all sections (including edge-case long text).
- Keep visuals scannable across desktop and phone viewports (where UI is shown): prefer diagrams, field trees, state transitions, and faithful screen mockups over walls of prose.
- Never paste raw implementation code or full diffs into product drafts; highlight changed elements cleanly with a compact legend.
- Decide open details into one clear recommendation so the user can react directly to something concrete.
- When revising a draft after feedback, update cleanly to reflect every piece of user feedback; if the user rejects the overall direction, draw a fresh round directly from their verbatim words and prior rejections.
