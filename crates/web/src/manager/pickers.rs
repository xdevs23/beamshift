// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerCatalogResponse, ManagerHarnessDto, ManagerHarnessId, ManagerModelDto,
    ReasoningEffortLevel,
};
use leptos::html::{Div, Input};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::client_state::ManagerModelPrefs;
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::icons::{
    IconCheck, IconChevronRight, IconClose, IconLayers, IconLoaderCircle, IconLock, IconRefreshCw,
    IconSearch, IconStar,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailFilter {
    All,
    Starred,
    Harness(ManagerHarnessId),
}

struct EscapeListenerGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for EscapeListenerGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("keydown", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"escape listener removal failed".into(), &err);
        }
    }
}

pub fn attach_window_escape(on_close: Callback<()>) {
    let guard = web_sys::window().and_then(|window| {
        let target: EventTarget = window.into();
        let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
            if event.key() == "Escape" {
                event.prevent_default();
                event.stop_propagation();
                on_close.run(());
            }
        });
        match target.add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref())
        {
            Ok(()) => Some(EscapeListenerGuard { target, callback }),
            Err(err) => {
                web_sys::console::warn_2(&"escape listener attach failed".into(), &err);
                None
            }
        }
    });
    let holder = StoredValue::new_local(guard);
    on_cleanup(move || {
        holder.update_value(|slot| *slot = None);
    });
}

fn event_target_is_button(event: &KeyboardEvent) -> bool {
    event
        .target()
        .and_then(|target| target.dyn_into::<Element>().ok())
        .and_then(|el| el.closest("button").ok().flatten())
        .is_some()
}

pub const fn effort_label(effort: ReasoningEffortLevel) -> &'static str {
    match effort {
        ReasoningEffortLevel::None => "None",
        ReasoningEffortLevel::Minimal => "Minimal",
        ReasoningEffortLevel::Low => "Low",
        ReasoningEffortLevel::Medium => "Medium",
        ReasoningEffortLevel::High => "High",
        ReasoningEffortLevel::XHigh => "Extra high",
        ReasoningEffortLevel::Maximum => "Maximum",
        ReasoningEffortLevel::Unknown => "Default",
    }
}

pub const fn effort_short_label(effort: ReasoningEffortLevel) -> &'static str {
    match effort {
        ReasoningEffortLevel::None => "None",
        ReasoningEffortLevel::Minimal => "Min",
        ReasoningEffortLevel::Low => "Low",
        ReasoningEffortLevel::Medium => "Med",
        ReasoningEffortLevel::High => "High",
        ReasoningEffortLevel::XHigh => "XHigh",
        ReasoningEffortLevel::Maximum => "Max",
        ReasoningEffortLevel::Unknown => "Def",
    }
}

#[component]
pub fn EffortMeter(level: u8) -> impl IntoView {
    let bar_cls = |threshold: u8, height: &'static str| {
        if level >= threshold {
            format!("w-[2px] {height} rounded-[1px] bg-brand transition-colors")
        } else {
            format!("w-[2px] {height} rounded-[1px] bg-bar-track transition-colors")
        }
    };
    view! {
        <span class="inline-flex items-end gap-[1.5px] h-3 flex-none" aria-hidden="true">
            <span class=bar_cls(1, "h-[18%]")></span>
            <span class=bar_cls(2, "h-[34%]")></span>
            <span class=bar_cls(3, "h-[50%]")></span>
            <span class=bar_cls(4, "h-[66%]")></span>
            <span class=bar_cls(5, "h-[82%]")></span>
            <span class=bar_cls(6, "h-full")></span>
        </span>
    }
}

