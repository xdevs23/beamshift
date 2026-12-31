// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{ManagerSystemNoticeCategory, first_non_empty_line};
use leptos::prelude::*;

use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{
    IconBell, IconCheck, IconChevronRight, IconCopy, IconCpu, IconHardDrive, IconMemoryStick,
    IconShieldAlert, IconTrash,
};
use crate::manager::tool_view::{
    ExpandKey, aria_expanded_str, is_expanded, rotating_chevron_class, spine_item_class,
    toggle_expand,
};

const HEADER_BTN_CLASS: &str = "group/notice w-full min-h-[34px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 py-1.5 flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors motion-reduce:transition-none text-left focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";

const COPY_BTN_CLASS: &str = "min-h-7 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 max-md:px-2.5 [@media(pointer:coarse)]:px-2.5 rounded-[7px] text-[11.5px] font-medium inline-flex items-center gap-1 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors motion-reduce:transition-none flex-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1";

#[must_use]
pub(crate) const fn category_label(category: ManagerSystemNoticeCategory) -> &'static str {
    match category {
        ManagerSystemNoticeCategory::VmCpu => "VM CPU notice",
        ManagerSystemNoticeCategory::VmMemory => "VM memory notice",
        ManagerSystemNoticeCategory::VmStorage => "VM storage notice",
        ManagerSystemNoticeCategory::VmRescue => "VM rescue notice",
        ManagerSystemNoticeCategory::VmCleanup => "VM cleanup notice",
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => {
            "System notice"
        }
    }
}

#[must_use]
pub(crate) const fn spine_dot_class(category: ManagerSystemNoticeCategory) -> &'static str {
    match category {
        ManagerSystemNoticeCategory::VmRescue => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
        }
        ManagerSystemNoticeCategory::VmCpu
        | ManagerSystemNoticeCategory::VmMemory
        | ManagerSystemNoticeCategory::VmStorage => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] flex-none"
        }
        ManagerSystemNoticeCategory::VmCleanup => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] flex-none"
        }
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
        }
    }
}

#[must_use]
pub(crate) const fn card_ring_class(category: ManagerSystemNoticeCategory) -> &'static str {
    match category {
        ManagerSystemNoticeCategory::VmRescue => {
            "rounded-[10px] bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] overflow-hidden min-w-0"
        }
        ManagerSystemNoticeCategory::VmCpu
        | ManagerSystemNoticeCategory::VmMemory
        | ManagerSystemNoticeCategory::VmStorage => {
            "rounded-[10px] bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)] overflow-hidden min-w-0"
        }
        ManagerSystemNoticeCategory::VmCleanup => {
            "rounded-[10px] bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)] overflow-hidden min-w-0"
        }
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => {
            "rounded-[10px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden min-w-0"
        }
    }
}

#[must_use]
pub(crate) const fn label_text_class(_category: ManagerSystemNoticeCategory) -> &'static str {
    "text-[13px] font-medium text-text-strong flex-none whitespace-nowrap"
}

#[must_use]
pub(crate) const fn secondary_header_text_class(
    category: ManagerSystemNoticeCategory,
) -> &'static str {
    match category {
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => {
            "text-text-muted"
        }
        ManagerSystemNoticeCategory::VmCpu
        | ManagerSystemNoticeCategory::VmMemory
        | ManagerSystemNoticeCategory::VmStorage
        | ManagerSystemNoticeCategory::VmRescue
        | ManagerSystemNoticeCategory::VmCleanup => "text-text",
    }
}

fn line_matches_category(line: &str, category: ManagerSystemNoticeCategory) -> bool {
    let starts_with_disk =
        line.starts_with("The disk of this VM ") || line.starts_with("The host disk with ");
    match category {
        ManagerSystemNoticeCategory::VmRescue => {
            line.starts_with("The host was about to run out of memory, so this VM stopped ")
        }
        ManagerSystemNoticeCategory::VmMemory => {
            line.starts_with("Host memory is ")
                || line.starts_with("The host has been under memory pressure for ")
                || line.starts_with(
                    "The VM dropped its caches, but the host could take back no memory",
                )
                || (line.starts_with("The host took back ")
                    && line.contains("of memory this VM was not using"))
        }
        ManagerSystemNoticeCategory::VmStorage => {
            (starts_with_disk && line.contains(" is almost full: ") && line.contains(" GiB left."))
                || line.starts_with("Files kept in memory on tmpfs and ramfs in this VM take ")
        }
        ManagerSystemNoticeCategory::VmCleanup => {
            (starts_with_disk && line.contains("so this VM ran a garbage collection"))
                || (line.starts_with("Files kept in memory on tmpfs and ramfs in this VM took ")
                    && line.contains("so this VM deleted its largest files"))
        }
        ManagerSystemNoticeCategory::VmCpu => {
            line.starts_with("Over the last ")
                && line.contains("processes in this VM have kept ")
                && line.contains(" cores busy.")
        }
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => false,
    }
}

