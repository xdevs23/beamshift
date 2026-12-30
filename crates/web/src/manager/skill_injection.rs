// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerInjectedContextItemDto, ManagerInjectedItemKind, ManagerSkillInjectionPhase,
};
use leptos::prelude::*;

use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{IconCheck, IconChevronRight, IconCopy, IconFileText, IconShield, IconSparkles};
use crate::manager::chain_summary::plural;
use crate::manager::tool_view::{
    ExpandKey, aria_expanded_str, is_expanded, rotating_chevron_class, spine_item_class,
    toggle_expand,
};
use crate::markdown::{MarkdownFileScope, render_markdown};

const HEADER_BTN_CLASS: &str = "group/injection w-full min-h-[34px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 py-1.5 flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors motion-reduce:transition-none text-left focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";

const COPY_BTN_CLASS: &str = "min-h-7 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 max-md:px-2.5 [@media(pointer:coarse)]:px-2.5 rounded-[7px] text-[11.5px] font-medium inline-flex items-center gap-1 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors motion-reduce:transition-none flex-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InjectionIconKind {
    Skills,
    ModelGuidance,
    Review,
}

#[must_use]
pub(crate) const fn item_kind_label(kind: ManagerInjectedItemKind) -> &'static str {
    match kind {
        ManagerInjectedItemKind::Skill => "Skill",
        ManagerInjectedItemKind::Environment => "Environment",
        ManagerInjectedItemKind::ModelGuidance => "Model guidance",
        ManagerInjectedItemKind::ReviewProtocol => "Review protocol",
        ManagerInjectedItemKind::ReviewLens => "Review lens",
        ManagerInjectedItemKind::Unknown => "Context",
    }
}

#[must_use]
pub(crate) const fn phase_label(phase: ManagerSkillInjectionPhase) -> Option<&'static str> {
    match phase {
        ManagerSkillInjectionPhase::SessionStart => Some("Session start"),
        ManagerSkillInjectionPhase::TurnAddendum => Some("Turn addendum"),
        ManagerSkillInjectionPhase::ModelGuidance => Some("Model guidance"),
        ManagerSkillInjectionPhase::SubagentStart => Some("Subagent start"),
        ManagerSkillInjectionPhase::Unknown => None,
    }
}

#[must_use]
pub(crate) fn item_display_title(item: &ManagerInjectedContextItemDto) -> &str {
    [item.title.trim(), item.id.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| item_kind_label(item.kind))
}

#[must_use]
pub(crate) fn select_icon_kind(
    phase: ManagerSkillInjectionPhase,
    items: &[ManagerInjectedContextItemDto],
) -> InjectionIconKind {
    if items.is_empty() {
        return match phase {
            ManagerSkillInjectionPhase::ModelGuidance => InjectionIconKind::ModelGuidance,
            _ => InjectionIconKind::Skills,
        };
    }
    if items
        .iter()
        .all(|item| item.kind == ManagerInjectedItemKind::ModelGuidance)
    {
        return InjectionIconKind::ModelGuidance;
    }
    if items.iter().all(|item| {
        matches!(
            item.kind,
            ManagerInjectedItemKind::ReviewProtocol | ManagerInjectedItemKind::ReviewLens
        )
    }) {
        return InjectionIconKind::Review;
    }
    InjectionIconKind::Skills
}