#[component]
pub fn ModelPickerPopover(
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    catalog_refreshing: ReadSignal<bool>,
    selected_harness: ReadSignal<ManagerHarnessId>,
    selected_model_id: ReadSignal<String>,
    prefs: RwSignal<ManagerModelPrefs>,
    on_select: Callback<ManagerModelDto>,
    on_refresh: Callback<()>,
    on_close: Callback<()>,
) -> impl IntoView {
    let rail = RwSignal::new(RailFilter::All);
    let query = RwSignal::new(String::new());
    let hi_index = RwSignal::new(0_usize);
    let keyboard_scroll_tick = RwSignal::new(0_u64);
    let search_ref = NodeRef::<Input>::new();
    let consent = use_context::<HarnessConsentCtx>();

    let guarded_close = Callback::new(move |()| {
        if consent.is_some_and(|ctx| ctx.is_unlock_open()) {
            return;
        }
        on_close.run(());
    });
    attach_window_escape(guarded_close);

    let focus_search = Effect::new(move |_| {
        if let Some(input) = search_ref.get()
            && let Err(err) = input.focus()
        {
            web_sys::console::warn_2(&"model search focus failed".into(), &err);
        }
    });

    let clear_discovered = Effect::new(move |_| {
        let Some(consent_ctx) = consent else {
            return;
        };
        catalog.with(|cat| {
            if let Some(cat) = cat {
                for hid in ManagerHarnessId::ALL {
                    if cat.models.iter().any(|model| model.harness == hid) {
                        consent_ctx.mark_discovered(hid);
                    }
                }
            }
        });
    });

    let reset_revoked_rail = Effect::new(move |_| {
        let Some(consent_ctx) = consent else {
            return;
        };
        if let RailFilter::Harness(hid) = rail.get()
            && !consent_ctx.is_allowed(hid)
        {
            rail.set(RailFilter::All);
            hi_index.set(0);
        }
    });

    let catalog_has_models = Memo::new(move |_| {
        catalog.with(|cat| cat.as_ref().is_some_and(|item| !item.models.is_empty()))
    });

    let harnesses = Memo::new(move |_| {
        catalog.with(|cat| match cat {
            Some(item) if !item.harnesses.is_empty() => item.harnesses.clone(),
            _ => default_harness_dtos(),
        })
    });

    let sections = Memo::new(move |_| {
        let search = query.get();
        let active_rail = rail.get();
        let current_prefs = prefs.get();
        catalog.with(|cat| match cat {
            Some(cat) => filter_model_sections(cat, active_rail, &search, &current_prefs),
            None => ModelSections::default(),
        })
    });

    let clamp_highlight = Effect::new(move |_| {
        let total = sections.with(ModelSections::total_rows);
        if total == 0 {
            hi_index.set(0);
        } else if hi_index.get_untracked() >= total {
            hi_index.set(total - 1);
        }
    });

    on_cleanup(move || {
        focus_search.stop();
        clear_discovered.stop();
        reset_revoked_rail.stop();
        clamp_highlight.stop();
    });

    let on_keydown = move |event: KeyboardEvent| {
        if consent.is_some_and(|ctx| ctx.is_unlock_open()) {
            return;
        }
        handle_model_picker_keydown(
            &event,
            sections,
            hi_index,
            keyboard_scroll_tick,
            on_select,
            on_close,
        );
    };

    view! {
        <div
            class="absolute bottom-[calc(100%+8px)] left-0 max-sm:left-0 max-sm:right-0 max-sm:w-full w-[min(444px,calc(100vw-32px))] max-h-[380px] max-md:max-h-[356px] z-[60] flex flex-row overflow-hidden rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_22px_54px_-18px_var(--shade)] motion-safe:animate-rise"
            role="dialog"
            aria-label="Model picker"
            on:click=move |event| event.stop_propagation()
            on:keydown=on_keydown
        >
            <ModelPickerRail rail=rail hi_index=hi_index harnesses=harnesses consent=consent />
            <div class="flex-1 min-w-0 flex flex-col min-h-0">
                <ModelPickerSearch
                    search_ref=search_ref
                    query=query
                    hi_index=hi_index
                    catalog_refreshing=catalog_refreshing
                    on_refresh=on_refresh
                />
                <ModelPickerList
                    sections=sections
                    catalog_has_models=catalog_has_models
                    rail=rail
                    query=query
                    selected_harness=selected_harness
                    selected_model_id=selected_model_id
                    prefs=prefs
                    harnesses=harnesses
                    consent=consent
                    hi_index=hi_index
                    keyboard_scroll_tick=keyboard_scroll_tick
                    on_select=on_select
                />
                <ModelPickerMatchCount query=query sections=sections />
            </div>
        </div>
    }
}

#[component]
fn ModelPickerMatchCount(query: RwSignal<String>, sections: Memo<ModelSections>) -> impl IntoView {
    view! {
        <Show when=move || !query.with(|q| q.trim().is_empty())>
            <div
                class="flex-none px-3.5 py-2 border-t border-divider text-[11.5px] font-medium text-text-muted tabular-nums"
                aria-live="polite"
            >
                {move || {
                    let count = sections.with(|sec| sec.all.len());
                    if count == 1 {
                        String::from("1 match")
                    } else {
                        format!("{count} matches")
                    }
                }}
            </div>
        </Show>
    }
}

fn handle_model_picker_keydown(
    event: &KeyboardEvent,
    sections: Memo<ModelSections>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    on_select: Callback<ManagerModelDto>,
    on_close: Callback<()>,
) {
    let total = sections.with_untracked(ModelSections::total_rows);
    match event.key().as_str() {
        "Escape" => {
            event.prevent_default();
            event.stop_propagation();
            on_close.run(());
        }
        "ArrowDown" if total > 0 => {
            event.prevent_default();
            hi_index.update(|idx| *idx = (*idx + 1) % total);
            keyboard_scroll_tick.update(|tick| *tick = tick.wrapping_add(1));
        }
        "ArrowUp" if total > 0 => {
            event.prevent_default();
            hi_index.update(|idx| *idx = if *idx == 0 { total - 1 } else { *idx - 1 });
            keyboard_scroll_tick.update(|tick| *tick = tick.wrapping_add(1));
        }
        "Enter" if total > 0 && !event_target_is_button(event) => {
            event.prevent_default();
            let target = hi_index.get_untracked();
            if let Some(model) = sections.with_untracked(|sec| sec.model_at(target)) {
                on_select.run(model);
            }
        }
        _ => {}
    }
}