#[must_use]
pub(crate) fn format_notice_preview(
    category: ManagerSystemNoticeCategory,
    content: &str,
) -> Option<String> {
    let matched_line = content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && line_matches_category(line, category));
    let raw = matched_line.or_else(|| first_non_empty_line(content))?;
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

#[must_use]
pub(crate) fn normalize_source_label(source: String) -> Option<String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed {
        "claude-plugin" => Some(String::from("Claude plugin")),
        "claude-hook" => Some(String::from("Claude hook")),
        "pi-extension" => Some(String::from("Pi extension")),
        "agy-hook" => Some(String::from("agy hook")),
        "vm-host-reports" => Some(String::from("VM host reports")),
        _ if trimmed.len() == source.len() => Some(source),
        _ => Some(trimmed.to_owned()),
    }
}

#[must_use]
pub(crate) fn build_notice_aria_label(
    label: &str,
    source: Option<&str>,
    preview: Option<&str>,
) -> String {
    match (source, preview) {
        (Some(src), Some(line)) => format!("{label} ({src}): {line}"),
        (Some(src), None) => format!("{label} ({src})"),
        (None, Some(line)) => format!("{label}: {line}"),
        (None, None) => label.to_owned(),
    }
}

fn render_leading_icon(category: ManagerSystemNoticeCategory) -> AnyView {
    match category {
        ManagerSystemNoticeCategory::VmCpu => {
            view! { <IconCpu class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerSystemNoticeCategory::VmMemory => {
            view! { <IconMemoryStick class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerSystemNoticeCategory::VmStorage => {
            view! { <IconHardDrive class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerSystemNoticeCategory::VmRescue => {
            view! { <IconShieldAlert class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerSystemNoticeCategory::VmCleanup => {
            view! { <IconTrash class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerSystemNoticeCategory::System | ManagerSystemNoticeCategory::Unknown => {
            view! { <IconBell class="!w-3.5 !h-3.5" /> }.into_any()
        }
    }
}

#[component]
pub(super) fn SystemNoticeSpineRow(
    block_id: i64,
    category: ManagerSystemNoticeCategory,
    source: String,
    content: String,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let expand_key = StoredValue::new(ExpandKey::SystemNotice(block_id));
    let copied = RwSignal::new(false);
    let label = category_label(category);
    let secondary_tone = secondary_header_text_class(category);
    let preview_class =
        format!("text-[12px] {secondary_tone} truncate min-w-0 flex-1 max-sm:hidden");
    let source_class = format!("text-[11.5px] {secondary_tone} whitespace-nowrap max-sm:hidden");
    let preview = format_notice_preview(category, &content);
    let source_label = normalize_source_label(source);
    let aria_label = build_notice_aria_label(label, source_label.as_deref(), preview.as_deref());
    let title_attr = aria_label.clone();
    let copy_label = StoredValue::new(label);
    let body_text = StoredValue::new(content);
    let expanded_source = StoredValue::new(source_label.clone());
    let is_row_expanded = Memo::new(move |_| expand_key.with_value(|k| is_expanded(expanded, k)));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span class=spine_dot_class(category) aria-hidden="true">
                {render_leading_icon(category)}
            </span>
            <div class="min-w-0 flex flex-col">
                <div class=card_ring_class(category)>
                    <button
                        type="button"
                        aria-expanded=move || aria_expanded_str(is_row_expanded.get())
                        aria-label=aria_label
                        title=title_attr
                        class=HEADER_BTN_CLASS
                        on:click=move |_| expand_key.with_value(|k| toggle_expand(expanded, k))
                    >
                        <span class=label_text_class(category)>
                            {label}
                        </span>
                        {preview.map(|text| view! {
                            <span class=preview_class>
                                {text}
                            </span>
                        })}
                        <span class="ml-auto inline-flex items-center gap-2 flex-none">
                            {source_label.map(|src| view! {
                                <span class=source_class>
                                    {src}
                                </span>
                            })}
                            <span class=move || rotating_chevron_class(is_row_expanded.get())>
                                <IconChevronRight class="!w-3 !h-3" />
                            </span>
                        </span>
                    </button>
                    <Show when=move || is_row_expanded.get()>
                        <div class="border-t border-border px-3 py-2.5 flex flex-col gap-2 min-w-0 bg-surface/85">
                            <div class="flex items-center justify-between gap-2 min-w-0">
                                <span class="text-[11.5px] text-text-muted truncate min-w-0">
                                    {move || {
                                        expanded_source
                                            .get_value()
                                            .unwrap_or_else(|| String::from("System notification"))
                                    }}
                                </span>
                                <button
                                    type="button"
                                    aria-label=move || {
                                        let name = copy_label.get_value();
                                        if copied.get() {
                                            format!("Copied {name}")
                                        } else {
                                            format!("Copy {name}")
                                        }
                                    }
                                    class=COPY_BTN_CLASS
                                    on:click=move |_| {
                                        trigger_copy_with_feedback(copied, body_text.get_value());
                                    }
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
                                <span class="sr-only" role="status" aria-live="polite">
                                    {move || if copied.get() { "Copied notice to clipboard" } else { "" }}
                                </span>
                            </div>
                            <pre class="m-0 bg-well rounded-[7px] shadow-[inset_0_0_0_1px_var(--border)] px-3 py-2.5 font-mono text-[12px] leading-[1.6] tabular-nums text-text whitespace-pre-wrap [overflow-wrap:anywhere] max-w-full overflow-x-auto">
                                {move || body_text.get_value()}
                            </pre>
                        </div>
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerSystemNoticeCategory as Cat;

    use super::{
        build_notice_aria_label, card_ring_class, category_label, format_notice_preview,
        label_text_class, normalize_source_label, secondary_header_text_class, spine_dot_class,
    };

    #[test]
    fn maps_categories_to_labels_and_semantic_classes() {
        let expected = [
            (Cat::VmCpu, "VM CPU notice"),
            (Cat::VmMemory, "VM memory notice"),
            (Cat::VmStorage, "VM storage notice"),
            (Cat::VmRescue, "VM rescue notice"),
            (Cat::VmCleanup, "VM cleanup notice"),
            (Cat::System, "System notice"),
            (Cat::Unknown, "System notice"),
        ];
        for (cat, label) in expected {
            assert_eq!(category_label(cat), label);
            assert!(!spine_dot_class(cat).contains("dark:"));
            assert!(!card_ring_class(cat).contains("dark:"));
            assert!(!label_text_class(cat).contains("dark:"));
            assert!(label_text_class(cat).contains("text-text-strong"));
        }
        assert!(spine_dot_class(Cat::VmRescue).contains("bg-danger-bg"));
        assert!(spine_dot_class(Cat::VmMemory).contains("bg-warn-bg"));
        assert!(spine_dot_class(Cat::VmCleanup).contains("bg-info-bg"));
        assert!(spine_dot_class(Cat::System).contains("bg-well"));
        assert_eq!(secondary_header_text_class(Cat::VmMemory), "text-text");
        assert_eq!(secondary_header_text_class(Cat::VmRescue), "text-text");
        assert_eq!(secondary_header_text_class(Cat::System), "text-text-muted");
    }

    #[test]
    fn formats_preview_source_and_aria_label_cleanly() {
        assert_eq!(
            format_notice_preview(
                Cat::VmMemory,
                "\n\n  Host memory   is 91% used.\nSecond line"
            ),
            Some(String::from("Host memory is 91% used."))
        );
        let joined = concat!(
            "Over the last 5 minutes, processes in this VM have kept 12.0 cores busy.\n\n",
            "The host was about to run out of memory, so this VM stopped cargo (PID 10, 9.0 GiB resident)."
        );
        assert_eq!(
            format_notice_preview(Cat::VmRescue, joined),
            Some(String::from(
                "The host was about to run out of memory, so this VM stopped cargo (PID 10, 9.0 GiB resident)."
            ))
        );
        assert_eq!(format_notice_preview(Cat::System, "   \n\t  "), None);
        assert_eq!(
            normalize_source_label(String::from("  PreInvocation hook  ")),
            Some(String::from("PreInvocation hook"))
        );
        assert_eq!(
            normalize_source_label(String::from("claude-plugin")),
            Some(String::from("Claude plugin"))
        );
        assert_eq!(
            normalize_source_label(String::from("claude-hook")),
            Some(String::from("Claude hook"))
        );
        assert_eq!(
            normalize_source_label(String::from("pi-extension")),
            Some(String::from("Pi extension"))
        );
        assert_eq!(
            normalize_source_label(String::from("agy-hook")),
            Some(String::from("agy hook"))
        );
        assert_eq!(normalize_source_label(String::from("   ")), None);
        assert_eq!(
            build_notice_aria_label(
                "VM memory notice",
                Some("PreInvocation hook"),
                Some("Host memory is 91% used.")
            ),
            "VM memory notice (PreInvocation hook): Host memory is 91% used."
        );
        assert_eq!(
            build_notice_aria_label("VM CPU notice", None, Some("14.5 cores busy.")),
            "VM CPU notice: 14.5 cores busy."
        );
        assert_eq!(
            build_notice_aria_label("System notice", Some("agy"), None),
            "System notice (agy)"
        );
        assert_eq!(
            build_notice_aria_label("System notice", None, None),
            "System notice"
        );
    }
}
