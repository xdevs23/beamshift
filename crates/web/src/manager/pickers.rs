// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, ManagerCatalogResponse, ManagerHarnessDto, ManagerModelDto, ReasoningEffortLevel,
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum RailFilter {
    All,
    Starred,
    Harness(HarnessId),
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

fn wire_model_picker_effects(
    search_ref: NodeRef<Input>,
    consent: Option<HarnessConsentCtx>,
    rail: RwSignal<RailFilter>,
    hi_index: RwSignal<usize>,
    sections: Memo<ModelSections>,
) {
    let focus_search = Effect::new(move |_| {
        if let Some(input) = search_ref.get()
            && let Err(err) = input.focus()
        {
            web_sys::console::warn_2(&"model search focus failed".into(), &err);
        }
    });

    let reset_revoked_rail = Effect::new(move |_| {
        let Some(consent_ctx) = consent else {
            return;
        };
        if !consent_ctx.is_loaded() {
            return;
        }
        if let RailFilter::Harness(hid) = rail.get()
            && !consent_ctx.is_allowed(&hid)
        {
            rail.set(RailFilter::All);
            hi_index.set(0);
        }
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
        reset_revoked_rail.stop();
        clamp_highlight.stop();
    });
}

#[component]
pub fn ModelPickerPopover(
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    catalog_refreshing: ReadSignal<bool>,
    selected_harness: ReadSignal<Option<HarnessId>>,
    selected_model_id: ReadSignal<String>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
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

    let harnesses =
        Memo::new(move |_| catalog.with(|cat| resolve_harness_dtos(cat.as_ref(), consent)));

    let catalog_has_models = Memo::new(move |_| {
        catalog.with(|cat| cat.as_ref().is_some_and(|item| !item.models.is_empty()))
    });

    let sections = Memo::new(move |_| {
        let search = query.get();
        let active_rail = rail.get();
        let current_prefs = prefs.get();
        catalog.with(|cat| match cat {
            Some(cat) => filter_model_sections(cat, &active_rail, &search, &current_prefs),
            None => ModelSections::default(),
        })
    });

    wire_model_picker_effects(search_ref, consent, rail, hi_index, sections);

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
            <ModelPickerRail
                harnesses=harnesses
                rail=rail
                hi_index=hi_index
                pending_select_harness=pending_select_harness
                consent=consent
            />
            <div class="flex-1 min-w-0 flex flex-col min-h-0">
                <ModelPickerSearch
                    search_ref=search_ref
                    query=query
                    hi_index=hi_index
                    catalog_refreshing=catalog_refreshing
                    on_refresh=on_refresh
                />
                <ModelPickerList
                    catalog=catalog
                    harnesses=harnesses
                    sections=sections
                    catalog_has_models=catalog_has_models
                    rail=rail
                    query=query
                    selected_harness=selected_harness
                    selected_model_id=selected_model_id
                    pending_select_harness=pending_select_harness
                    prefs=prefs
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
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    rail: RwSignal<RailFilter>,
    hi_index: RwSignal<usize>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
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
            <For
                each=move || harnesses.get()
                key=|item| item.id.clone()
                let:harness
            >
                {
                    let hid = harness.id;
                    let hid_selected = hid.clone();
                    let hid_class = hid.clone();
                    let hid_click = hid.clone();
                    let hid_tile = hid.clone();
                    let hid_lock = hid;
                    let nonfree = harness.nonfree;
                    let catalog_allowed = harness.allowed;
                    let title = if nonfree {
                        format!("{} (Non-free)", harness.display_name)
                    } else {
                        harness.display_name.clone()
                    };
                    let aria_label = format!("{} models", harness.display_name);
                    let short = harness.short_label;
                    let accent_style = format!(
                        "--harness-accent: var({})",
                        safe_accent_css_var(&harness.accent_css_var)
                    );
                    let is_locked = move || {
                        is_harness_locked_in_picker(nonfree, catalog_allowed, &hid_lock, consent)
                    };
                    view! {
                        <button
                            type="button"
                            role="tab"
                            aria-selected=move || {
                                if rail.with(|active| matches!(active, RailFilter::Harness(id) if *id == hid_selected)) {
                                    "true"
                                } else {
                                    "false"
                                }
                            }
                            aria-label=aria_label
                            title=title
                            class=move || {
                                rail_button_class(
                                    rail.with(|active| matches!(active, RailFilter::Harness(id) if *id == hid_class))
                                )
                            }
                            on:click=move |_| {
                                if let Some(consent_ctx) = consent
                                    && is_harness_locked_untracked_in_picker(
                                        nonfree,
                                        catalog_allowed,
                                        &hid_click,
                                        consent_ctx,
                                    )
                                {
                                    let unlocked_id = hid_click.clone();
                                    consent_ctx.request_unlock(
                                        hid_click.clone(),
                                        Some(Callback::new(move |()| {
                                            rail.set(RailFilter::Harness(unlocked_id.clone()));
                                            hi_index.set(0);
                                            pending_select_harness.set(Some(unlocked_id.clone()));
                                        })),
                                    );
                                    return;
                                }
                                rail.set(RailFilter::Harness(hid_click.clone()));
                                hi_index.set(0);
                            }
                        >
                            <span
                                style=accent_style
                                class=move || {
                                    harness_tile_class(
                                        rail.with(|active| matches!(active, RailFilter::Harness(id) if *id == hid_tile))
                                    )
                                }
                            >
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
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    sections: Memo<ModelSections>,
    selected_harness: ReadSignal<Option<HarnessId>>,
    selected_model_id: ReadSignal<String>,
    prefs: RwSignal<ManagerModelPrefs>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    list_ref: NodeRef<Div>,
    on_select: Callback<ManagerModelDto>,
    toggle_star: Callback<(HarnessId, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum HarnessGroupState {
    Locked,
    Models,
    Discovering,
}

#[component]
fn ModelPickerList(
    catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    sections: Memo<ModelSections>,
    catalog_has_models: Memo<bool>,
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    selected_harness: ReadSignal<Option<HarnessId>>,
    selected_model_id: ReadSignal<String>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    prefs: RwSignal<ManagerModelPrefs>,
    consent: Option<HarnessConsentCtx>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    on_select: Callback<ManagerModelDto>,
) -> impl IntoView {
    let list_ref = NodeRef::<Div>::new();
    let toggle_star = Callback::new(move |(harness, model_id): (HarnessId, String)| {
        prefs.update(|current| {
            let starred = current.toggle_star(harness, &model_id);
            if starred && rail.get_untracked() == RailFilter::Starred {
                hi_index.set(0);
            }
        });
    });

    let row_signals = ModelRowSignals {
        harnesses,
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
    let has_recent = Memo::new(move |_| !recent_models.with(Vec::is_empty));

    let visible_groups = Memo::new(move |_| {
        let active_rail = rail.get();
        let search = query.get();
        let needle = search.trim().to_lowercase();
        let mut groups = Vec::new();
        for harness in harnesses.get() {
            if active_rail != RailFilter::All
                && active_rail != RailFilter::Starred
                && !matches!(&active_rail, RailFilter::Harness(id) if *id == harness.id)
            {
                continue;
            }
            let is_locked =
                is_harness_locked_in_picker(harness.nonfree, harness.allowed, &harness.id, consent);
            if is_locked {
                if active_rail != RailFilter::Starred && harness_matches_query(&harness, &needle) {
                    groups.push((harness, HarnessGroupState::Locked));
                }
                continue;
            }
            let has_models =
                sections.with(|sec| sec.all.iter().any(|model| model.harness == harness.id));
            if has_models {
                groups.push((harness, HarnessGroupState::Models));
                continue;
            }
            let is_discovering = harness.nonfree
                && active_rail != RailFilter::Starred
                && harness_matches_query(&harness, &needle)
                && catalog.with(|cat| {
                    cat.as_ref()
                        .is_some_and(|item| item.discovering_harnesses.contains(&harness.id))
                });
            if is_discovering {
                groups.push((harness, HarnessGroupState::Discovering));
            }
        }
        groups
    });

    let is_empty = Memo::new(move |_| visible_groups.with(Vec::is_empty));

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
                            harness_id=model.harness
                            model_id=model.id
                            in_recent=true
                            signals=row_signals
                        />
                    </For>
                </Show>

                <For
                    each=move || visible_groups.get()
                    key=|(harness, state)| (harness.id.clone(), *state)
                    let:group
                >
                    {
                        let (harness, state) = group;
                        let hid = harness.id;
                        let hid_first = hid.clone();
                        let is_first = Memo::new(move |_| {
                            !has_recent.get()
                                && visible_groups.with(|list| {
                                    list.first().is_some_and(|(first, _)| first.id == hid_first)
                                })
                        });
                        let header_class = move || {
                            if is_first.get() {
                                "flex items-center gap-1.5 px-2.5 pt-1 pb-1 text-[12px] font-semibold text-text-muted"
                            } else {
                                "flex items-center gap-1.5 px-2.5 pt-2.5 pb-1 text-[12px] font-semibold text-text-muted"
                            }
                        };
                        let name = harness.display_name;
                        let nonfree = harness.nonfree;

                        match state {
                            HarnessGroupState::Locked => {
                                let vendor = harness.vendor;
                                let allow_title = format!("Allow {name}");
                                view! {
                                    <div class="flex flex-col gap-1">
                                        <div class=header_class>
                                            <span>{name}</span>
                                            <NonFreeChip />
                                        </div>
                                        <button
                                            type="button"
                                            class="w-full px-3 py-2.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] hover:bg-hover hover:shadow-[inset_0_0_0_1px_var(--warn-ring)] text-text-muted hover:text-text-strong flex items-center justify-between gap-3 text-left transition-colors cursor-pointer"
                                            on:click=move |_| {
                                                if let Some(consent_ctx) = consent {
                                                    let unlocked_id = hid.clone();
                                                    consent_ctx.request_unlock(
                                                        hid.clone(),
                                                        Some(Callback::new(move |()| {
                                                            rail.set(RailFilter::Harness(unlocked_id.clone()));
                                                            hi_index.set(0);
                                                            pending_select_harness.set(Some(unlocked_id.clone()));
                                                        })),
                                                    );
                                                }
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
                                                    {vendor.map(|v| view! {
                                                        <span class="text-[11.5px] text-text-muted truncate">{v}</span>
                                                    })}
                                                </span>
                                            </span>
                                            <span class="text-[12px] font-medium text-warn inline-flex items-center gap-1 flex-none">
                                                <span>"Unlock"</span>
                                                <IconChevronRight class="!w-3 !h-3" />
                                            </span>
                                        </button>
                                    </div>
                                }
                                .into_any()
                            }
                            HarnessGroupState::Models => {
                                let group_models = Memo::new(move |_| {
                                    sections.with(|sec| {
                                        sec.all
                                            .iter()
                                            .filter(|model| model.harness == hid)
                                            .cloned()
                                            .collect::<Vec<_>>()
                                    })
                                });
                                view! {
                                    <div class="flex flex-col gap-0.5">
                                        <div class=header_class>
                                            <span>{name}</span>
                                            {nonfree.then(|| view! { <NonFreeChip /> })}
                                        </div>
                                        <For
                                            each=move || group_models.get()
                                            key=|m| m.id.clone()
                                            let:model
                                        >
                                            <ModelPickerRow
                                                harness_id=model.harness
                                                model_id=model.id
                                                in_recent=false
                                                signals=row_signals
                                            />
                                        </For>
                                    </div>
                                }
                                .into_any()
                            }
                            HarnessGroupState::Discovering => view! {
                                <div class="flex flex-col gap-1">
                                    <div class=header_class>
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
                        }
                    }
                </For>
            </Show>
        </div>
    }
}

#[component]
fn ModelPickerRow(
    harness_id: HarnessId,
    model_id: String,
    in_recent: bool,
    signals: ModelRowSignals,
) -> impl IntoView {
    let row_ref = NodeRef::<Div>::new();
    let harness_id = StoredValue::new(harness_id);
    let model_id = StoredValue::new(model_id);

    let live_model = Memo::new(move |_| {
        harness_id.with_value(|hid| {
            model_id.with_value(|id| {
                signals.sections.with(|sec| {
                    let list = if in_recent { &sec.recent } else { &sec.all };
                    list.iter()
                        .find(|item| item.harness == *hid && item.id == *id)
                        .cloned()
                })
            })
        })
    });

    let is_selected = Memo::new(move |_| {
        harness_id.with_value(|hid| {
            signals
                .selected_harness
                .with(|sel| sel.as_ref() == Some(hid))
        }) && model_id.with_value(|id| signals.selected_model_id.with(|sel| sel == id))
    });
    let is_starred = Memo::new(move |_| {
        harness_id.with_value(|hid| {
            model_id.with_value(|id| signals.prefs.with(|p| p.is_starred(hid, id)))
        })
    });
    let is_highlighted = Memo::new(move |_| {
        let active = signals.hi_index.get();
        harness_id.with_value(|hid| {
            model_id.with_value(|id| {
                signals
                    .sections
                    .with(|sec| sec.index_of(in_recent, hid, id) == Some(active))
            })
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

    let harness_label = Memo::new(move |_| {
        harness_id.with_value(|hid| {
            signals.harnesses.with(|list| {
                list.iter()
                    .find(|item| item.id == *hid)
                    .map_or_else(|| hid.as_str().to_owned(), |item| item.display_name.clone())
            })
        })
    });

    view! {
        <div
            node_ref=row_ref
            role="option"
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            class=move || model_row_class(is_selected.get(), is_highlighted.get())
            on:mouseenter=move |_| {
                let idx = harness_id.with_value(|hid| {
                    model_id.with_value(|id| {
                        signals
                            .sections
                            .with_untracked(|sec| sec.index_of(in_recent, hid, id))
                    })
                });
                if let Some(pos) = idx {
                    signals.hi_index.set(pos);
                }
            }
            on:click=move |_| {
                if let Some(current) = live_model.get_untracked() {
                    signals.on_select.run(current);
                }
            }
        >
            <span class="w-4 h-4 flex-none grid place-items-center text-brand-text" aria-hidden="true">
                <Show when=move || is_selected.get()>
                    <IconCheck class="!w-3.5 !h-3.5" />
                </Show>
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <span class="text-[13.5px] font-semibold text-text-strong leading-[1.3] truncate">
                    {move || {
                        live_model
                            .with(|m| m.as_ref().map(|item| item.name.clone()).unwrap_or_default())
                    }}
                </span>
                <span class="text-[12px] text-text-muted leading-[1.3] truncate">
                    {move || {
                        let label = harness_label.get();
                        live_model.with(|m| {
                            match m.as_ref().and_then(|item| item.context.as_deref()) {
                                Some(ctx) => format!("{label} · {ctx} context"),
                                None => label,
                            }
                        })
                    }}
                </span>
            </div>
            <div class="flex items-center gap-1.5 flex-none">
                {move || {
                    live_model
                        .with(|m| m.as_ref().and_then(|item| item.context.clone()))
                        .map(|ctx| {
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
                        })
                }}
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
                        signals
                            .toggle_star
                            .run((harness_id.get_value(), model_id.get_value()));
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

    fn index_of(&self, in_recent: bool, harness: &HarnessId, model_id: &str) -> Option<usize> {
        if in_recent {
            self.recent
                .iter()
                .position(|item| item.harness == *harness && item.id == model_id)
        } else {
            self.all
                .iter()
                .position(|item| item.harness == *harness && item.id == model_id)
                .map(|idx| self.recent.len() + idx)
        }
    }
}

pub(in crate::manager) fn is_harness_locked_in_picker(
    nonfree: bool,
    catalog_allowed: bool,
    harness_id: &HarnessId,
    consent: Option<HarnessConsentCtx>,
) -> bool {
    nonfree
        && consent.map_or(!catalog_allowed, |ctx| {
            if ctx.is_loaded() {
                !ctx.is_allowed(harness_id)
            } else {
                !catalog_allowed
            }
        })
}

fn is_harness_locked_untracked_in_picker(
    nonfree: bool,
    catalog_allowed: bool,
    harness_id: &HarnessId,
    consent_ctx: HarnessConsentCtx,
) -> bool {
    nonfree
        && if consent_ctx.is_loaded_untracked() {
            !consent_ctx.is_allowed_untracked(harness_id)
        } else {
            !catalog_allowed
        }
}

fn resolve_harness_dtos(
    catalog: Option<&ManagerCatalogResponse>,
    consent: Option<HarnessConsentCtx>,
) -> Vec<ManagerHarnessDto> {
    if let Some(cat) = catalog
        && !cat.harnesses.is_empty()
    {
        return cat.harnesses.clone();
    }
    consent.map_or_else(Vec::new, |ctx| {
        ctx.entries()
            .into_iter()
            .map(|entry| ManagerHarnessDto {
                id: entry.harness,
                display_name: entry.display_name,
                short_label: entry.short_label,
                vendor: entry.vendor,
                package_name: entry.package_name,
                accent_css_var: entry.accent_css_var,
                nonfree: entry.nonfree,
                allowed: entry.allowed,
            })
            .collect()
    })
}

fn filter_model_sections(
    catalog: &ManagerCatalogResponse,
    rail: &RailFilter,
    query: &str,
    prefs: &ManagerModelPrefs,
) -> ModelSections {
    let q = query.trim().to_lowercase();
    let mut all: Vec<ManagerModelDto> = catalog
        .models
        .iter()
        .filter(|model| match rail {
            RailFilter::All => true,
            RailFilter::Starred => prefs.is_starred(&model.harness, &model.id),
            RailFilter::Harness(id) => model.harness == *id,
        })
        .filter(|model| {
            if q.is_empty() {
                return true;
            }
            let meta = catalog
                .harnesses
                .iter()
                .find(|harness| harness.id == model.harness);
            model.name.to_lowercase().contains(&q)
                || model.id.to_lowercase().contains(&q)
                || model.harness.as_str().contains(&q)
                || meta.is_some_and(|harness| harness_matches_query(harness, &q))
                || model
                    .context
                    .as_deref()
                    .is_some_and(|ctx| ctx.to_lowercase().contains(&q))
        })
        .cloned()
        .collect();
    all.sort_by_key(|model| {
        catalog
            .harnesses
            .iter()
            .position(|harness| harness.id == model.harness)
            .unwrap_or(catalog.harnesses.len())
    });

    let recent = if q.is_empty() && *rail != RailFilter::Starred {
        prefs
            .recent()
            .iter()
            .filter_map(|recent_key| {
                all.iter()
                    .find(|model| recent_key.matches(&model.harness, &model.id))
                    .cloned()
            })
            .collect()
    } else {
        Vec::new()
    };

    ModelSections { recent, all }
}

fn harness_matches_query(harness: &ManagerHarnessDto, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    harness.display_name.to_lowercase().contains(query)
        || harness.id.as_str().contains(query)
        || harness.short_label.to_lowercase().contains(query)
        || harness
            .vendor
            .as_deref()
            .is_some_and(|vendor| vendor.to_lowercase().contains(query))
}

const fn rail_button_class(selected: bool) -> &'static str {
    if selected {
        "relative w-9 h-9 max-md:w-8 max-md:h-8 rounded-[9px] max-md:rounded-[8px] grid place-items-center bg-surface-hi text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] before:content-[''] before:absolute before:-left-1 before:top-2 before:bottom-2 max-md:before:top-[7px] max-md:before:bottom-[7px] before:w-[2px] before:rounded-[2px] before:bg-brand cursor-pointer transition-colors"
    } else {
        "relative w-9 h-9 max-md:w-8 max-md:h-8 rounded-[9px] max-md:rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
    }
}

fn safe_accent_css_var(raw: &str) -> &str {
    let valid = raw.strip_prefix("--").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    });
    if valid { raw } else { "--border-strong" }
}

const fn harness_tile_class(selected: bool) -> &'static str {
    if selected {
        "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--harness-accent)_20%,transparent)] text-[var(--harness-accent)] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--harness-accent)_38%,transparent)] transition-colors"
    } else {
        "w-7 h-7 max-md:w-6 max-md:h-6 aspect-square rounded-[7px] max-md:rounded-[6px] inline-flex items-center justify-center font-sans text-[9.5px] max-md:text-[8.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--harness-accent)_11%,transparent)] text-[color-mix(in_oklch,var(--harness-accent)_85%,var(--text-strong))] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--harness-accent)_24%,transparent)] transition-colors"
    }
}

#[cfg(test)]
mod tests {
    use super::safe_accent_css_var;

    #[test]
    fn validates_accent_css_custom_properties() {
        assert_eq!(safe_accent_css_var("--brand"), "--brand");
        assert_eq!(safe_accent_css_var("--info"), "--info");
        assert_eq!(safe_accent_css_var("--live"), "--live");
        assert_eq!(safe_accent_css_var("--accent-2"), "--accent-2");
        assert_eq!(safe_accent_css_var("--"), "--border-strong");
        assert_eq!(safe_accent_css_var("brand"), "--border-strong");
        assert_eq!(safe_accent_css_var("--Brand"), "--border-strong");
        assert_eq!(
            safe_accent_css_var("--brand);background:red"),
            "--border-strong"
        );
    }
}