#[component]
fn ModelPickerRail(
    rail: RwSignal<RailFilter>,
    hi_index: RwSignal<usize>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    consent: Option<HarnessConsentCtx>,
) -> impl IntoView {
    view! {
        <div
            class="w-12 max-md:w-11 flex-none py-2.5 max-md:py-2 px-1.5 border-r border-divider flex flex-col items-center gap-1 max-md:gap-[3px] overflow-y-auto"
            role="tablist"
            aria-label="Model filters"
        >
            <button
                type="button"
                role="tab"
                aria-selected=move || if rail.get() == RailFilter::All { "true" } else { "false" }
                aria-label="All models"
                title="All models"
                class=move || rail_button_class(rail.get() == RailFilter::All)
                on:click=move |_| {
                    rail.set(RailFilter::All);
                    hi_index.set(0);
                }
            >
                <IconLayers class="!w-3.5 !h-3.5" />
            </button>
            <button
                type="button"
                role="tab"
                aria-selected=move || if rail.get() == RailFilter::Starred { "true" } else { "false" }
                aria-label="Starred models"
                title="Starred"
                class=move || rail_button_class(rail.get() == RailFilter::Starred)
                on:click=move |_| {
                    rail.set(RailFilter::Starred);
                    hi_index.set(0);
                }
            >
                <IconStar class="!w-3.5 !h-3.5" />
            </button>
            <span class="w-6 h-px bg-divider my-1 flex-none" aria-hidden="true"></span>
            <For each=move || harnesses.get() key=|h| h.id let:harness>
                {
                    let hid = harness.id;
                    let title = if hid.is_nonfree() {
                        format!("{} (Non-free)", harness.label)
                    } else {
                        harness.label.clone()
                    };
                    let aria_label = format!("{} models", harness.label);
                    let short = harness.short;
                    let is_locked = move || {
                        hid.is_nonfree() && consent.is_some_and(|ctx| !ctx.is_allowed(hid))
                    };
                    view! {
                        <button
                            type="button"
                            role="tab"
                            aria-selected=move || if rail.get() == RailFilter::Harness(hid) { "true" } else { "false" }
                            aria-label=aria_label
                            title=title
                            class=move || rail_button_class(rail.get() == RailFilter::Harness(hid))
                            on:click=move |_| {
                                if let Some(consent_ctx) = consent
                                    && hid.is_nonfree()
                                    && !consent_ctx.is_allowed_untracked(hid)
                                {
                                    consent_ctx.request_unlock(
                                        hid,
                                        Some(Callback::new(move |()| {
                                            rail.set(RailFilter::Harness(hid));
                                            hi_index.set(0);
                                        })),
                                    );
                                    return;
                                }
                                rail.set(RailFilter::Harness(hid));
                                hi_index.set(0);
                            }
                        >
                            <span class=move || harness_tile_class(hid, rail.get() == RailFilter::Harness(hid))>
                                {short}
                            </span>
                            <Show when=is_locked>
                                <span
                                    class="absolute right-[2px] bottom-[2px] w-3 h-3 rounded-[4px] bg-surface text-warn grid place-items-center"
                                    aria-hidden="true"
                                >
                                    <IconLock class="!w-[9px] !h-[9px]" />
                                </span>
                            </Show>
                        </button>
                    }
                }
            </For>
        </div>
    }
}

#[component]
fn ModelPickerSearch(
    search_ref: NodeRef<Input>,
    query: RwSignal<String>,
    hi_index: RwSignal<usize>,
    catalog_refreshing: ReadSignal<bool>,
    on_refresh: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="flex-none flex items-center gap-2 px-3.5 py-2.5 max-md:px-3 border-b border-divider text-text-muted focus-within:text-text-strong transition-colors">
            <IconSearch class="!w-3.5 !h-3.5 flex-none" />
            <input
                node_ref=search_ref
                type="text"
                autocomplete="off"
                aria-label="Filter models"
                placeholder="Filter models…"
                class="flex-1 min-w-0 bg-transparent border-0 outline-none text-[13.5px] leading-[1.4] text-text-strong placeholder:text-text-muted"
                prop:value=move || query.get()
                on:input=move |event| {
                    query.set(event_target_value(&event));
                    hi_index.set(0);
                }
            />
            <Show when=move || !query.with(String::is_empty)>
                <button
                    type="button"
                    aria-label="Clear search"
                    title="Clear search"
                    class="w-[22px] h-[22px] rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors"
                    on:click=move |_| {
                        query.set(String::new());
                        hi_index.set(0);
                    }
                >
                    <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                </button>
            </Show>
            <button
                type="button"
                disabled=move || catalog_refreshing.get()
                aria-label="Refresh models"
                title="Refresh models"
                class="w-[24px] h-[24px] rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong disabled:opacity-50 disabled:cursor-default flex-none cursor-pointer transition-colors"
                on:click=move |_| on_refresh.run(())
            >
                <Show
                    when=move || catalog_refreshing.get()
                    fallback=|| view! { <IconRefreshCw class="!w-3.5 !h-3.5" /> }
                >
                    <IconRefreshCw class="!w-3.5 !h-3.5 animate-spin" />
                </Show>
            </button>
        </div>
    }
}

