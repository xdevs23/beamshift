// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, HarnessId, ManagerCatalogResponse,
    ManagerHarnessDto, ManagerModelDto, ReasoningEffortLevel, normalize_custom_model_slug,
};
use leptos::html::{Div, Input};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::client_state::ManagerModelPrefs;
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::icons::{
    IconCheck, IconChevronRight, IconClose, IconLayers, IconLock, IconPlus, IconRefreshCw,
    IconSearch, IconStar,
};
use crate::manager::discovery_status::{
    ModelDiscoveryStatusCard, ModelDiscoveryStatusStrip, format_discovery_detail,
    format_discovery_stage_label,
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
            if !event.default_prevented() && event.key() == "Escape" {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EffortDialTone {
    Off,
    Subtle,
    Neutral,
    Info,
    Review,
    Peak,
}

const EFFORT_DIAL_OFF_CLASS: &str = "relative w-[14px] h-[14px] rounded-full flex-none bg-transparent border-[1.5px] border-dashed border-bar-track";
const EFFORT_DIAL_ACTIVE_BASE: &str = "relative w-[14px] h-[14px] rounded-full flex-none bg-[conic-gradient(from_0deg,var(--dial-color,var(--text))_calc(var(--dial-pct,0)*1%),var(--bar-track)_0)] [-webkit-mask:radial-gradient(farthest-side,transparent_calc(100%_-_2.3px),#000_calc(100%_-_2.1px))] [mask:radial-gradient(farthest-side,transparent_calc(100%_-_2.3px),#000_calc(100%_-_2.1px))]";

impl EffortDialTone {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Subtle => "subtle",
            Self::Neutral => "neutral",
            Self::Info => "info",
            Self::Review => "review",
            Self::Peak => "peak",
        }
    }

    const fn color_var_class(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Subtle => Some("[--dial-color:var(--text-muted)]"),
            Self::Neutral => Some("[--dial-color:var(--text)]"),
            Self::Info => Some("[--dial-color:var(--info)]"),
            Self::Review => Some("[--dial-color:var(--review)]"),
            Self::Peak => Some("[--dial-color:var(--warn)]"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffortDialSpec {
    pub fill_pct: u8,
    pub tone: EffortDialTone,
}

#[must_use]
pub(crate) fn effort_dial_spec(
    effort: ReasoningEffortLevel,
    supported_efforts: &[ReasoningEffortLevel],
) -> EffortDialSpec {
    if effort == ReasoningEffortLevel::None {
        return EffortDialSpec {
            fill_pct: 0,
            tone: EffortDialTone::Off,
        };
    }
    if effort == ReasoningEffortLevel::Unknown {
        return EffortDialSpec {
            fill_pct: 50,
            tone: EffortDialTone::Subtle,
        };
    }

    let mut active_levels: Vec<ReasoningEffortLevel> = supported_efforts
        .iter()
        .copied()
        .filter(|level| {
            !matches!(
                level,
                ReasoningEffortLevel::None | ReasoningEffortLevel::Unknown
            )
        })
        .collect();
    active_levels.sort_by_key(|level| level.rank());
    active_levels.dedup();

    let is_binary_toggle =
        active_levels.len() == 1 && supported_efforts.contains(&ReasoningEffortLevel::None);

    let fill_pct = active_levels
        .iter()
        .position(|&candidate| candidate == effort)
        .map_or_else(
            || {
                let rank = usize::from(effort.rank());
                u8::try_from(((rank * 100) + 3) / 6).unwrap_or(100)
            },
            |idx| {
                let total = active_levels.len();
                let step = idx + 1;
                u8::try_from(((step * 100) + (total / 2)) / total).unwrap_or(100)
            },
        )
        .clamp(1, 100);

    let tone = if is_binary_toggle {
        EffortDialTone::Info
    } else {
        match effort {
            ReasoningEffortLevel::None => EffortDialTone::Off,
            ReasoningEffortLevel::Unknown
            | ReasoningEffortLevel::Minimal
            | ReasoningEffortLevel::Low => EffortDialTone::Subtle,
            ReasoningEffortLevel::Medium => EffortDialTone::Neutral,
            ReasoningEffortLevel::High => EffortDialTone::Info,
            ReasoningEffortLevel::XHigh => EffortDialTone::Review,
            ReasoningEffortLevel::Maximum => EffortDialTone::Peak,
        }
    };

    EffortDialSpec { fill_pct, tone }
}

#[component]
pub fn EffortMeter(spec: EffortDialSpec) -> impl IntoView {
    let style = format!("--dial-pct: {};", spec.fill_pct);
    let class = match spec.tone.color_var_class() {
        Some(color_cls) => format!("{EFFORT_DIAL_ACTIVE_BASE} {color_cls}"),
        None => EFFORT_DIAL_OFF_CLASS.to_owned(),
    };
    view! {
        <span
            class=class
            data-tone=spec.tone.as_str()
            style=style
            aria-hidden="true"
        ></span>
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

#[derive(Clone, Copy)]
pub struct PinnedSameOption {
    pub selected: Signal<bool>,
    pub disabled: Signal<bool>,
    pub on_select: Callback<()>,
}

const DEFAULT_MODEL_PICKER_PLACEMENT: &str = "absolute bottom-[calc(100%+8px)] left-0 max-md:left-0 max-md:right-0 max-md:w-full w-[min(444px,calc(100vw-32px))] max-h-[380px] max-md:max-h-[356px] z-[60]";
const MODEL_PICKER_SURFACE: &str = "flex flex-row overflow-hidden rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_22px_54px_-18px_var(--shade)] motion-safe:animate-rise";

const DEFAULT_EFFORT_PICKER_PLACEMENT: &str = "absolute bottom-[calc(100%+8px)] left-0 max-md:left-0 max-md:right-0 max-md:w-full w-[min(296px,calc(100vw-32px))] z-[60]";
const EFFORT_PICKER_SURFACE: &str = "flex flex-col overflow-hidden rounded-[14px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_22px_54px_-18px_var(--shade)] outline-none motion-safe:animate-rise";

#[derive(Clone, Copy)]
struct ModelPickerSectionInputs {
    catalog: Signal<Option<ManagerCatalogResponse>>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    consent: Option<HarnessConsentCtx>,
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    prefs: RwSignal<ManagerModelPrefs>,
    allow_custom_slug: bool,
    pinned_same_option: Option<PinnedSameOption>,
    show_pinned_same: Memo<bool>,
    used_models: Option<Signal<Vec<(HarnessId, String)>>>,
}

fn attach_guarded_picker_escape(consent: Option<HarnessConsentCtx>, on_close: Callback<()>) {
    attach_window_escape(Callback::new(move |()| {
        if consent.is_some_and(|ctx| ctx.is_unlock_open()) {
            return;
        }
        on_close.run(());
    }));
}

fn build_model_picker_sections(inputs: ModelPickerSectionInputs) -> Memo<ModelSections> {
    let ModelPickerSectionInputs {
        catalog,
        harnesses,
        consent,
        rail,
        query,
        prefs,
        allow_custom_slug,
        pinned_same_option,
        show_pinned_same,
        used_models,
    } = inputs;
    Memo::new(move |_| {
        let search = query.get();
        let active_rail = rail.get();
        let current_prefs = prefs.get();
        let available_harnesses = harnesses.get();
        let unlocked = unlocked_harness_ids(&available_harnesses, consent);
        let excluded = used_models.map_or_else(Vec::new, |sig| sig.get());
        let pinned_selectable =
            show_pinned_same.get() && pinned_same_option.is_some_and(|opt| !opt.disabled.get());
        let options = ModelFilterOptions {
            allow_custom_slug,
            pinned_same_selectable: pinned_selectable,
            used_models: &excluded,
        };
        catalog.with(|cat| {
            filter_model_sections(
                cat.as_ref(),
                &active_rail,
                &unlocked,
                &search,
                &current_prefs,
                options,
            )
        })
    })
}

#[derive(Clone, Copy)]
struct ModelPickerState {
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    search_ref: NodeRef<Input>,
    consent: Option<HarnessConsentCtx>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    catalog_has_models: Memo<bool>,
    show_pinned_same: Memo<bool>,
    sections: Memo<ModelSections>,
    visible_groups: Memo<Vec<(ManagerHarnessDto, HarnessGroupState)>>,
}

fn init_model_picker_state(
    catalog: Signal<Option<ManagerCatalogResponse>>,
    prefs: RwSignal<ManagerModelPrefs>,
    allow_custom_slug: bool,
    pinned_same_option: Option<PinnedSameOption>,
    used_models: Option<Signal<Vec<(HarnessId, String)>>>,
    on_close: Callback<()>,
) -> ModelPickerState {
    let rail = RwSignal::new(RailFilter::All);
    let query = RwSignal::new(String::new());
    let hi_index = RwSignal::new(0_usize);
    let keyboard_scroll_tick = RwSignal::new(0_u64);
    let search_ref = NodeRef::<Input>::new();
    let consent = use_context::<HarnessConsentCtx>();
    attach_guarded_picker_escape(consent, on_close);

    let harnesses =
        Memo::new(move |_| catalog.with(|cat| resolve_harness_dtos(cat.as_ref(), consent)));
    let catalog_has_models = Memo::new(move |_| {
        catalog.with(|cat| cat.as_ref().is_some_and(|item| !item.models.is_empty()))
    });
    let show_pinned_same = Memo::new(move |_| {
        pinned_same_option.is_some() && pinned_same_matches_filter(&rail.get(), &query.get())
    });
    let sections = build_model_picker_sections(ModelPickerSectionInputs {
        catalog,
        harnesses,
        consent,
        rail,
        query,
        prefs,
        allow_custom_slug,
        pinned_same_option,
        show_pinned_same,
        used_models,
    });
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
            let is_discovering = active_rail != RailFilter::Starred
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
    wire_model_picker_effects(search_ref, consent, rail, hi_index, sections);
    ModelPickerState {
        rail,
        query,
        hi_index,
        keyboard_scroll_tick,
        search_ref,
        consent,
        harnesses,
        catalog_has_models,
        show_pinned_same,
        sections,
        visible_groups,
    }
}

#[component]
fn ModelPickerDiscoveryBanner(
    catalog: Signal<Option<ManagerCatalogResponse>>,
    catalog_refreshing: Signal<bool>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    visible_groups: Memo<Vec<(ManagerHarnessDto, HarnessGroupState)>>,
    rail: RwSignal<RailFilter>,
) -> impl IntoView {
    let show_strip = Memo::new(move |_| {
        let has_discovering_group = visible_groups.with(|groups| {
            groups
                .iter()
                .any(|(_, group_state)| *group_state == HarnessGroupState::Discovering)
        });
        if has_discovering_group {
            return false;
        }
        catalog_refreshing.get()
            || catalog.with(|cat| {
                cat.as_ref().is_some_and(|item| {
                    !item.discovering_harnesses.is_empty() || !item.discovery_statuses.is_empty()
                })
            })
    });
    let status = Memo::new(move |_| {
        let active_rail = rail.get();
        catalog.with(|cat| {
            let item = cat.as_ref()?;
            if let RailFilter::Harness(ref hid) = active_rail
                && let Some(found) = item.discovery_status_for(hid)
            {
                return Some(found.clone());
            }
            item.active_discovery_status().cloned()
        })
    });
    let label = Signal::derive(move || {
        let active_rail = rail.get();
        let target_harness = match active_rail {
            RailFilter::Harness(ref hid) => Some(hid),
            RailFilter::All | RailFilter::Starred => None,
        };
        status.with(|current| {
            format_discovery_stage_label(current.as_ref(), target_harness, |id| {
                picker_harness_display_name(harnesses, id)
            })
        })
    });
    let detail =
        Signal::derive(move || status.with(|current| format_discovery_detail(current.as_ref())));
    let progress_bps = Signal::derive(move || {
        status.with(|current| current.as_ref().and_then(|item| item.progress_bps))
    });

    view! {
        <Show when=move || show_strip.get()>
            <ModelDiscoveryStatusStrip
                label=label
                detail=detail
                progress_bps=progress_bps
            />
        </Show>
    }
}

#[component]
pub fn ModelPickerPopover(
    #[prop(into)] catalog: Signal<Option<ManagerCatalogResponse>>,
    #[prop(into)] catalog_refreshing: Signal<bool>,
    #[prop(into)] selected_harness: Signal<Option<HarnessId>>,
    #[prop(into)] selected_model_id: Signal<String>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    prefs: RwSignal<ManagerModelPrefs>,
    on_select: Callback<ManagerModelDto>,
    on_refresh: Callback<()>,
    on_close: Callback<()>,
    #[prop(optional, into)] placement_class: Option<Signal<String>>,
    #[prop(default = true)] allow_custom_slug: bool,
    #[prop(default = None)] pinned_same_option: Option<PinnedSameOption>,
    #[prop(optional, into)] used_models: Option<Signal<Vec<(HarnessId, String)>>>,
    #[prop(optional)] container_ref: Option<NodeRef<Div>>,
) -> impl IntoView {
    let popover_div_ref = container_ref.unwrap_or_default();
    let state = init_model_picker_state(
        catalog,
        prefs,
        allow_custom_slug,
        pinned_same_option,
        used_models,
        on_close,
    );
    let pinned_same_select = pinned_same_option.map(|opt| opt.on_select);
    let container_class = move || {
        let placement = placement_class.map_or_else(
            || DEFAULT_MODEL_PICKER_PLACEMENT.to_owned(),
            |sig| sig.get(),
        );
        format!("{placement} {MODEL_PICKER_SURFACE}")
    };
    let on_keydown = move |event: KeyboardEvent| {
        if !state.consent.is_some_and(|ctx| ctx.is_unlock_open()) {
            handle_model_picker_keydown(
                &event,
                state.sections,
                state.hi_index,
                state.keyboard_scroll_tick,
                on_select,
                pinned_same_select,
                on_close,
            );
        }
    };

    view! {
        <div
            node_ref=popover_div_ref
            class=container_class
            role="dialog"
            aria-label="Model picker"
            on:click=move |event| event.stop_propagation()
            on:keydown=on_keydown
        >
            <ModelPickerRail
                harnesses=state.harnesses
                rail=state.rail
                hi_index=state.hi_index
                search_ref=state.search_ref
                pending_select_harness=pending_select_harness
                consent=state.consent
            />
            <div class="flex-1 min-w-0 flex flex-col min-h-0">
                <ModelPickerSearch
                    catalog=catalog
                    search_ref=state.search_ref
                    rail=state.rail
                    query=state.query
                    hi_index=state.hi_index
                    catalog_refreshing=catalog_refreshing
                    allow_custom_slug=allow_custom_slug
                    on_refresh=on_refresh
                />
                <ModelPickerDiscoveryBanner
                    catalog=catalog
                    catalog_refreshing=catalog_refreshing
                    harnesses=state.harnesses
                    visible_groups=state.visible_groups
                    rail=state.rail
                />
                <ModelPickerList
                    catalog=catalog
                    harnesses=state.harnesses
                    visible_groups=state.visible_groups
                    sections=state.sections
                    catalog_has_models=state.catalog_has_models
                    rail=state.rail
                    query=state.query
                    search_ref=state.search_ref
                    selected_harness=selected_harness
                    selected_model_id=selected_model_id
                    pending_select_harness=pending_select_harness
                    prefs=prefs
                    consent=state.consent
                    hi_index=state.hi_index
                    keyboard_scroll_tick=state.keyboard_scroll_tick
                    allow_custom_slug=allow_custom_slug
                    pinned_same_option=pinned_same_option
                    show_pinned_same=state.show_pinned_same
                    on_select=on_select
                />
                <ModelPickerMatchCount
                    query=state.query
                    sections=state.sections
                    show_pinned_same=state.show_pinned_same
                />
            </div>
        </div>
    }
}

fn match_count_label(count: usize, has_custom: bool) -> String {
    if count == 0 && has_custom {
        return String::from("Press Enter to use custom model");
    }
    let base = if count == 1 {
        String::from("1 match")
    } else {
        format!("{count} matches")
    };
    if has_custom {
        format!("{base} · custom slug available")
    } else {
        base
    }
}

#[component]
fn ModelPickerMatchCount(
    query: RwSignal<String>,
    sections: Memo<ModelSections>,
    show_pinned_same: Memo<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || !query.with(|q| q.trim().is_empty())>
            <div
                class="flex-none px-3.5 py-2 border-t border-divider text-[11.5px] font-medium text-text-muted tabular-nums"
                aria-live="polite"
            >
                {move || {
                    let (count, has_custom) = sections.with(|sec| {
                        (
                            sec.all.len() + usize::from(show_pinned_same.get()),
                            sec.custom.is_some(),
                        )
                    });
                    match_count_label(count, has_custom)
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
    pinned_same_select: Option<Callback<()>>,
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
            match sections.with_untracked(|sec| sec.row_at(target)) {
                Some(PickerRowTarget::PinnedSame) => {
                    if let Some(callback) = pinned_same_select {
                        callback.run(());
                    }
                }
                Some(PickerRowTarget::Model(model)) => on_select.run(model),
                None => {}
            }
        }
        _ => {}
    }
}

fn focus_search_input(search_ref: NodeRef<Input>) {
    if let Some(input) = search_ref.try_get_untracked().flatten()
        && let Err(err) = input.focus()
    {
        web_sys::console::warn_2(&"model search focus failed".into(), &err);
    }
}

fn build_unlock_callback(
    unlocked_id: HarnessId,
    rail: RwSignal<RailFilter>,
    hi_index: RwSignal<usize>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    search_ref: NodeRef<Input>,
) -> Callback<()> {
    Callback::new(move |()| {
        rail.set(RailFilter::Harness(unlocked_id.clone()));
        hi_index.set(0);
        pending_select_harness.set(Some(unlocked_id.clone()));
        focus_search_input(search_ref);
    })
}

#[component]
fn ModelPickerRail(
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    rail: RwSignal<RailFilter>,
    hi_index: RwSignal<usize>,
    search_ref: NodeRef<Input>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    consent: Option<HarnessConsentCtx>,
) -> impl IntoView {
    view! {
        <div
            class="w-12 max-[820px]:w-14 [@media(pointer:coarse)]:w-14 flex-none py-2.5 max-[820px]:py-2 px-1.5 border-r border-divider flex flex-col items-center gap-1 overflow-y-auto"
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
                    focus_search_input(search_ref);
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
                    focus_search_input(search_ref);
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
                                    let on_allowed = build_unlock_callback(
                                        hid_click.clone(),
                                        rail,
                                        hi_index,
                                        pending_select_harness,
                                        search_ref,
                                    );
                                    consent_ctx.request_unlock(hid_click.clone(), Some(on_allowed));
                                    return;
                                }
                                rail.set(RailFilter::Harness(hid_click.clone()));
                                hi_index.set(0);
                                focus_search_input(search_ref);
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
    catalog: Signal<Option<ManagerCatalogResponse>>,
    search_ref: NodeRef<Input>,
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    hi_index: RwSignal<usize>,
    catalog_refreshing: Signal<bool>,
    allow_custom_slug: bool,
    on_refresh: Callback<()>,
) -> impl IntoView {
    let allowlist_enforced = Memo::new(move |_| {
        catalog.with(|cat| cat.as_ref().is_some_and(|item| item.enforce_allowlist))
    });
    view! {
        <div class="flex-none flex items-center gap-2 max-[820px]:gap-1 [@media(pointer:coarse)]:gap-1 px-3.5 py-2.5 max-[820px]:px-2.5 max-[820px]:py-1 [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:py-1 border-b border-divider text-text-muted focus-within:text-text-strong transition-colors">
            <IconSearch class="!w-3.5 !h-3.5 flex-none" />
            <input
                node_ref=search_ref
                type="text"
                autocomplete="off"
                aria-label="Filter models"
                placeholder=move || {
                    if allow_custom_slug
                        && !allowlist_enforced.get()
                        && rail.with(|active| matches!(active, RailFilter::Harness(_)))
                    {
                        "Filter or enter model slug…"
                    } else {
                        "Filter models…"
                    }
                }
                class="flex-1 min-w-0 bg-transparent border-0 outline-none text-[13.5px] max-[820px]:text-[16px] [@media(pointer:coarse)]:text-[16px] max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 leading-[1.4] text-text-strong placeholder:text-text-muted"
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
                    class="w-[22px] h-[22px] max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors"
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
                class="w-[24px] h-[24px] max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong disabled:opacity-50 disabled:cursor-default flex-none cursor-pointer transition-colors"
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
    selected_harness: Signal<Option<HarnessId>>,
    selected_model_id: Signal<String>,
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

fn picker_harness_display_name(harnesses: Memo<Vec<ManagerHarnessDto>>, id: &HarnessId) -> String {
    harnesses.with(|list| {
        list.iter()
            .find(|item| item.id == *id)
            .map_or_else(|| id.as_str().to_owned(), |item| item.display_name.clone())
    })
}

#[component]
fn ModelPickerList(
    catalog: Signal<Option<ManagerCatalogResponse>>,
    harnesses: Memo<Vec<ManagerHarnessDto>>,
    visible_groups: Memo<Vec<(ManagerHarnessDto, HarnessGroupState)>>,
    sections: Memo<ModelSections>,
    catalog_has_models: Memo<bool>,
    rail: RwSignal<RailFilter>,
    query: RwSignal<String>,
    search_ref: NodeRef<Input>,
    selected_harness: Signal<Option<HarnessId>>,
    selected_model_id: Signal<String>,
    pending_select_harness: RwSignal<Option<HarnessId>>,
    prefs: RwSignal<ManagerModelPrefs>,
    consent: Option<HarnessConsentCtx>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    allow_custom_slug: bool,
    pinned_same_option: Option<PinnedSameOption>,
    show_pinned_same: Memo<bool>,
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

    let custom_model = Memo::new(move |_| sections.with(|sec| sec.custom.clone()));
    let has_above_custom = Memo::new(move |_| {
        show_pinned_same.get() || has_recent.get() || !visible_groups.with(Vec::is_empty)
    });
    let has_below_pinned = Memo::new(move |_| {
        has_recent.get()
            || !visible_groups.with(Vec::is_empty)
            || custom_model.with(Option::is_some)
    });
    let is_empty = Memo::new(move |_| !show_pinned_same.get() && !has_below_pinned.get());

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
                        let allowlist_empty = catalog.with(|cat| {
                            cat.as_ref()
                                .is_some_and(|item| item.enforce_allowlist && item.models.is_empty())
                        });
                        let all_disabled = catalog.with(|cat| {
                            cat.as_ref().is_some_and(|item| {
                                item.models.is_empty() && !item.disabled_models.is_empty()
                            })
                        });
                        if allowlist_empty {
                            "No models are enabled under the current Models allowlist policy"
                        } else if all_disabled {
                            "All discovered models are currently hidden in Settings > Models"
                        } else if !catalog_has_models.get() {
                            "No models discovered yet"
                        } else if rail.get() == RailFilter::Starred
                            && query.with(|q| q.trim().is_empty())
                        {
                            "No starred models"
                        } else {
                            "No matching models"
                        }
                    };
                    let show_custom_hint = move || {
                        allow_custom_slug
                            && !catalog
                                .with(|cat| cat.as_ref().is_some_and(|item| item.enforce_allowlist))
                            && matches!(rail.get(), RailFilter::All | RailFilter::Starred)
                            && query.with(|q| normalize_custom_model_slug(q).is_some())
                    };
                    view! {
                        <div class="py-6 px-3 text-center text-[12.5px] text-text-muted">
                            <div>{empty_text}</div>
                            <Show when=show_custom_hint>
                                <p class="mt-1.5 text-[11.5px] text-text-muted/80">
                                    "Pick a harness on the left to use a custom model slug"
                                </p>
                            </Show>
                        </div>
                    }
                }
            >
                {pinned_same_option.map(|option| {
                    view! {
                        <Show when=move || show_pinned_same.get()>
                            <PinnedSamePickerRow
                                option=option
                                has_below=has_below_pinned
                                sections=sections
                                hi_index=hi_index
                                keyboard_scroll_tick=keyboard_scroll_tick
                                list_ref=list_ref
                            />
                        </Show>
                    }
                })}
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
                            !show_pinned_same.get()
                                && !has_recent.get()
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
                                                    let on_allowed = build_unlock_callback(
                                                        hid.clone(),
                                                        rail,
                                                        hi_index,
                                                        pending_select_harness,
                                                        search_ref,
                                                    );
                                                    consent_ctx
                                                        .request_unlock(hid.clone(), Some(on_allowed));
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
                            HarnessGroupState::Discovering => {
                                let hid_status = hid.clone();
                                let group_status = Memo::new(move |_| {
                                    catalog.with(|cat| {
                                        cat.as_ref()
                                            .and_then(|item| item.discovery_status_for(&hid_status))
                                            .cloned()
                                    })
                                });
                                let hid_label = hid;
                                let label = Signal::derive(move || {
                                    group_status.with(|status| {
                                        format_discovery_stage_label(
                                            status.as_ref(),
                                            Some(&hid_label),
                                            |id| picker_harness_display_name(harnesses, id),
                                        )
                                    })
                                });
                                let detail = Signal::derive(move || {
                                    group_status
                                        .with(|status| format_discovery_detail(status.as_ref()))
                                });
                                let progress_bps = Signal::derive(move || {
                                    group_status.with(|status| {
                                        status.as_ref().and_then(|item| item.progress_bps)
                                    })
                                });
                                view! {
                                    <div class="flex flex-col gap-1">
                                        <div class=header_class>
                                            <span>{name}</span>
                                            {nonfree.then(|| view! { <NonFreeChip /> })}
                                        </div>
                                        <ModelDiscoveryStatusCard
                                            label=label
                                            detail=detail
                                            progress_bps=progress_bps
                                        />
                                    </div>
                                }
                                .into_any()
                            }
                        }
                    }
                </For>

                <Show when=move || custom_model.with(Option::is_some)>
                    <CustomModelPickerRow
                        custom_model=custom_model
                        has_above_content=has_above_custom
                        signals=row_signals
                    />
                </Show>
            </Show>
        </div>
    }
}

#[component]
fn PinnedSamePickerRow(
    option: PinnedSameOption,
    has_below: Memo<bool>,
    sections: Memo<ModelSections>,
    hi_index: RwSignal<usize>,
    keyboard_scroll_tick: RwSignal<u64>,
    list_ref: NodeRef<Div>,
) -> impl IntoView {
    let row_ref = NodeRef::<Div>::new();
    let is_highlighted = Memo::new(move |_| {
        let active = hi_index.get();
        sections.with(ModelSections::pinned_same_index) == Some(active)
    });

    let scroll_watch = Effect::new(move |_| {
        let tick = keyboard_scroll_tick.get();
        if tick > 0
            && is_highlighted.get_untracked()
            && let (Some(row), Some(list)) = (row_ref.get_untracked(), list_ref.get_untracked())
        {
            scroll_row_within_container(row.as_ref(), list.as_ref());
        }
    });
    on_cleanup(move || scroll_watch.stop());

    view! {
        <div class="flex flex-col gap-0.5">
            <div
                node_ref=row_ref
                role="option"
                aria-selected=move || if option.selected.get() { "true" } else { "false" }
                aria-disabled=move || if option.disabled.get() { "true" } else { "false" }
                class=move || {
                    if option.disabled.get() {
                        MODEL_ROW_DISABLED_CLASS
                    } else {
                        model_row_class(option.selected.get(), is_highlighted.get())
                    }
                }
                on:mouseenter=move |_| {
                    if !option.disabled.get_untracked()
                        && let Some(pos) = sections.with_untracked(ModelSections::pinned_same_index)
                    {
                        hi_index.set(pos);
                    }
                }
                on:click=move |_| {
                    if !option.disabled.get_untracked() {
                        option.on_select.run(());
                    }
                }
            >
                <span class="w-4 h-4 flex-none grid place-items-center text-brand-text" aria-hidden="true">
                    <Show when=move || option.selected.get()>
                        <IconCheck class="!w-3.5 !h-3.5" />
                    </Show>
                </span>
                <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                    <span class="text-[13.5px] font-semibold text-text-strong leading-[1.3] truncate">
                        "Same as conversation"
                    </span>
                    <span class="text-[12px] text-text-muted leading-[1.3] truncate">
                        "Follow active conversation model"
                    </span>
                </div>
                <Show when=move || option.disabled.get()>
                    <span class="text-[11px] font-medium text-text-muted whitespace-nowrap flex-none">
                        "In list"
                    </span>
                </Show>
            </div>
            <Show when=move || has_below.get()>
                <div class="h-px mx-2 my-1 bg-divider flex-none" aria-hidden="true"></div>
            </Show>
        </div>
    }
}

#[component]
fn CustomModelPickerRow(
    custom_model: Memo<Option<ManagerModelDto>>,
    has_above_content: Memo<bool>,
    signals: ModelRowSignals,
) -> impl IntoView {
    let row_ref = NodeRef::<Div>::new();

    let is_selected = Memo::new(move |_| {
        custom_model.with(|m| {
            m.as_ref().is_some_and(|item| {
                signals
                    .selected_harness
                    .with(|sel| sel.as_ref() == Some(&item.harness))
                    && signals.selected_model_id.with(|sel| sel == &item.id)
            })
        })
    });
    let is_highlighted = Memo::new(move |_| {
        let active = signals.hi_index.get();
        signals.sections.with(ModelSections::custom_index) == Some(active)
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
        custom_model.with(|m| {
            let Some(item) = m.as_ref() else {
                return String::new();
            };
            signals.harnesses.with(|list| {
                list.iter()
                    .find(|entry| entry.id == item.harness)
                    .map_or_else(
                        || item.harness.as_str().to_owned(),
                        |entry| entry.display_name.clone(),
                    )
            })
        })
    });

    let header_class = move || {
        if has_above_content.get() {
            "flex items-center gap-1.5 px-2.5 pt-2.5 pb-1 text-[11.5px] font-medium text-text-muted"
        } else {
            "flex items-center gap-1.5 px-2.5 pt-1 pb-1 text-[11.5px] font-medium text-text-muted"
        }
    };

    view! {
        <div class="flex flex-col gap-0.5">
            <div class=header_class>
                <span>"Custom model"</span>
            </div>
            <div
                node_ref=row_ref
                role="option"
                aria-selected=move || if is_selected.get() { "true" } else { "false" }
                class=move || model_row_class(is_selected.get(), is_highlighted.get())
                on:mouseenter=move |_| {
                    if let Some(pos) = signals.sections.with_untracked(ModelSections::custom_index) {
                        signals.hi_index.set(pos);
                    }
                }
                on:click=move |_| {
                    if let Some(current) = custom_model.get_untracked() {
                        signals.on_select.run(current);
                    }
                }
            >
                <span class="w-4 h-4 flex-none grid place-items-center text-brand-text" aria-hidden="true">
                    <Show
                        when=move || is_selected.get()
                        fallback=|| view! { <IconPlus class="!w-3.5 !h-3.5 text-text-muted" /> }
                    >
                        <IconCheck class="!w-3.5 !h-3.5" />
                    </Show>
                </span>
                <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                    <span class="font-mono text-[13px] font-semibold text-text-strong leading-[1.3] truncate">
                        {move || {
                            custom_model.with(|m| {
                                m.as_ref().map(|item| item.id.clone()).unwrap_or_default()
                            })
                        }}
                    </span>
                    <span class="text-[12px] text-text-muted leading-[1.3] truncate">
                        {move || format!("Use exact model on {}", harness_label.get())}
                    </span>
                </div>
                <div class="flex items-center gap-1.5 flex-none">
                    <span class=move || {
                        if is_selected.get() {
                            "h-5 px-1.5 rounded-[6px] bg-surface-hi text-[11px] font-medium text-text inline-flex items-center justify-center whitespace-nowrap flex-none"
                        } else {
                            "h-5 px-1.5 rounded-[6px] bg-hover text-[11px] font-medium text-text-muted inline-flex items-center justify-center whitespace-nowrap flex-none"
                        }
                    }>
                        "Custom"
                    </span>
                    <kbd class="h-5 px-1.5 rounded-[6px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[10.5px] font-medium text-text-muted inline-flex items-center justify-center whitespace-nowrap flex-none">
                        "Enter"
                    </kbd>
                </div>
            </div>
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
    let is_used = Memo::new(move |_| {
        !in_recent
            && harness_id.with_value(|hid| {
                model_id.with_value(|id| signals.sections.with(|sec| sec.is_used(hid, id)))
            })
    });
    let is_highlighted = Memo::new(move |_| {
        if is_used.get() {
            return false;
        }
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
            aria-disabled=move || if is_used.get() { "true" } else { "false" }
            class=move || {
                if is_used.get() {
                    MODEL_ROW_DISABLED_CLASS
                } else {
                    model_row_class(is_selected.get(), is_highlighted.get())
                }
            }
            on:mouseenter=move |_| {
                if is_used.get_untracked() {
                    return;
                }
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
                if !is_used.get_untracked()
                    && let Some(current) = live_model.get_untracked()
                {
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
                            let provider = m.as_ref().and_then(|item| item.provider.as_deref());
                            let context = m.as_ref().and_then(|item| item.context.as_deref());
                            model_row_subtitle(&label, provider, context)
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
                <Show
                    when=move || is_used.get()
                    fallback=move || {
                        view! {
                            <button
                                type="button"
                                aria-pressed=move || if is_starred.get() { "true" } else { "false" }
                                aria-label=move || if is_starred.get() { "Unstar model" } else { "Star model" }
                                title=move || if is_starred.get() { "Unstar model" } else { "Star model" }
                                class=move || model_star_button_class(is_starred.get())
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
                        }
                    }
                >
                    <span class="text-[11px] font-medium text-text-muted whitespace-nowrap flex-none">
                        "In list"
                    </span>
                </Show>
            </div>
        </div>
    }
}

const MODEL_ROW_DISABLED_CLASS: &str = "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 opacity-50 cursor-default transition-colors";

const fn model_star_button_class(starred: bool) -> &'static str {
    if starred {
        "w-[26px] h-[26px] max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-[7px] grid place-items-center text-brand-text hover:bg-hover cursor-pointer transition-colors flex-none"
    } else {
        "w-[26px] h-[26px] max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-[7px] grid place-items-center text-text-muted opacity-35 [@media(hover:none)]:opacity-60 [@media(pointer:coarse)]:opacity-60 group-hover:opacity-100 hover:bg-hover hover:text-text-strong focus-visible:opacity-100 cursor-pointer transition-all flex-none"
    }
}

pub(in crate::manager) fn scroll_row_within_container(row: &HtmlElement, container: &HtmlElement) {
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

pub(in crate::manager) const fn model_row_class(selected: bool, highlighted: bool) -> &'static str {
    if selected {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] cursor-pointer transition-colors"
    } else if highlighted {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 bg-hover cursor-pointer transition-colors"
    } else {
        "group w-full px-2.5 py-2 max-md:px-2 max-md:py-2 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[10px] flex items-center gap-2.5 max-md:gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors"
    }
}

fn model_row_subtitle(
    harness_label: &str,
    provider: Option<&str>,
    context: Option<&str>,
) -> String {
    let mut parts = Vec::with_capacity(3);
    let harness_label = harness_label.trim();
    if !harness_label.is_empty() {
        parts.push(harness_label.to_owned());
    }
    if let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) {
        parts.push(provider.to_owned());
    }
    if let Some(ctx) = context.map(str::trim).filter(|value| !value.is_empty()) {
        parts.push(format!("{ctx} context"));
    }
    parts.join(" · ")
}

fn handle_effort_picker_keydown(
    event: &KeyboardEvent,
    supported_efforts: Signal<Vec<ReasoningEffortLevel>>,
    hi_index: RwSignal<usize>,
    on_select: Callback<ReasoningEffortLevel>,
    on_close: Callback<()>,
) {
    let total = supported_efforts.with_untracked(Vec::len);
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
        "Enter" if total > 0 && !event_target_is_button(event) => {
            event.prevent_default();
            let target = hi_index.get_untracked();
            if let Some(effort) = supported_efforts.with_untracked(|opts| opts.get(target).copied())
            {
                on_select.run(effort);
            }
        }
        _ => {}
    }
}

#[component]
pub fn EffortPickerPopover(
    #[prop(into)] model_name: Signal<String>,
    #[prop(into)] default_effort: Signal<ReasoningEffortLevel>,
    #[prop(into)] supported_efforts: Signal<Vec<ReasoningEffortLevel>>,
    #[prop(into)] selected_effort: Signal<ReasoningEffortLevel>,
    on_select: Callback<ReasoningEffortLevel>,
    on_close: Callback<()>,
    #[prop(optional, into)] placement_class: Option<Signal<String>>,
    #[prop(optional)] container_ref: Option<NodeRef<Div>>,
) -> impl IntoView {
    let popover_div_ref = container_ref.unwrap_or_default();
    let initial_hi = supported_efforts.with_untracked(|efforts| {
        efforts
            .iter()
            .position(|opt| *opt == selected_effort.get_untracked())
            .unwrap_or(0)
    });
    let hi_index = RwSignal::new(initial_hi);

    attach_window_escape(on_close);

    let focus_container = Effect::new(move |_| {
        if let Some(el) = popover_div_ref.get()
            && let Err(err) = el.focus()
        {
            web_sys::console::warn_2(&"effort picker focus failed".into(), &err);
        }
    });
    let clamp_hi = Effect::new(move |_| {
        let total = supported_efforts.with(Vec::len);
        if total == 0 {
            hi_index.set(0);
        } else if hi_index.get_untracked() >= total {
            hi_index.set(total - 1);
        }
    });
    on_cleanup(move || {
        focus_container.stop();
        clamp_hi.stop();
    });

    let on_keydown = move |event: KeyboardEvent| {
        handle_effort_picker_keydown(&event, supported_efforts, hi_index, on_select, on_close);
    };

    view! {
        <div
            node_ref=popover_div_ref
            class=move || {
                let placement = placement_class
                    .map_or_else(|| DEFAULT_EFFORT_PICKER_PLACEMENT.to_owned(), |sig| sig.get());
                format!("{placement} {EFFORT_PICKER_SURFACE}")
            }
            role="dialog"
            aria-label="Reasoning effort"
            tabindex="-1"
            on:click=move |event| event.stop_propagation()
            on:keydown=on_keydown
        >
            <div class="px-3 py-2.5 border-b border-divider text-[12px] font-medium text-text-muted flex items-center gap-1.5 min-w-0">
                <span class="flex-none">"Reasoning effort ·"</span>
                <span class="text-text-strong truncate">{move || model_name.get()}</span>
            </div>
            <div class="p-1.5 flex flex-col gap-[3px] min-h-0 overflow-y-auto" role="menu">
                {move || {
                    let efforts = supported_efforts.get();
                    let default_val = default_effort.get();
                    efforts
                        .iter()
                        .copied()
                        .enumerate()
                        .map(|(idx, effort)| {
                            let spec = effort_dial_spec(effort, &efforts);
                            render_effort_option(
                                idx,
                                effort,
                                spec,
                                effort == default_val,
                                selected_effort,
                                hi_index,
                                on_select,
                            )
                        })
                        .collect_view()
                }}
            </div>
        </div>
    }
}

fn render_effort_option(
    idx: usize,
    effort: ReasoningEffortLevel,
    spec: EffortDialSpec,
    is_default: bool,
    selected_effort: Signal<ReasoningEffortLevel>,
    hi_index: RwSignal<usize>,
    on_select: Callback<ReasoningEffortLevel>,
) -> impl IntoView {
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
            <EffortMeter spec=spec />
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
        "w-full h-9 max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-semibold text-brand-text bg-active shadow-[inset_0_0_0_1px_var(--border-strong)] cursor-pointer transition-colors"
    } else if highlighted {
        "w-full h-9 max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-medium text-text-strong bg-hover cursor-pointer transition-colors"
    } else {
        "w-full h-9 max-[820px]:min-h-11 max-[820px]:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto px-2.5 rounded-[8px] flex items-center gap-2.5 text-[13px] font-medium text-text hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
    }
}

pub(in crate::manager) fn derive_harness_efforts(
    catalog: Option<&ManagerCatalogResponse>,
    harness: &HarnessId,
) -> (ReasoningEffortLevel, Vec<ReasoningEffortLevel>) {
    let harness_models: Vec<&ManagerModelDto> = catalog
        .map(|cat| {
            cat.models
                .iter()
                .filter(|model| model.harness == *harness)
                .collect()
        })
        .unwrap_or_default();

    let mut supported: Vec<ReasoningEffortLevel> = ReasoningEffortLevel::ALL
        .iter()
        .copied()
        .filter(|effort| {
            harness_models
                .iter()
                .any(|model| model.supported_efforts.contains(effort))
        })
        .collect();
    if supported.is_empty() {
        supported = CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec();
    }

    let default_effort = harness_models
        .iter()
        .map(|model| model.default_effort)
        .find(|effort| supported.contains(effort))
        .unwrap_or_else(|| {
            if supported.contains(&CUSTOM_MODEL_DEFAULT_EFFORT) {
                CUSTOM_MODEL_DEFAULT_EFFORT
            } else {
                supported
                    .first()
                    .copied()
                    .unwrap_or(CUSTOM_MODEL_DEFAULT_EFFORT)
            }
        });

    (default_effort, supported)
}

pub(in crate::manager) fn custom_model_dto(
    catalog: Option<&ManagerCatalogResponse>,
    harness: &HarnessId,
    slug: &str,
) -> ManagerModelDto {
    let (default_effort, supported_efforts) = derive_harness_efforts(catalog, harness);
    ManagerModelDto {
        id: slug.to_owned(),
        name: slug.to_owned(),
        harness: harness.clone(),
        provider: None,
        context: None,
        default_effort,
        supported_efforts,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PickerRowTarget {
    PinnedSame,
    Model(ManagerModelDto),
}

#[derive(Debug, Clone, Copy)]
struct ModelFilterOptions<'a> {
    allow_custom_slug: bool,
    pinned_same_selectable: bool,
    used_models: &'a [(HarnessId, String)],
}

impl Default for ModelFilterOptions<'_> {
    fn default() -> Self {
        Self {
            allow_custom_slug: true,
            pinned_same_selectable: false,
            used_models: &[],
        }
    }
}

fn pinned_same_matches_filter(rail: &RailFilter, query: &str) -> bool {
    if *rail != RailFilter::All {
        return false;
    }
    let q = query.trim().to_lowercase();
    q.is_empty()
        || "same as conversation".contains(&q)
        || "follow active conversation model".contains(&q)
}

fn is_model_used(used_models: &[(HarnessId, String)], harness: &HarnessId, model_id: &str) -> bool {
    used_models
        .iter()
        .any(|(used_harness, used_id)| used_harness == harness && used_id == model_id)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModelSections {
    pinned_same_selectable: bool,
    recent: Vec<ManagerModelDto>,
    all: Vec<ManagerModelDto>,
    used_models: Vec<(HarnessId, String)>,
    custom: Option<ManagerModelDto>,
}

impl ModelSections {
    fn pinned_offset(&self) -> usize {
        usize::from(self.pinned_same_selectable)
    }

    fn pinned_same_index(&self) -> Option<usize> {
        self.pinned_same_selectable.then_some(0)
    }

    fn is_used(&self, harness: &HarnessId, model_id: &str) -> bool {
        is_model_used(&self.used_models, harness, model_id)
    }

    fn selectable_all_count(&self) -> usize {
        self.all
            .iter()
            .filter(|model| !self.is_used(&model.harness, &model.id))
            .count()
    }

    fn total_rows(&self) -> usize {
        self.pinned_offset()
            + self.recent.len()
            + self.selectable_all_count()
            + usize::from(self.custom.is_some())
    }

    fn row_at(&self, index: usize) -> Option<PickerRowTarget> {
        if self.pinned_same_selectable && index == 0 {
            return Some(PickerRowTarget::PinnedSame);
        }
        let rem = index - self.pinned_offset();
        if rem < self.recent.len() {
            return self.recent.get(rem).cloned().map(PickerRowTarget::Model);
        }
        let all_rem = rem - self.recent.len();
        if let Some(model) = self
            .all
            .iter()
            .filter(|model| !self.is_used(&model.harness, &model.id))
            .nth(all_rem)
        {
            return Some(PickerRowTarget::Model(model.clone()));
        }
        if all_rem == self.selectable_all_count() {
            self.custom.clone().map(PickerRowTarget::Model)
        } else {
            None
        }
    }

    fn index_of(&self, in_recent: bool, harness: &HarnessId, model_id: &str) -> Option<usize> {
        let offset = self.pinned_offset();
        if in_recent {
            self.recent
                .iter()
                .position(|item| item.harness == *harness && item.id == model_id)
                .map(|idx| offset + idx)
        } else {
            self.all
                .iter()
                .filter(|item| !self.is_used(&item.harness, &item.id))
                .position(|item| item.harness == *harness && item.id == model_id)
                .map(|idx| offset + self.recent.len() + idx)
        }
    }

    fn custom_index(&self) -> Option<usize> {
        self.custom
            .as_ref()
            .map(|_| self.pinned_offset() + self.recent.len() + self.selectable_all_count())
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
                commands: Vec::new(),
            })
            .collect()
    })
}

