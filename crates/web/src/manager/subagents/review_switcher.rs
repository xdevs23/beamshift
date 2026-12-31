// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ManagerSubagentDto, ManagerSubagentStatus};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::icons::IconCheck;
use crate::manager::time_format::format_elapsed_ms;

use super::code_review_model::{
    CodeReviewGroupSummary, CodeReviewLensRowState, LensVisualState, step_sibling_lens_id,
};
use super::code_review_rows::lens_pill_class;

pub(super) const REVIEW_LENS_PANEL_ID: &str = "bs-review-lens-panel";
const TAB_BASE_CLASS: &str = "relative h-7 max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2.5 rounded-[7px] inline-flex items-center gap-1.5 text-[12px] font-[520] text-text-muted whitespace-nowrap flex-none cursor-pointer transition-colors hover:bg-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-0 aria-selected:bg-active aria-selected:text-text-strong aria-selected:shadow-[inset_0_0_0_1px_var(--border-strong),inset_0_1px_0_0_var(--specular)]";

pub(super) fn tab_element_id(subagent_id: i64) -> String {
    format!("bs-review-lens-tab-{subagent_id}")
}

fn reveal_lens_tab(tablist: &HtmlElement, subagent_id: i64) {
    let Some(tab) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.get_element_by_id(&tab_element_id(subagent_id)))
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
    else {
        return;
    };
    let left = tab.offset_left() - tablist.offset_left();
    let scroll_left = tablist.scroll_left();
    let client_width = tablist.client_width();
    if left - 32 < scroll_left {
        tablist.set_scroll_left((left - 32).max(0));
    } else if left + tab.offset_width() + 32 > scroll_left + client_width {
        tablist.set_scroll_left((left + tab.offset_width() + 32 - client_width).max(0));
    }
}

fn focus_lens_tab(subagent_id: i64) {
    if let Some(el) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.get_element_by_id(&tab_element_id(subagent_id)))
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
        && let Err(err) = el.focus()
    {
        web_sys::console::warn_2(&"review lens tab focus failed".into(), &err);
    }
}

fn tab_dot_class(state: LensVisualState) -> &'static str {
    match state {
        LensVisualState::Running => {
            "w-[7px] h-[7px] rounded-full bg-transparent shadow-[inset_0_0_0_1.75px_var(--info)] flex-none"
        }
        LensVisualState::Clean => "w-[7px] h-[7px] rounded-full bg-done flex-none",
        LensVisualState::Findings | LensVisualState::Failed => {
            "w-[7px] h-[7px] rounded-full bg-danger-text flex-none"
        }
        LensVisualState::Stopped | LensVisualState::Completed => {
            "w-[7px] h-[7px] rounded-full bg-text-faint flex-none"
        }
    }
}

fn event_target_blocks_arrow_nav(event: &KeyboardEvent) -> bool {
    let Some(target) = event.target() else {
        return false;
    };
    let Ok(element) = target.dyn_into::<Element>() else {
        return false;
    };
    if element
        .closest("input, textarea, select, [contenteditable='true'], pre, code")
        .ok()
        .flatten()
        .is_some()
    {
        return true;
    }
    false
}

struct SiblingKeyGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for SiblingKeyGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("keydown", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"review lens keydown removal failed".into(), &err);
        }
    }
}

fn attach_sibling_lens_keydown(
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    inspected_id: RwSignal<Option<i64>>,
) -> Option<SiblingKeyGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.alt_key() || event.ctrl_key() || event.meta_key() || event.shift_key() {
            return;
        }
        if event.default_prevented() || event_target_blocks_arrow_nav(&event) {
            return;
        }
        let key = event.key();
        if !matches!(key.as_str(), "ArrowLeft" | "ArrowRight" | "Home" | "End") {
            return;
        }
        let Some(current_id) = inspected_id.try_get_untracked().flatten() else {
            return;
        };
        let next_id = review_group
            .try_with_untracked(|maybe_group| {
                let group = maybe_group.as_ref()?;
                step_sibling_lens_id(&group.lenses, current_id, &key)
            })
            .flatten();
        if let Some(target_id) = next_id {
            event.prevent_default();
            inspected_id.set(Some(target_id));
            request_animation_frame(move || focus_lens_tab(target_id));
        }
    });
    match target.add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref()) {
        Ok(()) => Some(SiblingKeyGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"review lens keydown attach failed".into(), &err);
            None
        }
    }
}

#[component]
fn ReviewLensTabButton(
    lens_sub_id: i64,
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    inspected_id: RwSignal<Option<i64>>,
) -> impl IntoView {
    let lens_item = Memo::new(move |_| {
        review_group.with(|maybe_group| {
            maybe_group
                .as_ref()?
                .lenses
                .iter()
                .find(|item| item.subagent_id == Some(lens_sub_id))
                .cloned()
        })
    });
    let is_selected = Memo::new(move |_| inspected_id.get() == Some(lens_sub_id));
    view! {
        <button
            id=tab_element_id(lens_sub_id)
            type="button"
            role="tab"
            aria-controls=REVIEW_LENS_PANEL_ID
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            tabindex=move || if is_selected.get() { "0" } else { "-1" }
            class=TAB_BASE_CLASS
            on:click=move |_| inspected_id.set(Some(lens_sub_id))
        >
            <span
                class=move || {
                    lens_item.with(|item| {
                        item.as_ref().map_or(
                            "w-[7px] h-[7px] rounded-full bg-text-faint flex-none",
                            |row| tab_dot_class(row.visual_state),
                        )
                    })
                }
                aria-hidden="true"
            ></span>
            <span>
                {move || {
                    lens_item.with(|item| {
                        item.as_ref()
                            .map_or_else(String::new, |row| row.tab_name.clone())
                    })
                }}
            </span>
            <span class="sr-only">
                {move || {
                    lens_item.with(|item| {
                        item.as_ref().map_or_else(String::new, |row| {
                            format!(", {}", row.visual_state.sr_label())
                        })
                    })
                }}
            </span>
        </button>
    }
}