#[derive(Clone, Copy)]
struct ModelRowSignals {
    sections: Memo<ModelSections>,
    selected_harness: ReadSignal<ManagerHarnessId>,
    selected_model_id: ReadSignal<String>,
    prefs: RwSignal<ManagerModelPrefs>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    list_ref: NodeRef<Div>,
    on_select: Callback<ManagerModelDto>,
    toggle_star: Callback<(ManagerHarnessId, String)>,
}

#[component]
fn ModelPickerList(
    sections: Memo<ModelSections>,
    catalog_has_models: Memo<bool>,
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    selected_harness: ReadSignal<ManagerHarnessId>,
    selected_model_id: ReadSignal<String>,
    prefs: RwSignal<ManagerModelPrefs>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    consent: Option<HarnessConsentCtx>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    on_select: Callback<ManagerModelDto>,
) -> impl IntoView {
    let list_ref = NodeRef::<Div>::new();
    let toggle_star = Callback::new(move |(harness, model_id): (ManagerHarnessId, String)| {
        prefs.update(|current| {
            let starred = current.toggle_star(harness, &model_id);
            if starred && rail.get_untracked() == RailFilter::Starred {
                hi_index.set(0);
            }
        });
    });

    let row_signals = ModelRowSignals {
        sections,
        selected_harness,
        selected_model_id,
        prefs,
        hi_index,
        keyboard_scroll_tick,
        list_ref,
        on_select,
        toggle_star,
    };

    let recent_models = Memo::new(move |_| sections.with(|sec| sec.recent.clone()));
    let all_models = Memo::new(move |_| sections.with(|sec| sec.all.clone()));
    let has_recent = Memo::new(move |_| !recent_models.with(Vec::is_empty));

    let locked_or_discovering = Memo::new(move |_| {
        let Some(consent_ctx) = consent else {
            return Vec::new();
        };
        let active_rail = rail.get();
        if active_rail == RailFilter::Starred {
            return Vec::new();
        }
        let search = query.get();
        let needle = search.trim().to_lowercase();
        let current_models = all_models.get();
        let mut items = Vec::new();
        for harness in harnesses.get() {
            let hid = harness.id;
            if !hid.is_nonfree() {
                continue;
            }
            if active_rail != RailFilter::All && active_rail != RailFilter::Harness(hid) {
                continue;
            }
            if !harness_matches_query(hid, &needle) {
                continue;
            }
            if !consent_ctx.is_allowed(hid) {
                items.push((hid, false));
            } else if consent_ctx.is_discovering(hid)
                && !current_models.iter().any(|model| model.harness == hid)
            {
                items.push((hid, true));
            }
        }
        items
    });

    let is_empty = Memo::new(move |_| {
        all_models.with(Vec::is_empty) && locked_or_discovering.with(Vec::is_empty)
    });

    view! {
        <div
            node_ref=list_ref
            class="relative flex-1 min-h-0 overflow-y-auto p-2 flex flex-col gap-0.5"
            role="listbox"
        >
            <Show
                when=move || !is_empty.get()
                fallback=move || {
                    let empty_text = move || {
                        if !catalog_has_models.get() {
                            "No models discovered yet"
                        } else if rail.get() == RailFilter::Starred
                            && query.with(|q| q.trim().is_empty())
                        {
                            "No starred models"
                        } else {
                            "No matching models"
                        }
                    };
                    view! {
                        <div class="py-6 px-3 text-center text-[12.5px] text-text-muted">
                            {empty_text}
                        </div>
                    }
                }
            >
                <Show when=move || has_recent.get()>
                    <div class="flex items-baseline gap-1.5 px-2.5 pt-1 pb-1 text-[11.5px] font-medium text-text-muted">
                        <span>"Recent"</span>
                    </div>
                    <For
                        each=move || recent_models.get()
                        key=|m| format!("r:{:?}:{}", m.harness, m.id)
                        let:model
                    >
                        <ModelPickerRow
                            model=model
                            in_recent=true
                            harnesses=harnesses
                            signals=row_signals
                        />
                    </For>
                </Show>

                {move || {
                    let active_rail = rail.get();
                    let search = query.get();
                    let needle = search.trim().to_lowercase();
                    let current_models = all_models.get();
                    let mut rendered_first = has_recent.get();

                    harnesses
                        .get()
                        .into_iter()
                        .filter(|harness| {
                            active_rail == RailFilter::All
                                || active_rail == RailFilter::Starred
                                || active_rail == RailFilter::Harness(harness.id)
                        })
                        .filter_map(|harness| {
                            let hid = harness.id;
                            let is_locked = hid.is_nonfree()
                                && consent.is_some_and(|ctx| !ctx.is_allowed(hid));
                            let header_pad = if rendered_first {
                                "flex items-center gap-1.5 px-2.5 pt-2.5 pb-1 text-[12px] font-semibold text-text-muted"
                            } else {
                                "flex items-center gap-1.5 px-2.5 pt-1 pb-1 text-[12px] font-semibold text-text-muted"
                            };

                            if is_locked {
                                if active_rail == RailFilter::Starred
                                    || !harness_matches_query(hid, &needle)
                                {
                                    return None;
                                }
                                let consent_ctx = consent?;
                                rendered_first = true;
                                let name = hid.display_name();
                                let vendor = hid.vendor().unwrap_or("");
                                let allow_title = format!("Allow {name}");
                                return Some(
                                    view! {
                                        <div class="flex flex-col gap-1">
                                            <div class=header_pad>
                                                <span>{name}</span>
                                                <NonFreeChip />
                                            </div>
                                            <button
                                                type="button"
                                                class="w-full px-3 py-2.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] hover:bg-hover hover:shadow-[inset_0_0_0_1px_var(--warn-ring)] text-text-muted hover:text-text-strong flex items-center justify-between gap-3 text-left transition-colors cursor-pointer"
                                                on:click=move |_| {
                                                    consent_ctx.request_unlock(
                                                        hid,
                                                        Some(Callback::new(move |()| {
                                                            rail.set(RailFilter::Harness(hid));
                                                            hi_index.set(0);
                                                        })),
                                                    );
                                                }
                                            >
                                                <span class="flex items-center gap-2.5 min-w-0 flex-1">
                                                    <span
                                                        class="w-[30px] h-[30px] rounded-[8px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                                                        aria-hidden="true"
                                                    >
                                                        <IconLock class="!w-3.5 !h-3.5" />
                                                    </span>
                                                    <span class="min-w-0 flex-1 flex flex-col gap-0.5">
                                                        <span class="text-[13px] font-medium text-text truncate">{allow_title}</span>
                                                        <span class="text-[11.5px] text-text-muted truncate">{vendor}</span>
                                                    </span>
                                                </span>
                                                <span class="text-[12px] font-medium text-warn inline-flex items-center gap-1 flex-none">
                                                    <span>"Unlock"</span>
                                                    <IconChevronRight class="!w-3 !h-3" />
                                                </span>
                                            </button>
                                        </div>
                                    }
                                    .into_any(),
                                );
                            }

                            let group_models: Vec<ManagerModelDto> = current_models
                                .iter()
                                .filter(|model| model.harness == hid)
                                .cloned()
                                .collect();
                            if !group_models.is_empty() {
                                rendered_first = true;
                                let name = hid.display_name();
                                let nonfree = hid.is_nonfree();
                                return Some(
                                    view! {
                                        <div class="flex flex-col gap-0.5">
                                            <div class=header_pad>
                                                <span>{name}</span>
                                                {nonfree.then(|| view! { <NonFreeChip /> })}
                                            </div>
                                            {group_models
                                                .into_iter()
                                                .map(|model| {
                                                    view! {
                                                        <ModelPickerRow
                                                            model=model
                                                            in_recent=false
                                                            harnesses=harnesses
                                                            signals=row_signals
                                                        />
                                                    }
                                                })
                                                .collect_view()}
                                        </div>
                                    }
                                    .into_any(),
                                );
                            }

                            let is_discovering = hid.is_nonfree()
                                && active_rail != RailFilter::Starred
                                && harness_matches_query(hid, &needle)
                                && consent.is_some_and(|ctx| ctx.is_discovering(hid));
                            if is_discovering {
                                rendered_first = true;
                                let name = hid.display_name();
                                return Some(
                                    view! {
                                        <div class="flex flex-col gap-1">
                                            <div class=header_pad>
                                                <span>{name}</span>
                                                <NonFreeChip />
                                            </div>
                                            <div class="w-full px-3 py-2.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex items-center gap-2.5 text-[12.5px] text-text-muted">
                                                <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin flex-none" />
                                                <span>"Discovering models…"</span>
                                            </div>
                                        </div>
                                    }
                                    .into_any(),
                                );
                            }
                            None
                        })
                        .collect_view()
                }}
            </Show>
        </div>
    }
}