fn unlocked_harness_ids(
    harnesses: &[ManagerHarnessDto],
    consent: Option<HarnessConsentCtx>,
) -> Vec<HarnessId> {
    harnesses
        .iter()
        .filter(|harness| {
            !is_harness_locked_in_picker(harness.nonfree, harness.allowed, &harness.id, consent)
        })
        .map(|harness| harness.id.clone())
        .collect()
}

fn matches_recent_rail(rail: &RailFilter, harness: &HarnessId) -> bool {
    match rail {
        RailFilter::All => true,
        RailFilter::Starred => false,
        RailFilter::Harness(id) => id == harness,
    }
}

fn resolve_recent_models(
    catalog: Option<&ManagerCatalogResponse>,
    rail: &RailFilter,
    unlocked_harnesses: &[HarnessId],
    all: &[ManagerModelDto],
    prefs: &ManagerModelPrefs,
    options: ModelFilterOptions<'_>,
) -> Vec<ManagerModelDto> {
    let mut resolved: Vec<ManagerModelDto> = Vec::new();
    for recent_key in prefs.recent() {
        if !matches_recent_rail(rail, &recent_key.harness)
            || !unlocked_harnesses.contains(&recent_key.harness)
            || is_model_used(options.used_models, &recent_key.harness, &recent_key.id)
        {
            continue;
        }
        let allow_custom_recent =
            options.allow_custom_slug && !catalog.is_some_and(|cat| cat.enforce_allowlist);
        let candidate = all
            .iter()
            .find(|model| recent_key.matches(&model.harness, &model.id))
            .cloned()
            .or_else(|| {
                if !allow_custom_recent {
                    return None;
                }
                let slug = normalize_custom_model_slug(&recent_key.id)?;
                if catalog.is_some_and(|cat| cat.is_model_disabled(&recent_key.harness, slug)) {
                    return None;
                }
                Some(custom_model_dto(catalog, &recent_key.harness, slug))
            });
        if let Some(model) = candidate
            && !resolved
                .iter()
                .any(|existing| existing.harness == model.harness && existing.id == model.id)
        {
            resolved.push(model);
        }
    }
    resolved
}