#[must_use]
pub(crate) fn format_injection_summary(
    phase: ManagerSkillInjectionPhase,
    items: &[ManagerInjectedContextItemDto],
) -> String {
    if items.is_empty() {
        return String::from(match phase {
            ManagerSkillInjectionPhase::SessionStart => "Injected session context",
            ManagerSkillInjectionPhase::TurnAddendum => "Injected turn context",
            ManagerSkillInjectionPhase::ModelGuidance => "Injected model guidance",
            ManagerSkillInjectionPhase::SubagentStart => "Injected subagent context",
            ManagerSkillInjectionPhase::Unknown => "Injected context",
        });
    }
    let (mut skills, mut envs, mut guidance, mut protocols, mut lenses, mut other) =
        (0, 0, 0, 0, 0, 0);
    for item in items {
        match item.kind {
            ManagerInjectedItemKind::Skill => skills += 1,
            ManagerInjectedItemKind::Environment => envs += 1,
            ManagerInjectedItemKind::ModelGuidance => guidance += 1,
            ManagerInjectedItemKind::ReviewProtocol => protocols += 1,
            ManagerInjectedItemKind::ReviewLens => lenses += 1,
            ManagerInjectedItemKind::Unknown => other += 1,
        }
    }
    let mut parts = Vec::new();
    match envs {
        0 => {}
        1 => parts.push(String::from("workspace environment")),
        n => parts.push(format!("{n} environment items")),
    }
    if skills > 0 {
        parts.push(plural(skills, "skill", "skills"));
    }
    match guidance {
        0 => {}
        1 => parts.push(String::from(if skills > 0 {
            "guidance"
        } else {
            "model guidance"
        })),
        n => parts.push(format!("{n} model guidance items")),
    }
    match protocols {
        0 => {}
        1 => parts.push(String::from("review protocol")),
        n => parts.push(format!("{n} review protocols")),
    }
    if lenses > 0 {
        parts.push(plural(lenses, "review lens", "review lenses"));
    }
    if other > 0 {
        parts.push(plural(other, "context item", "context items"));
    }
    let joined = match parts.as_slice() {
        [] => String::from("context"),
        [only] => only.clone(),
        [first, second] => format!("{first} & {second}"),
        [head @ .., last] => format!("{} & {last}", head.join(", ")),
    };
    format!("Injected {joined}")
}

#[must_use]
pub(crate) fn format_items_preview(items: &[ManagerInjectedContextItemDto]) -> Option<String> {
    let names: Vec<&str> = items
        .iter()
        .filter_map(|item| {
            [item.id.trim(), item.title.trim()]
                .into_iter()
                .find(|text| !text.is_empty())
        })
        .collect();
    (!names.is_empty()).then(|| names.join(" \u{00b7} "))
}

#[must_use]
pub(crate) fn should_show_phase_label(
    phase: ManagerSkillInjectionPhase,
    items: &[ManagerInjectedContextItemDto],
) -> Option<&'static str> {
    let label = phase_label(phase)?;
    let redundant_guidance = phase == ManagerSkillInjectionPhase::ModelGuidance
        && (items.is_empty()
            || items
                .iter()
                .all(|item| item.kind == ManagerInjectedItemKind::ModelGuidance));
    (!redundant_guidance).then_some(label)
}

#[must_use]
pub(crate) fn build_header_aria_label(
    summary: &str,
    phase_text: Option<&str>,
    preview: Option<&str>,
) -> String {
    match (phase_text, preview) {
        (Some(phase), Some(names)) => format!("{summary} ({phase}): {names}"),
        (Some(phase), None) => format!("{summary} ({phase})"),
        (None, Some(names)) => format!("{summary}: {names}"),
        (None, None) => summary.to_owned(),
    }
}

fn render_leading_icon(kind: InjectionIconKind) -> AnyView {
    match kind {
        InjectionIconKind::Skills => view! { <IconFileText class="!w-3.5 !h-3.5" /> }.into_any(),
        InjectionIconKind::ModelGuidance => {
            view! { <IconSparkles class="!w-3.5 !h-3.5" /> }.into_any()
        }
        InjectionIconKind::Review => view! { <IconShield class="!w-3.5 !h-3.5" /> }.into_any(),
    }
}