#[component]
fn ModelPickerRow(
    model: ManagerModelDto,
    in_recent: bool,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    signals: ModelRowSignals,
) -> impl IntoView {
    let row_ref = NodeRef::<Div>::new();
    let model_id = StoredValue::new(model.id.clone());
    let pick_model = StoredValue::new(model.clone());
    let harness_id = model.harness;
    let context_str = StoredValue::new(model.context.clone());

    let is_selected = Memo::new(move |_| {
        signals.selected_harness.get() == harness_id
            && model_id.with_value(|id| signals.selected_model_id.with(|sel| sel == id))
    });
    let is_starred = Memo::new(move |_| {
        model_id.with_value(|id| signals.prefs.with(|p| p.is_starred(harness_id, id)))
    });
    let is_highlighted = Memo::new(move |_| {
        let active = signals.hi_index.get();
        model_id.with_value(|id| {
            signals
                .sections
                .with(|sec| sec.index_of(in_recent, harness_id, id) == Some(active))
        })
    });

    let scroll_watch = Effect::new(move |_| {
        let tick = signals.keyboard_scroll_tick.get();
        if tick > 0
            && is_highlighted.get_untracked()
            && let (Some(row), Some(list)) =
                (row_ref.get_untracked(), signals.list_ref.get_untracked())
        {
            scroll_row_within_container(row.as_ref(), list.as_ref());
        }
    });
    on_cleanup(move || scroll_watch.stop());

    let subtitle = Memo::new(move |_| {
        let label = harnesses.with(|list| {
            list.iter()
                .find(|h| h.id == harness_id)
                .map_or_else(String::new, |h| h.label.clone())
        });
        context_str.with_value(|ctx| match ctx.as_deref() {
            Some(ctx) if label.is_empty() => format!("{ctx} context"),
            Some(ctx) => format!("{label} · {ctx} context"),
            None => label,
        })
    });

    view! {
        <div
            node_ref=row_ref
            role="option"
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            class=move || model_row_class(is_selected.get(), is_highlighted.get())
            on:mouseenter=move |_| {
                let idx = model_id.with_value(|id| {
                    signals
                        .sections
                        .with_untracked(|sec| sec.index_of(in_recent, harness_id, id))
                });
                if let Some(pos) = idx {
                    signals.hi_index.set(pos);
                }
            }
            on:click=move |_| {
                signals.on_select.run(pick_model.get_value());
            }
        >
            <span class="w-4 h-4 flex-none grid place-items-center text-brand-text" aria-hidden="true">
                <Show when=move || is_selected.get()>
                    <IconCheck class="!w-3.5 !h-3.5" />
                </Show>
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <span class="text-[13.5px] font-semibold text-text-strong leading-[1.3] truncate">
                    {model.name}
                </span>
                <span class="text-[12px] text-text-muted leading-[1.3] truncate">
                    {move || subtitle.get()}
                </span>
            </div>
            <div class="flex items-center gap-1.5 flex-none">
                {model.context.map(|ctx| {
                    view! {
                        <span class=move || {
                            if is_selected.get() {
                                "h-5 px-1.5 rounded-[6px] bg-surface-hi font-mono text-[11px] font-medium text-text inline-flex items-center justify-center whitespace-nowrap flex-none tabular-nums"
                            } else {
                                "h-5 px-1.5 rounded-[6px] bg-hover font-mono text-[11px] font-medium text-text-muted inline-flex items-center justify-center whitespace-nowrap flex-none tabular-nums"
                            }
                        }>
                            {ctx}
                        </span>
                    }
                })}
                <button
                    type="button"
                    aria-pressed=move || if is_starred.get() { "true" } else { "false" }
                    aria-label=move || if is_starred.get() { "Unstar model" } else { "Star model" }
                    title=move || if is_starred.get() { "Unstar model" } else { "Star model" }
                    class=move || {
                        if is_starred.get() {
                            "w-[26px] h-[26px] rounded-[7px] grid place-items-center text-brand-text hover:bg-hover cursor-pointer transition-colors flex-none"
                        } else {
                            "w-[26px] h-[26px] rounded-[7px] grid place-items-center text-text-muted opacity-35 group-hover:opacity-100 hover:bg-hover hover:text-text-strong focus-visible:opacity-100 cursor-pointer transition-all flex-none"
                        }
                    }
                    on:click=move |event| {
                        event.stop_propagation();
                        signals.toggle_star.run((harness_id, model_id.get_value()));
                    }
                >
                    <Show
                        when=move || is_starred.get()
                        fallback=|| view! { <IconStar class="!w-[13px] !h-[13px]" /> }
                    >
                        <IconStar class="!w-[13px] !h-[13px] fill-current" />
                    </Show>
                </button>
            </div>
        </div>
    }
}