#[component]
pub(super) fn DrawerReviewLensSwitcher(
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    inspected_id: RwSignal<Option<i64>>,
) -> impl IntoView {
    let tablist_ref = NodeRef::<html::Div>::new();
    let key_guard = StoredValue::new_local(Option::<SiblingKeyGuard>::None);
    let has_siblings = Memo::new(move |_| {
        review_group.with(|maybe_group| {
            maybe_group.as_ref().is_some_and(|group| {
                group
                    .lenses
                    .iter()
                    .filter(|lens| lens.subagent_id.is_some())
                    .count()
                    >= 2
            })
        })
    });

    let sync_keys = Effect::new(move |_| {
        let active = has_siblings.get();
        if active && key_guard.with_value(Option::is_none) {
            key_guard.set_value(attach_sibling_lens_keydown(review_group, inspected_id));
        } else if !active && key_guard.with_value(Option::is_some) {
            key_guard.set_value(None);
        }
    });
    let reveal_selected = Effect::new(move |_| {
        let Some(selected_id) = inspected_id.get() else {
            return;
        };
        if !review_group.with(Option::is_some) {
            return;
        }
        request_animation_frame(move || {
            if let Some(tablist) = tablist_ref.try_get_untracked().flatten() {
                reveal_lens_tab(tablist.as_ref(), selected_id);
            }
        });
    });
    on_cleanup(move || {
        sync_keys.stop();
        reveal_selected.stop();
        key_guard.set_value(None);
    });

    let lens_ids = Memo::new(move |_| {
        review_group.with(|maybe_group| {
            maybe_group.as_ref().map_or_else(Vec::new, |group| {
                group
                    .lenses
                    .iter()
                    .filter_map(|lens| lens.subagent_id)
                    .collect::<Vec<_>>()
            })
        })
    });

    view! {
        <Show when=move || review_group.with(Option::is_some)>
            <div class="flex-none border-b border-border bg-well/55">
                <div
                    node_ref=tablist_ref
                    class="px-3 max-md:px-2 py-2 flex items-center gap-1 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
                    role="tablist"
                    aria-label="Review lenses"
                >
                    <For each=move || lens_ids.get() key=|id| *id let:lens_sub_id>
                        <ReviewLensTabButton
                            lens_sub_id=lens_sub_id
                            review_group=review_group
                            inspected_id=inspected_id
                        />
                    </For>
                </div>
            </div>
        </Show>
    }
}

fn active_lens_row(
    group: Option<&CodeReviewGroupSummary>,
    subagent_id: i64,
) -> Option<CodeReviewLensRowState> {
    group?
        .lenses
        .iter()
        .find(|lens| lens.subagent_id == Some(subagent_id))
        .cloned()
}

#[component]
pub(super) fn DrawerReviewVerdictBar(
    subagent: Memo<Option<ManagerSubagentDto>>,
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    now_ms: ReadSignal<i64>,
) -> impl IntoView {
    let active_row = Memo::new(move |_| {
        let sub = subagent.get()?;
        review_group
            .with(|maybe_group| active_lens_row(maybe_group.as_ref(), sub.id))
            .map(|row| (sub.id, row))
    });

    view! {
        {move || {
            active_row.get().map(|(subagent_id, row)| {
                let is_running = row.status == ManagerSubagentStatus::Running;
                let is_clean = row.visual_state == LensVisualState::Clean;
                let box_cls = if is_clean {
                    "rounded-[9px] bg-live-bg/60 shadow-[inset_0_0_0_1px_var(--live-ring)] px-3 py-2.5 flex flex-col gap-1.5 flex-none"
                } else {
                    "rounded-[9px] bg-well/65 shadow-[inset_0_0_0_1px_var(--border-strong)] px-3 py-2.5 flex flex-col gap-1.5 flex-none"
                };
                let pill_cls = lens_pill_class(row.visual_state);
                let pill_text = row.pill_label();
                let meta_prefix = format!("{} \u{00b7} #{subagent_id}", row.model_label);
                let created_at = row.created_at;
                let finished_at = row.finished_at;
                let summary_text = row.summary.clone();
                view! {
                    <div class=box_cls>
                        <div class="flex items-center justify-between gap-2 flex-wrap">
                            <span class=pill_cls>
                                {is_clean.then(|| view! { <IconCheck class="!w-2.5 !h-2.5 flex-none" /> })}
                                <span>{pill_text}</span>
                            </span>
                            <span class="text-[11.5px] text-text-muted tabular-nums">
                                {move || {
                                    let elapsed = format_elapsed_ms(created_at, finished_at, now_ms.get());
                                    format!("{meta_prefix} \u{00b7} {elapsed}")
                                }}
                            </span>
                        </div>
                        <div class=if is_running {
                            "bs-shimmer-live text-[13px] leading-[1.5] min-w-0 [overflow-wrap:anywhere]"
                        } else {
                            "text-[13px] leading-[1.5] text-text-strong min-w-0 [overflow-wrap:anywhere]"
                        }>
                            {summary_text}
                        </div>
                    </div>
                }
            })
        }}
    }
}