#[component]
pub(super) fn SkillInjectionSpineRow(
    block_id: i64,
    phase: ManagerSkillInjectionPhase,
    items: Vec<ManagerInjectedContextItemDto>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let expand_key = StoredValue::new(ExpandKey::SkillInjection(block_id));
    let icon_kind = select_icon_kind(phase, &items);
    let summary = format_injection_summary(phase, &items);
    let preview = format_items_preview(&items);
    let phase_text = should_show_phase_label(phase, &items);
    let aria_label = build_header_aria_label(&summary, phase_text, preview.as_deref());
    let title_attr = aria_label.clone();
    let stored_items = StoredValue::new(items);
    let is_row_expanded = Memo::new(move |_| expand_key.with_value(|k| is_expanded(expanded, k)));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                aria-hidden="true"
            >
                {render_leading_icon(icon_kind)}
            </span>
            <div class="min-w-0 flex flex-col">
                <div class="rounded-[10px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden min-w-0">
                    <button
                        type="button"
                        aria-expanded=move || aria_expanded_str(is_row_expanded.get())
                        aria-label=aria_label
                        title=title_attr
                        class=HEADER_BTN_CLASS
                        on:click=move |_| expand_key.with_value(|k| toggle_expand(expanded, k))
                    >
                        <span class="text-[13px] font-medium tabular-nums text-text-muted group-hover/injection:text-text-strong min-w-0 truncate max-sm:flex-1 transition-colors motion-reduce:transition-none">
                            {summary}
                        </span>
                        {preview.map(|text| view! {
                            <span class="text-[12px] text-text-muted truncate min-w-0 flex-1 max-sm:hidden">
                                {text}
                            </span>
                        })}
                        <span class="ml-auto inline-flex items-center gap-2 flex-none">
                            {phase_text.map(|label| view! {
                                <span class="text-[11.5px] text-text-muted whitespace-nowrap max-sm:hidden">
                                    {label}
                                </span>
                            })}
                            <span class=move || rotating_chevron_class(is_row_expanded.get())>
                                <IconChevronRight class="!w-3 !h-3" />
                            </span>
                        </span>
                    </button>
                    <Show when=move || is_row_expanded.get()>
                        <div class="border-t border-border divide-y divide-border/60 min-w-0">
                            {move || {
                                let list = stored_items.get_value();
                                if list.is_empty() {
                                    view! {
                                        <div class="px-3 py-2.5 text-[12px] text-text-muted">
                                            "No injected items recorded."
                                        </div>
                                    }
                                    .into_any()
                                } else {
                                    list.into_iter()
                                        .map(|item| view! { <InjectedContextItemView item=item /> })
                                        .collect_view()
                                        .into_any()
                                }
                            }}
                        </div>
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn InjectedContextItemView(item: ManagerInjectedContextItemDto) -> impl IntoView {
    let copied = RwSignal::new(false);
    let display_title = item_display_title(&item).to_owned();
    let title_attr = display_title.clone();
    let kind_text = item_kind_label(item.kind);
    let copy_aria = format!("Copy {display_title}");
    let copy_content = StoredValue::new(item.content.clone());
    let has_content = !item.content.trim().is_empty();

    view! {
        <section class="px-3 py-2.5 flex flex-col gap-2 min-w-0">
            <div class="flex items-center justify-between gap-2 min-w-0">
                <div class="flex items-baseline gap-2 min-w-0">
                    <span
                        class="text-[12.5px] font-semibold text-text-strong truncate min-w-0"
                        title=title_attr
                    >
                        {display_title}
                    </span>
                    <span class="text-[11.5px] text-text-muted whitespace-nowrap flex-none">
                        {kind_text}
                    </span>
                </div>
                <button
                    type="button"
                    aria-label=copy_aria
                    class=COPY_BTN_CLASS
                    on:click=move |_| trigger_copy_with_feedback(copied, copy_content.get_value())
                >
                    <Show
                        when=move || copied.get()
                        fallback=|| view! {
                            <IconCopy class="!w-3 !h-3 flex-none" />
                            <span>"Copy"</span>
                        }
                    >
                        <IconCheck class="!w-3 !h-3 text-done flex-none" />
                        <span class="text-done">"Copied"</span>
                    </Show>
                </button>
            </div>
            <div class="bg-well rounded-[7px] shadow-[inset_0_0_0_1px_var(--border)] px-3 py-2.5 max-w-full overflow-x-auto min-w-0">
                {if has_content {
                    render_markdown(
                        &item.content,
                        MarkdownFileScope::none(),
                        "text-[12.5px] leading-[1.6] text-text gap-2 [&_p]:leading-[1.6] max-w-full",
                    )
                    .into_any()
                } else {
                    view! {
                        <span class="text-[12px] text-text-muted">"Empty content."</span>
                    }
                    .into_any()
                }}
            </div>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        ManagerInjectedContextItemDto, ManagerInjectedItemKind as K,
        ManagerSkillInjectionPhase as P,
    };

    use super::{
        InjectionIconKind as Icon, build_header_aria_label, format_injection_summary,
        format_items_preview, item_display_title, select_icon_kind, should_show_phase_label,
    };

    fn item(id: &str, title: &str, kind: K) -> ManagerInjectedContextItemDto {
        ManagerInjectedContextItemDto {
            id: id.to_owned(),
            title: title.to_owned(),
            kind,
            content: String::from("# Heading\n\nBody text."),
        }
    }

    fn summary_for(phase: P, kinds: &[K]) -> String {
        let items: Vec<_> = kinds
            .iter()
            .enumerate()
            .map(|(i, &k)| item(&format!("id-{i}"), &format!("Title {i}"), k))
            .collect();
        format_injection_summary(phase, &items)
    }

    #[test]
    fn formats_empty_single_plural_and_mixed_summaries() {
        for (phase, expected) in [
            (P::SessionStart, "Injected session context"),
            (P::TurnAddendum, "Injected turn context"),
            (P::ModelGuidance, "Injected model guidance"),
            (P::SubagentStart, "Injected subagent context"),
            (P::Unknown, "Injected context"),
        ] {
            assert_eq!(format_injection_summary(phase, &[]), expected);
        }
        assert_eq!(format_items_preview(&[]), None);

        assert_eq!(
            summary_for(P::TurnAddendum, &[K::Environment]),
            "Injected workspace environment"
        );
        assert_eq!(
            summary_for(P::SessionStart, &[K::Environment, K::Skill, K::Skill]),
            "Injected workspace environment & 2 skills"
        );
        let (skill, guidance, protocol, lens, unknown) = (
            K::Skill,
            K::ModelGuidance,
            K::ReviewProtocol,
            K::ReviewLens,
            K::Unknown,
        );
        let cases: &[(P, &[K], &str)] = &[
            (P::SessionStart, &[skill], "Injected 1 skill"),
            (P::SessionStart, &[skill; 4], "Injected 4 skills"),
            (P::ModelGuidance, &[guidance], "Injected model guidance"),
            (
                P::ModelGuidance,
                &[guidance; 2],
                "Injected 2 model guidance items",
            ),
            (P::SubagentStart, &[protocol], "Injected review protocol"),
            (
                P::SubagentStart,
                &[protocol; 2],
                "Injected 2 review protocols",
            ),
            (P::SubagentStart, &[lens], "Injected 1 review lens"),
            (P::SubagentStart, &[lens; 2], "Injected 2 review lenses"),
            (P::Unknown, &[unknown], "Injected 1 context item"),
            (P::Unknown, &[unknown; 2], "Injected 2 context items"),
            (
                P::SessionStart,
                &[skill, skill, skill, guidance],
                "Injected 3 skills & guidance",
            ),
            (
                P::SubagentStart,
                &[protocol, lens, lens],
                "Injected review protocol & 2 review lenses",
            ),
            (
                P::TurnAddendum,
                &[skill, protocol, lens],
                "Injected 1 skill, review protocol & 1 review lens",
            ),
            (
                P::TurnAddendum,
                &[guidance, unknown],
                "Injected model guidance & 1 context item",
            ),
        ];
        for &(phase, kinds, expected) in cases {
            assert_eq!(summary_for(phase, kinds), expected);
        }
    }

    #[test]
    fn formats_preview_titles_icons_phase_visibility_and_aria() {
        let items = [
            item("hygiene", "Hygiene", K::Skill),
            item("", "Writing Rust", K::Skill),
            item("   ", "   ", K::Unknown),
            item("storing-data", "", K::Skill),
        ];
        assert_eq!(
            format_items_preview(&items),
            Some(String::from(
                "hygiene \u{00b7} Writing Rust \u{00b7} storing-data"
            ))
        );
        assert_eq!(item_display_title(&items[0]), "Hygiene");
        assert_eq!(item_display_title(&items[2]), "Context");
        assert_eq!(item_display_title(&items[3]), "storing-data");

        let guidance = [item("gemini-neon", "gemini-neon", K::ModelGuidance)];
        assert_eq!(
            select_icon_kind(P::ModelGuidance, &guidance),
            Icon::ModelGuidance
        );
        assert_eq!(select_icon_kind(P::ModelGuidance, &[]), Icon::ModelGuidance);
        assert_eq!(should_show_phase_label(P::ModelGuidance, &guidance), None);
        assert_eq!(
            should_show_phase_label(P::TurnAddendum, &guidance),
            Some("Turn addendum")
        );

        let review = [
            item("review-protocol", "Review Protocol", K::ReviewProtocol),
            item("lens", "Lens", K::ReviewLens),
        ];
        assert_eq!(select_icon_kind(P::SubagentStart, &review), Icon::Review);
        assert_eq!(select_icon_kind(P::SessionStart, &items), Icon::Skills);

        assert_eq!(
            build_header_aria_label(
                "Injected 2 skills",
                Some("Turn addendum"),
                Some("a \u{00b7} b")
            ),
            "Injected 2 skills (Turn addendum): a \u{00b7} b"
        );
        assert_eq!(
            build_header_aria_label("Injected model guidance", None, Some("gemini-neon")),
            "Injected model guidance: gemini-neon"
        );
        assert_eq!(
            build_header_aria_label("Injected context", None, None),
            "Injected context"
        );
    }
}