fn scroll_row_within_container(row: &HtmlElement, container: &HtmlElement) {
    let row_top = row.offset_top();
    let row_bottom = row_top + row.offset_height();
    let view_top = container.scroll_top();
    let view_height = container.client_height();
    let view_bottom = view_top + view_height;
    if row_top < view_top {
        container.set_scroll_top((row_top - 4).max(0));
    } else if row_bottom > view_bottom {
        container.set_scroll_top((row_bottom - view_height + 4).max(0));
    }
}

const fn model_row_class(selected: bool, highlighted: bool) -> &'static str {
    if selected {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] cursor-pointer transition-colors"
    } else if highlighted {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 bg-hover cursor-pointer transition-colors"
    } else {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors"
    }
}

#[component]
pub fn EffortPickerPopover(
    model_name: String,
    default_effort: ReasoningEffortLevel,
    supported_efforts: Vec<ReasoningEffortLevel>,
    selected_effort: ReadSignal<ReasoningEffortLevel>,
    on_select: Callback<ReasoningEffortLevel>,
    on_close: Callback<()>,
) -> impl IntoView {
    let container_ref = NodeRef::<Div>::new();
    let initial_hi = supported_efforts
        .iter()
        .position(|opt| *opt == selected_effort.get_untracked())
        .unwrap_or(0);
    let hi_index = RwSignal::new(initial_hi);
    let list_options = StoredValue::new(supported_efforts.clone());

    attach_window_escape(on_close);

    let focus_container = Effect::new(move |_| {
        if let Some(el) = container_ref.get()
            && let Err(err) = el.focus()
        {
            web_sys::console::warn_2(&"effort picker focus failed".into(), &err);
        }
    });
    on_cleanup(move || focus_container.stop());

    let on_keydown = move |event: KeyboardEvent| {
        let total = list_options.with_value(Vec::len);
        match event.key().as_str() {
            "Escape" => {
                event.prevent_default();
                event.stop_propagation();
                on_close.run(());
            }
            "ArrowDown" if total > 0 => {
                event.prevent_default();
                hi_index.update(|idx| *idx = (*idx + 1) % total);
            }
            "ArrowUp" if total > 0 => {
                event.prevent_default();
                hi_index.update(|idx| *idx = if *idx == 0 { total - 1 } else { *idx - 1 });
            }
            "Enter" if total > 0 && !event_target_is_button(&event) => {
                event.prevent_default();
                let target = hi_index.get_untracked();
                if let Some(effort) = list_options.with_value(|opts| opts.get(target).copied()) {
                    on_select.run(effort);
                }
            }
            _ => {}
        }
    };

    view! {
        <div
            node_ref=container_ref
            class="absolute bottom-[calc(100%+8px)] left-0 max-md:left-auto max-md:right-0 max-sm:left-0 max-sm:right-0 max-sm:w-full w-[min(296px,calc(100vw-32px))] z-[60] flex flex-col overflow-hidden rounded-[14px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_22px_54px_-18px_var(--shade)] outline-none motion-safe:animate-rise"
            role="dialog"
            aria-label="Reasoning effort"
            tabindex="-1"
            on:click=move |event| event.stop_propagation()
            on:keydown=on_keydown
        >
            <div class="px-3 py-2.5 border-b border-divider text-[12px] font-medium text-text-muted flex items-center gap-1.5 min-w-0">
                <span class="flex-none">"Reasoning effort ·"</span>
                <span class="text-text-strong truncate">{model_name}</span>
            </div>
            <div class="p-1.5 flex flex-col gap-[3px]" role="menu">
                {supported_efforts
                    .into_iter()
                    .enumerate()
                    .map(|(idx, effort)| {
                        render_effort_option(
                            idx,
                            effort,
                            effort == default_effort,
                            selected_effort,
                            hi_index,
                            on_select,
                        )
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

fn render_effort_option(
    idx: usize,
    effort: ReasoningEffortLevel,
    is_default: bool,
    selected_effort: ReadSignal<ReasoningEffortLevel>,
    hi_index: RwSignal<usize>,
    on_select: Callback<ReasoningEffortLevel>,
) -> impl IntoView {
    let level = effort.rank();
    let label = effort_label(effort);
    view! {
        <button
            type="button"
            role="menuitemradio"
            aria-checked=move || if selected_effort.get() == effort { "true" } else { "false" }
            class=move || effort_option_class(selected_effort.get() == effort, hi_index.get() == idx)
            on:mouseenter=move |_| hi_index.set(idx)
            on:click=move |_| on_select.run(effort)
        >
            <EffortMeter level=level />
            <span class="flex-1 min-w-0 inline-flex items-center gap-1.5">
                <span>{label}</span>
                {is_default.then(|| view! {
                    <span class="text-[11px] font-medium text-text-muted">"· default"</span>
                })}
            </span>
            <span class="w-4 h-4 grid place-items-center text-brand-text flex-none">
                <Show when=move || selected_effort.get() == effort>
                    <IconCheck class="!w-3.5 !h-3.5" />
                </Show>
            </span>
        </button>
    }
}

const fn effort_option_class(checked: bool, highlighted: bool) -> &'static str {
    if checked {
        "w-full h-9 px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-semibold text-brand-text bg-active shadow-[inset_0_0_0_1px_var(--border-strong)] cursor-pointer transition-colors"
    } else if highlighted {
        "w-full h-9 px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-medium text-text-strong bg-hover cursor-pointer transition-colors"
    } else {
        "w-full h-9 px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-medium text-text hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModelSections {
    recent: Vec<ManagerModelDto>,
    all: Vec<ManagerModelDto>,
}

impl ModelSections {
    fn total_rows(&self) -> usize {
        self.recent.len() + self.all.len()
    }

    fn model_at(&self, index: usize) -> Option<ManagerModelDto> {
        if index < self.recent.len() {
            self.recent.get(index).cloned()
        } else {
            self.all.get(index - self.recent.len()).cloned()
        }
    }

    fn index_of(
        &self,
        in_recent: bool,
        harness: ManagerHarnessId,
        model_id: &str,
    ) -> Option<usize> {
        if in_recent {
            self.recent
                .iter()
                .position(|item| item.harness == harness && item.id == model_id)
        } else {
            self.all
                .iter()
                .position(|item| item.harness == harness && item.id == model_id)
                .map(|idx| self.recent.len() + idx)
        }
    }
}

fn filter_model_sections(
    catalog: &ManagerCatalogResponse,
    rail: RailFilter,
    query: &str,
    prefs: &ManagerModelPrefs,
) -> ModelSections {
    let q = query.trim().to_lowercase();
    let mut all: Vec<ManagerModelDto> = catalog
        .models
        .iter()
        .filter(|model| match rail {
            RailFilter::All => true,
            RailFilter::Starred => prefs.is_starred(model.harness, &model.id),
            RailFilter::Harness(id) => model.harness == id,
        })
        .filter(|model| {
            if q.is_empty() {
                return true;
            }
            let harness_meta = catalog.harnesses.iter().find(|h| h.id == model.harness);
            let harness_label = harness_meta.map_or("", |h| h.label.as_str());
            let harness_short = harness_meta.map_or("", |h| h.short.as_str());
            model.name.to_lowercase().contains(&q)
                || model.id.to_lowercase().contains(&q)
                || harness_label.to_lowercase().contains(&q)
                || harness_short.to_lowercase().contains(&q)
                || model
                    .context
                    .as_deref()
                    .is_some_and(|ctx| ctx.to_lowercase().contains(&q))
        })
        .cloned()
        .collect();
    all.sort_by_key(|model| harness_display_order(model.harness));

    let recent = if q.is_empty() && rail != RailFilter::Starred {
        prefs
            .recent()
            .iter()
            .filter_map(|recent_key| {
                all.iter()
                    .find(|model| recent_key.matches(model.harness, &model.id))
                    .cloned()
            })
            .collect()
    } else {
        Vec::new()
    };

    ModelSections { recent, all }
}

const fn harness_display_order(harness: ManagerHarnessId) -> u8 {
    match harness {
        ManagerHarnessId::Pi => 0,
        ManagerHarnessId::Cc => 1,
        ManagerHarnessId::Agy => 2,
        ManagerHarnessId::Unknown => 3,
    }
}

fn default_harness_dtos() -> Vec<ManagerHarnessDto> {
    ManagerHarnessId::ALL
        .into_iter()
        .map(|id| ManagerHarnessDto {
            id,
            label: id.display_name().to_owned(),
            short: id.short_label().to_owned(),
        })
        .collect()
}

fn harness_matches_query(harness: ManagerHarnessId, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    harness.display_name().to_lowercase().contains(query)
        || harness.entrypoint_id().contains(query)
        || harness.short_label().to_lowercase().contains(query)
        || harness
            .vendor()
            .is_some_and(|vendor| vendor.to_lowercase().contains(query))
}

const fn rail_button_class(selected: bool) -> &'static str {
    if selected {
        "relative w-9 h-9 max-md:w-8 max-md:h-8 rounded-[9px] max-md:rounded-[8px] grid place-items-center bg-surface-hi text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] before:content-[''] before:absolute before:-left-1 before:top-2 before:bottom-2 max-md:before:top-[7px] max-md:before:bottom-[7px] before:w-[2px] before:rounded-[2px] before:bg-brand cursor-pointer transition-colors"
    } else {
        "relative w-9 h-9 max-md:w-8 max-md:h-8 rounded-[9px] max-md:rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
    }
}

const fn harness_tile_class(harness_id: ManagerHarnessId, selected: bool) -> &'static str {
    match (harness_id, selected) {
        (ManagerHarnessId::Cc, true) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--brand)_18%,transparent)] text-brand-text shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--brand)_34%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Cc, false) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--brand)_10%,transparent)] text-brand-text shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--brand)_22%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Agy, true) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--info)_20%,transparent)] text-info shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--info)_38%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Agy, false) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--info)_11%,transparent)] text-[color-mix(in_oklch,var(--info)_85%,var(--text-strong))] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--info)_24%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Pi, true) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--live)_20%,transparent)] text-live shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--live)_38%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Pi, false) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--live)_11%,transparent)] text-[color-mix(in_oklch,var(--live)_85%,var(--text-strong))] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--live)_24%,transparent)] transition-colors"
        }
        (ManagerHarnessId::Unknown, true) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-colors"
        }
        (ManagerHarnessId::Unknown, false) => {
            "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-hover text-text shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors"
        }
    }
}