fn filter_model_sections(
    catalog: Option<&ManagerCatalogResponse>,
    rail: &RailFilter,
    unlocked_harnesses: &[HarnessId],
    query: &str,
    prefs: &ManagerModelPrefs,
    options: ModelFilterOptions<'_>,
) -> ModelSections {
    let q = query.trim().to_lowercase();
    let mut all: Vec<ManagerModelDto> = catalog
        .map(|cat| {
            cat.models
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
                    let meta = cat
                        .harnesses
                        .iter()
                        .find(|harness| harness.id == model.harness);
                    model.name.to_lowercase().contains(&q)
                        || model.id.to_lowercase().contains(&q)
                        || model.harness.as_str().contains(&q)
                        || model
                            .provider
                            .as_deref()
                            .is_some_and(|provider| provider.to_lowercase().contains(&q))
                        || meta.is_some_and(|harness| harness_matches_query(harness, &q))
                        || model
                            .context
                            .as_deref()
                            .is_some_and(|ctx| ctx.to_lowercase().contains(&q))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if let Some(cat) = catalog {
        all.sort_by_key(|model| {
            cat.harnesses
                .iter()
                .position(|harness| harness.id == model.harness)
                .unwrap_or(cat.harnesses.len())
        });
    }

    let recent = if q.is_empty() && *rail != RailFilter::Starred {
        resolve_recent_models(catalog, rail, unlocked_harnesses, &all, prefs, options)
    } else {
        Vec::new()
    };

    let unlocked_rail_harness = match rail {
        RailFilter::Harness(id) if unlocked_harnesses.contains(id) => Some(id),
        _ => None,
    };

    let allow_custom =
        options.allow_custom_slug && !catalog.is_some_and(|cat| cat.enforce_allowlist);
    let custom = unlocked_rail_harness
        .filter(|_| allow_custom)
        .and_then(|harness_id| {
            let slug = normalize_custom_model_slug(query)?;
            if is_model_used(options.used_models, harness_id, slug)
                || catalog.is_some_and(|cat| cat.is_model_disabled(harness_id, slug))
            {
                return None;
            }
            let exact_exists = catalog.is_some_and(|cat| {
                cat.models
                    .iter()
                    .any(|model| model.harness == *harness_id && model.id == slug)
            }) || recent
                .iter()
                .any(|model| model.harness == *harness_id && model.id == slug);
            (!exact_exists).then(|| custom_model_dto(catalog, harness_id, slug))
        });

    ModelSections {
        pinned_same_selectable: options.pinned_same_selectable,
        recent,
        all,
        used_models: options.used_models.to_vec(),
        custom,
    }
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
        "relative w-9 h-9 max-[820px]:w-11 max-[820px]:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 flex-none rounded-[9px] grid place-items-center bg-surface-hi text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] before:content-[''] before:absolute before:-left-1 before:top-2 before:bottom-2 before:w-[2px] before:rounded-[2px] before:bg-brand cursor-pointer transition-colors"
    } else {
        "relative w-9 h-9 max-[820px]:w-11 max-[820px]:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 flex-none rounded-[9px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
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
        "w-7 h-7 aspect-square rounded-[7px] inline-flex items-center justify-center font-sans text-[9.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--harness-accent)_20%,transparent)] text-[var(--harness-accent)] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--harness-accent)_38%,transparent)] transition-colors"
    } else {
        "w-7 h-7 aspect-square rounded-[7px] inline-flex items-center justify-center font-sans text-[9.5px] font-bold tracking-[-0.01em] leading-none bg-[color-mix(in_oklch,var(--harness-accent)_11%,transparent)] text-[color-mix(in_oklch,var(--harness-accent)_85%,var(--text-strong))] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_color-mix(in_oklch,var(--harness-accent)_24%,transparent)] transition-colors"
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;

    use beamshift_contracts::{
        CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, HarnessId, InvalidHarnessId,
        ManagerCatalogResponse, ManagerHarnessDto, ManagerModelDto, ReasoningEffortLevel,
    };

    use super::{
        ModelFilterOptions, PickerRowTarget, RailFilter, custom_model_dto, filter_model_sections,
        match_count_label, model_row_subtitle, pinned_same_matches_filter, safe_accent_css_var,
    };
    use crate::client_state::ManagerModelPrefs;

    #[derive(Debug)]
    enum PickerTestError {
        InvalidId(InvalidHarnessId),
        Json(serde_json::Error),
    }

    impl fmt::Display for PickerTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for PickerTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::InvalidId(err) => Some(err),
                Self::Json(err) => Some(err),
            }
        }
    }

    impl From<InvalidHarnessId> for PickerTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<serde_json::Error> for PickerTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    fn make_harness(
        id: &HarnessId,
        display_name: &str,
        nonfree: bool,
        allowed: bool,
    ) -> ManagerHarnessDto {
        ManagerHarnessDto {
            id: id.clone(),
            display_name: display_name.to_owned(),
            short_label: display_name.to_owned(),
            vendor: None,
            package_name: String::new(),
            accent_css_var: String::from("--brand"),
            nonfree,
            allowed,
            commands: Vec::new(),
        }
    }

    fn make_model(
        harness: &HarnessId,
        id: &str,
        name: &str,
        default_effort: ReasoningEffortLevel,
        supported_efforts: Vec<ReasoningEffortLevel>,
    ) -> ManagerModelDto {
        ManagerModelDto {
            id: id.to_owned(),
            name: name.to_owned(),
            harness: harness.clone(),
            provider: None,
            context: Some(String::from("200k")),
            default_effort,
            supported_efforts,
        }
    }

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

    #[test]
    fn unlocked_harness_rail_offers_custom_slug_at_row_zero_and_bottom_on_partial_match()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let all_unlocked = vec![cc.clone(), pi.clone()];
        let only_pi_unlocked = vec![pi.clone()];
        let catalog = ManagerCatalogResponse {
            harnesses: vec![
                make_harness(&cc, "Claude Code", true, true),
                make_harness(&pi, "Pi", false, true),
            ],
            models: vec![
                make_model(
                    &cc,
                    "claude-sonnet-4-6",
                    "Claude Sonnet 4.6",
                    ReasoningEffortLevel::High,
                    vec![
                        ReasoningEffortLevel::Low,
                        ReasoningEffortLevel::Medium,
                        ReasoningEffortLevel::High,
                    ],
                ),
                make_model(
                    &cc,
                    "claude-opus-4-6",
                    "Claude Opus 4.6",
                    ReasoningEffortLevel::High,
                    vec![ReasoningEffortLevel::High, ReasoningEffortLevel::Maximum],
                ),
                make_model(
                    &pi,
                    "deepseek/deepseek-v4.1-flash-1214",
                    "DeepSeek Flash",
                    ReasoningEffortLevel::Low,
                    vec![ReasoningEffortLevel::Low],
                ),
            ],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        let prefs = ManagerModelPrefs::default();

        let no_match_sections = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "deepseek/deepseek-v4.1-flash-1214",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(no_match_sections.all.len(), 0);
        assert_eq!(no_match_sections.total_rows(), 1);
        assert_eq!(no_match_sections.custom_index(), Some(0));
        let enter_pick = no_match_sections.row_at(0);
        assert_eq!(
            enter_pick,
            Some(PickerRowTarget::Model(ManagerModelDto {
                id: String::from("deepseek/deepseek-v4.1-flash-1214"),
                name: String::from("deepseek/deepseek-v4.1-flash-1214"),
                harness: cc.clone(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::Maximum,
                ],
            }))
        );
        assert_eq!(
            match_count_label(
                no_match_sections.all.len(),
                no_match_sections.custom.is_some()
            ),
            "Press Enter to use custom model"
        );

        let partial_sections = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "claude-sonnet",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(partial_sections.all.len(), 1);
        assert_eq!(partial_sections.total_rows(), 2);
        assert_eq!(partial_sections.custom_index(), Some(1));
        assert_eq!(
            partial_sections.row_at(0),
            Some(PickerRowTarget::Model(catalog.models[0].clone()))
        );
        assert_eq!(
            partial_sections.row_at(1),
            Some(PickerRowTarget::Model(ManagerModelDto {
                id: String::from("claude-sonnet"),
                name: String::from("claude-sonnet"),
                harness: cc.clone(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::Maximum,
                ],
            }))
        );
        assert_eq!(
            match_count_label(
                partial_sections.all.len(),
                partial_sections.custom.is_some()
            ),
            "1 match · custom slug available"
        );

        let exact_match_sections = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "claude-sonnet-4-6",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(exact_match_sections.all.len(), 1);
        assert_eq!(exact_match_sections.custom, None);
        assert_eq!(exact_match_sections.total_rows(), 1);

        let all_rail_sections = filter_model_sections(
            Some(&catalog),
            &RailFilter::All,
            &all_unlocked,
            "custom/proxy-slug",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(all_rail_sections.custom, None);
        assert_eq!(all_rail_sections.total_rows(), 0);

        let locked_harness_sections = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &only_pi_unlocked,
            "custom/proxy-slug",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(locked_harness_sections.custom, None);
        assert_eq!(locked_harness_sections.total_rows(), 0);

        let empty_catalog_custom = custom_model_dto(None, &cc, "deepseek/deepseek-v4.1-flash-1214");
        assert_eq!(
            empty_catalog_custom.default_effort,
            CUSTOM_MODEL_DEFAULT_EFFORT
        );
        assert_eq!(
            empty_catalog_custom.supported_efforts,
            CUSTOM_MODEL_FALLBACK_EFFORTS
        );
        Ok(())
    }

    #[test]
    fn recent_resolves_custom_slugs_for_unlocked_harnesses_and_omits_locked()
    -> Result<(), PickerTestError> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let catalog = ManagerCatalogResponse {
            harnesses: vec![
                make_harness(&cc, "Claude Code", true, true),
                make_harness(&pi, "Pi", false, true),
            ],
            models: vec![
                make_model(
                    &cc,
                    "claude-sonnet-4-6",
                    "Claude Sonnet 4.6",
                    ReasoningEffortLevel::High,
                    vec![
                        ReasoningEffortLevel::Low,
                        ReasoningEffortLevel::Medium,
                        ReasoningEffortLevel::High,
                    ],
                ),
                make_model(
                    &pi,
                    "pi-default",
                    "Pi Default",
                    ReasoningEffortLevel::Medium,
                    vec![ReasoningEffortLevel::Medium],
                ),
            ],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        let prefs: ManagerModelPrefs = serde_json::from_str(
            r#"{
                "recent": [
                    {"harness": "cc", "id": "deepseek/deepseek-v4.1-flash-1214"},
                    {"harness": "pi", "id": "pi-default"},
                    {"harness": "cc", "id": "--system-prompt"}
                ]
            }"#,
        )?;

        let all_unlocked = vec![cc.clone(), pi.clone()];
        let all_rail = filter_model_sections(
            Some(&catalog),
            &RailFilter::All,
            &all_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(all_rail.recent.len(), 2);
        assert_eq!(
            all_rail.recent[0],
            ManagerModelDto {
                id: String::from("deepseek/deepseek-v4.1-flash-1214"),
                name: String::from("deepseek/deepseek-v4.1-flash-1214"),
                harness: cc.clone(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
            }
        );
        assert_eq!(all_rail.recent[1].id, "pi-default");
        assert_eq!(all_rail.custom, None);
        assert_eq!(
            all_rail.index_of(true, &cc, "deepseek/deepseek-v4.1-flash-1214"),
            Some(0)
        );
        assert_eq!(
            all_rail.row_at(0),
            Some(PickerRowTarget::Model(all_rail.recent[0].clone()))
        );

        let cc_rail = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(cc_rail.recent.len(), 1);
        assert_eq!(cc_rail.recent[0].id, "deepseek/deepseek-v4.1-flash-1214");

        let pi_rail = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(pi.clone()),
            &all_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(pi_rail.recent.len(), 1);
        assert_eq!(pi_rail.recent[0].id, "pi-default");

        let only_pi_unlocked = vec![pi.clone()];
        let locked_cc = filter_model_sections(
            Some(&catalog),
            &RailFilter::All,
            &only_pi_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(locked_cc.recent.len(), 1);
        assert_eq!(locked_cc.recent[0].id, "pi-default");

        let locked_cc_rail = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &only_pi_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert!(locked_cc_rail.recent.is_empty());

        let empty_catalog_recent = filter_model_sections(
            None,
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(empty_catalog_recent.recent.len(), 1);
        assert_eq!(
            empty_catalog_recent.recent[0].default_effort,
            CUSTOM_MODEL_DEFAULT_EFFORT
        );
        assert_eq!(
            empty_catalog_recent.recent[0].supported_efforts,
            CUSTOM_MODEL_FALLBACK_EFFORTS
        );
        assert_eq!(empty_catalog_recent.total_rows(), 1);
        assert_eq!(
            empty_catalog_recent.row_at(0),
            Some(PickerRowTarget::Model(
                empty_catalog_recent.recent[0].clone()
            ))
        );

        let searching_same_slug = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &all_unlocked,
            "deepseek/deepseek-v4.1-flash-1214",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert!(searching_same_slug.recent.is_empty());
        assert_eq!(searching_same_slug.custom_index(), Some(0));
        assert_eq!(searching_same_slug.total_rows(), 1);
        assert_eq!(
            searching_same_slug.row_at(0),
            searching_same_slug
                .custom
                .clone()
                .map(PickerRowTarget::Model)
        );
        Ok(())
    }

    #[test]
    fn model_row_subtitle_formats_harness_provider_and_context() {
        assert_eq!(
            model_row_subtitle("Pi", Some("openrouter"), Some("1M")),
            "Pi · openrouter · 1M context"
        );
        assert_eq!(
            model_row_subtitle("Pi", Some("minimax"), Some("1M")),
            "Pi · minimax · 1M context"
        );
        assert_eq!(
            model_row_subtitle("Pi", Some("openrouter"), None),
            "Pi · openrouter"
        );
        assert_eq!(
            model_row_subtitle("Claude Code", None, Some("200k")),
            "Claude Code · 200k context"
        );
        assert_eq!(model_row_subtitle("Codex", None, None), "Codex");
        assert_eq!(model_row_subtitle("Pi", Some("   "), Some("  ")), "Pi");
    }

    #[test]
    fn filter_model_sections_matches_provider_queries() -> Result<(), InvalidHarnessId> {
        let pi = HarnessId::parse("pi")?;
        let unlocked = vec![pi.clone()];
        let catalog = ManagerCatalogResponse {
            harnesses: vec![make_harness(&pi, "Pi", false, true)],
            models: vec![
                ManagerModelDto {
                    id: String::from("openrouter/minimax/minimax-m2.5"),
                    name: String::from("MiniMax M2.5"),
                    harness: pi.clone(),
                    provider: Some(String::from("openrouter")),
                    context: Some(String::from("1M")),
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![ReasoningEffortLevel::High],
                },
                ManagerModelDto {
                    id: String::from("provider-two/alpha"),
                    name: String::from("Alpha"),
                    harness: pi.clone(),
                    provider: Some(String::from("Gateway")),
                    context: Some(String::from("200k")),
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                },
            ],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        let prefs = ManagerModelPrefs::default();

        let by_provider = filter_model_sections(
            Some(&catalog),
            &RailFilter::All,
            &unlocked,
            "gateway",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(by_provider.all.len(), 1);
        assert_eq!(by_provider.all[0].id, "provider-two/alpha");

        let by_openrouter = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(pi),
            &unlocked,
            "OPENROUTER",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(by_openrouter.all.len(), 1);
        assert_eq!(by_openrouter.all[0].id, "openrouter/minimax/minimax-m2.5");
        Ok(())
    }

    #[test]
    fn allowlist_hides_custom_slug_row_and_absent_recent_fallback() -> Result<(), PickerTestError> {
        use beamshift_contracts::DisabledCatalogModelDto;

        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let unlocked = vec![cc.clone(), pi.clone()];
        let allowlist_catalog = ManagerCatalogResponse {
            harnesses: vec![
                make_harness(&cc, "Claude Code", true, true),
                make_harness(&pi, "Pi", false, true),
            ],
            models: vec![make_model(
                &pi,
                "pi-default",
                "Pi Default",
                ReasoningEffortLevel::Medium,
                vec![ReasoningEffortLevel::Medium],
            )],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: true,
            disabled_models: Vec::new(),
        };
        let prefs: ManagerModelPrefs = serde_json::from_str(
            r#"{
                "recent": [
                    {"harness": "cc", "id": "deepseek/deepseek-v4.1-flash-1214"},
                    {"harness": "pi", "id": "pi-default"}
                ]
            }"#,
        )?;

        let sections = filter_model_sections(
            Some(&allowlist_catalog),
            &RailFilter::Harness(cc.clone()),
            &unlocked,
            "deepseek/deepseek-v4.1-flash-1214",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(sections.custom, None);
        assert_eq!(sections.total_rows(), 0);

        let recent_all = filter_model_sections(
            Some(&allowlist_catalog),
            &RailFilter::All,
            &unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(recent_all.recent.len(), 1);
        assert_eq!(recent_all.recent[0].id, "pi-default");

        let open_disabled_catalog = ManagerCatalogResponse {
            enforce_allowlist: false,
            disabled_models: vec![DisabledCatalogModelDto {
                harness: cc.clone(),
                id: String::from("deepseek/deepseek-v4.1-flash-1214"),
            }],
            ..allowlist_catalog
        };
        let open_disabled_sections = filter_model_sections(
            Some(&open_disabled_catalog),
            &RailFilter::Harness(cc),
            &unlocked,
            "deepseek/deepseek-v4.1-flash-1214",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(open_disabled_sections.custom, None);
        let open_disabled_recent = filter_model_sections(
            Some(&open_disabled_catalog),
            &RailFilter::All,
            &unlocked,
            "",
            &prefs,
            ModelFilterOptions::default(),
        );
        assert_eq!(open_disabled_recent.recent.len(), 1);
        assert_eq!(open_disabled_recent.recent[0].id, "pi-default");
        Ok(())
    }

    #[test]
    fn role_picker_options_disable_custom_slug_mark_used_models_unselectable_and_index_pinned_same()
    -> Result<(), PickerTestError> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let unlocked = vec![cc.clone(), pi.clone()];
        let catalog = ManagerCatalogResponse {
            harnesses: vec![
                make_harness(&cc, "Claude Code", true, true),
                make_harness(&pi, "Pi", false, true),
            ],
            models: vec![
                make_model(
                    &cc,
                    "claude-sonnet-4-6",
                    "Claude Sonnet 4.6",
                    ReasoningEffortLevel::High,
                    vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
                ),
                make_model(
                    &pi,
                    "pi-default",
                    "Pi Default",
                    ReasoningEffortLevel::Medium,
                    vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::Medium],
                ),
            ],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };
        let prefs: ManagerModelPrefs = serde_json::from_str(
            r#"{
                "recent": [
                    {"harness": "cc", "id": "claude-sonnet-4-6"},
                    {"harness": "cc", "id": "custom/proxy-slug"},
                    {"harness": "pi", "id": "pi-default"}
                ]
            }"#,
        )?;
        let used = vec![(cc.clone(), String::from("claude-sonnet-4-6"))];

        let with_pinned = filter_model_sections(
            Some(&catalog),
            &RailFilter::All,
            &unlocked,
            "",
            &prefs,
            ModelFilterOptions {
                allow_custom_slug: false,
                pinned_same_selectable: true,
                used_models: &used,
            },
        );
        assert_eq!(with_pinned.pinned_same_index(), Some(0));
        assert_eq!(with_pinned.row_at(0), Some(PickerRowTarget::PinnedSame));
        assert_eq!(with_pinned.recent.len(), 1);
        assert_eq!(with_pinned.recent[0].id, "pi-default");
        assert_eq!(with_pinned.all.len(), 2);
        assert!(with_pinned.is_used(&cc, "claude-sonnet-4-6"));
        assert!(!with_pinned.is_used(&pi, "pi-default"));
        assert_eq!(with_pinned.index_of(false, &cc, "claude-sonnet-4-6"), None);
        assert_eq!(with_pinned.index_of(true, &pi, "pi-default"), Some(1));
        assert_eq!(with_pinned.index_of(false, &pi, "pi-default"), Some(2));
        assert_eq!(with_pinned.total_rows(), 3);
        assert_eq!(
            with_pinned.row_at(1),
            Some(PickerRowTarget::Model(catalog.models[1].clone()))
        );
        assert_eq!(
            with_pinned.row_at(2),
            Some(PickerRowTarget::Model(catalog.models[1].clone()))
        );
        assert_eq!(with_pinned.row_at(3), None);

        let used_only_rail = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc.clone()),
            &unlocked,
            "",
            &prefs,
            ModelFilterOptions {
                allow_custom_slug: false,
                pinned_same_selectable: false,
                used_models: &used,
            },
        );
        assert_eq!(used_only_rail.all.len(), 1);
        assert_eq!(used_only_rail.all[0].id, "claude-sonnet-4-6");
        assert!(used_only_rail.is_used(&cc, "claude-sonnet-4-6"));
        assert_eq!(used_only_rail.total_rows(), 0);
        assert_eq!(used_only_rail.row_at(0), None);

        let no_custom = filter_model_sections(
            Some(&catalog),
            &RailFilter::Harness(cc),
            &unlocked,
            "custom/proxy-slug",
            &prefs,
            ModelFilterOptions {
                allow_custom_slug: false,
                pinned_same_selectable: false,
                used_models: &used,
            },
        );
        assert_eq!(no_custom.custom, None);
        assert_eq!(no_custom.total_rows(), 0);

        assert!(pinned_same_matches_filter(&RailFilter::All, ""));
        assert!(pinned_same_matches_filter(&RailFilter::All, "CONVERSATION"));
        assert!(!pinned_same_matches_filter(&RailFilter::All, "claude"));
        assert!(!pinned_same_matches_filter(&RailFilter::Starred, ""));
        assert!(!pinned_same_matches_filter(&RailFilter::Harness(pi), ""));
        Ok(())
    }

    #[test]
    fn effort_dial_spec_scales_across_all_levels_subsets_and_binary_toggle() {
        use super::{EffortDialSpec, EffortDialTone, effort_dial_spec};

        let all_seven = [
            ReasoningEffortLevel::None,
            ReasoningEffortLevel::Minimal,
            ReasoningEffortLevel::Low,
            ReasoningEffortLevel::Medium,
            ReasoningEffortLevel::High,
            ReasoningEffortLevel::XHigh,
            ReasoningEffortLevel::Maximum,
        ];
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::None, &all_seven),
            EffortDialSpec {
                fill_pct: 0,
                tone: EffortDialTone::Off,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Minimal, &all_seven),
            EffortDialSpec {
                fill_pct: 17,
                tone: EffortDialTone::Subtle,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Low, &all_seven),
            EffortDialSpec {
                fill_pct: 33,
                tone: EffortDialTone::Subtle,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Medium, &all_seven),
            EffortDialSpec {
                fill_pct: 50,
                tone: EffortDialTone::Neutral,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::High, &all_seven),
            EffortDialSpec {
                fill_pct: 67,
                tone: EffortDialTone::Info,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::XHigh, &all_seven),
            EffortDialSpec {
                fill_pct: 83,
                tone: EffortDialTone::Review,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Maximum, &all_seven),
            EffortDialSpec {
                fill_pct: 100,
                tone: EffortDialTone::Peak,
            }
        );

        let neon = [
            ReasoningEffortLevel::Low,
            ReasoningEffortLevel::Medium,
            ReasoningEffortLevel::High,
            ReasoningEffortLevel::XHigh,
        ];
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Low, &neon).fill_pct,
            25
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Medium, &neon).fill_pct,
            50
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::High, &neon).fill_pct,
            75
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::XHigh, &neon),
            EffortDialSpec {
                fill_pct: 100,
                tone: EffortDialTone::Review,
            }
        );

        let binary_toggle = [ReasoningEffortLevel::None, ReasoningEffortLevel::High];
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::None, &binary_toggle),
            EffortDialSpec {
                fill_pct: 0,
                tone: EffortDialTone::Off,
            }
        );
        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::High, &binary_toggle),
            EffortDialSpec {
                fill_pct: 100,
                tone: EffortDialTone::Info,
            }
        );

        assert_eq!(
            effort_dial_spec(ReasoningEffortLevel::Unknown, &all_seven),
            EffortDialSpec {
                fill_pct: 50,
                tone: EffortDialTone::Subtle,
            }
        );
    }
}
