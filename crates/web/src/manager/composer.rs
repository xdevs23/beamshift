// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    FsBrowseResponse, FsEntryKind, ManagerCatalogResponse, ManagerHarnessId, ManagerModelDto,
    ReasoningEffortLevel,
};
use leptos::html::{Button, Textarea};
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlElement, HtmlTextAreaElement, KeyboardEvent};

use super::{cancel_animation_frame, schedule_animation_frame};

use crate::api;
use crate::client_state::ManagerModelPrefs;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconChevronDown, IconClose, IconCornerUpLeft, IconFileText, IconFolder, IconLoaderCircle,
    IconMic, IconPaperclip, IconQuote, IconSendHorizontal, IconSlidersHorizontal, IconStop,
};
use crate::manager::dictate::{DictatePhase, ManagerDictation, format_elapsed};
use crate::manager::pickers::{
    EffortMeter, EffortPickerPopover, ModelPickerPopover, attach_window_escape, effort_label,
    effort_short_label,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPopover {
    None,
    Attach,
    Model,
    Effort,
}

#[derive(Clone, Copy)]
pub struct ComposerSignals {
    pub project_root: Memo<String>,
    pub catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    pub catalog_refreshing: ReadSignal<bool>,
    pub selected_harness: ReadSignal<ManagerHarnessId>,
    pub selected_model_id: ReadSignal<String>,
    pub selected_effort: ReadSignal<ReasoningEffortLevel>,
    pub pending_select_harness: RwSignal<Option<ManagerHarnessId>>,
    pub model_prefs: RwSignal<ManagerModelPrefs>,
    pub draft_text: RwSignal<String>,
    pub quotes: RwSignal<Vec<String>>,
    pub attached_files: RwSignal<Vec<String>>,
    pub open_popover: RwSignal<ComposerPopover>,
    pub is_running: Memo<bool>,
    pub sending: Memo<bool>,
    pub stopping: ReadSignal<bool>,
}

#[derive(Clone, Copy)]
pub struct ComposerActions {
    pub dictation: ManagerDictation,
    pub select_model: Callback<ManagerModelDto>,
    pub select_effort: Callback<ReasoningEffortLevel>,
    pub refresh_catalog: Callback<()>,
    pub send: Callback<()>,
    pub stop: Callback<()>,
    pub show_toast: Callback<(String, bool)>,
}

#[component]
pub fn ManagerComposer(signals: ComposerSignals, actions: ComposerActions) -> impl IntoView {
    let textarea_ref = NodeRef::<Textarea>::new();
    install_textarea_sync(textarea_ref, signals.draft_text, actions.dictation);

    let active_model = derive_active_model(signals);

    let close_unsupported_effort = Effect::new(move |_| {
        let supports_effort = active_model.with(|m| {
            m.as_ref()
                .is_some_and(|item| !item.supported_efforts.is_empty())
        });
        if !supports_effort && signals.open_popover.get_untracked() == ComposerPopover::Effort {
            signals.open_popover.set(ComposerPopover::None);
        }
    });

    on_cleanup(move || close_unsupported_effort.stop());

    let has_payload = Memo::new(move |_| {
        !signals.draft_text.with(|text| text.trim().is_empty())
            || !signals.quotes.with(Vec::is_empty)
            || !signals.attached_files.with(Vec::is_empty)
    });
    let has_model = Memo::new(move |_| active_model.with(Option::is_some));

    let consent = use_context::<HarnessConsentCtx>();

    let on_keydown = move |event: KeyboardEvent| {
        handle_composer_keydown(
            &event,
            consent,
            signals,
            actions.send,
            has_payload,
            has_model,
        );
    };

    view! {
        <div
            class=move || composer_shell_class(actions.dictation.phase.get().is_active())
            on:click=move |event| event.stop_propagation()
        >
            <ComposerTopStrip quotes=signals.quotes attached_files=signals.attached_files />
            <DictationLiveBanner dictation=actions.dictation draft_text=signals.draft_text />

            <div class="flex flex-col min-w-0">
                <textarea
                    node_ref=textarea_ref
                    rows="1"
                    aria-label="Message to Project Manager"
                    placeholder=move || {
                        if actions.dictation.phase.get().is_active() {
                            "Listening…"
                        } else {
                            "Message the Project Manager…"
                        }
                    }
                    class="block w-full min-h-[46px] max-h-[150px] border-0 outline-none resize-none bg-transparent text-text-strong placeholder:text-text-muted text-[14px] leading-[1.55] px-4 pt-3 pb-2 overflow-y-auto"
                    prop:value=move || signals.draft_text.get()
                    on:input=move |event| {
                        signals.draft_text.set(event_target_value(&event));
                        sync_insert_offset_from_textarea(&textarea_ref, actions.dictation, true);
                    }
                    on:select=move |_| {
                        sync_insert_offset_from_textarea(&textarea_ref, actions.dictation, false);
                    }
                    on:mouseup=move |_| {
                        sync_insert_offset_from_textarea(&textarea_ref, actions.dictation, false);
                    }
                    on:keyup=move |_| {
                        sync_insert_offset_from_textarea(&textarea_ref, actions.dictation, false);
                    }
                    on:keydown=on_keydown
                ></textarea>
            </div>

            <div class="flex items-center justify-between gap-2 max-sm:gap-1.5 px-2.5 pt-1.5 pb-2.5 max-sm:px-2 max-sm:pb-2 min-w-0">
                <ComposerLeftBar
                    signals=signals
                    actions=actions
                    active_model=active_model
                    textarea_ref=textarea_ref
                />
                <ComposerRightBar
                    is_running=signals.is_running
                    has_payload=has_payload
                    has_model=has_model
                    sending=signals.sending
                    stopping=signals.stopping
                    on_send=actions.send
                    on_stop=actions.stop
                />
            </div>
        </div>
    }
}

fn install_textarea_sync(
    textarea_ref: NodeRef<Textarea>,
    draft_text: RwSignal<String>,
    dictation: ManagerDictation,
) {
    let frame_slot = StoredValue::new_local(Option::<AnimationFrameRequestHandle>::None);
    let sync_height = Effect::new(move |_| {
        draft_text.track();
        dictation.pending_caret.track();
        if textarea_ref.get().is_none() {
            return;
        }
        schedule_animation_frame(frame_slot, "composer textarea", move || {
            if let Some(el) = textarea_ref.try_get_untracked().flatten() {
                sync_textarea_layout(&el, dictation);
            }
        });
    });
    on_cleanup(move || {
        sync_height.stop();
        cancel_animation_frame(frame_slot);
    });
}

fn handle_composer_keydown(
    event: &KeyboardEvent,
    consent: Option<HarnessConsentCtx>,
    signals: ComposerSignals,
    send: Callback<()>,
    has_payload: Memo<bool>,
    has_model: Memo<bool>,
) {
    if consent.is_some_and(|ctx| ctx.is_unlock_open()) {
        return;
    }
    if event.key() == "Enter"
        && !event.shift_key()
        && !event.is_composing()
        && !event.ctrl_key()
        && !event.meta_key()
        && !event.alt_key()
    {
        event.prevent_default();
        if has_payload.get_untracked()
            && has_model.get_untracked()
            && !signals.sending.get_untracked()
        {
            send.run(());
        }
    } else if event.key() == "Escape"
        && signals.open_popover.get_untracked() != ComposerPopover::None
    {
        event.prevent_default();
        signals.open_popover.set(ComposerPopover::None);
    }
}

fn derive_active_model(signals: ComposerSignals) -> Memo<Option<ManagerModelDto>> {
    Memo::new(move |_| {
        let wanted_harness = signals.selected_harness.get();
        let wanted_id = signals.selected_model_id.get();
        signals.catalog.with(|cat| {
            cat.as_ref().and_then(|catalog| {
                catalog
                    .models
                    .iter()
                    .find(|model| model.harness == wanted_harness && model.id == wanted_id)
                    .cloned()
            })
        })
    })
}

const fn composer_shell_class(dictating: bool) -> &'static str {
    if dictating {
        "relative w-full rounded-[16px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--danger-ring),0_18px_42px_-20px_var(--shade)] focus-within:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--danger-ring),0_22px_48px_-18px_var(--shade)] transition-shadow flex flex-col"
    } else {
        "relative w-full rounded-[16px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_18px_42px_-20px_var(--shade)] focus-within:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong),0_22px_48px_-18px_var(--shade)] transition-shadow flex flex-col"
    }
}

const fn dictation_phase_announcement(phase: DictatePhase) -> &'static str {
    match phase {
        DictatePhase::Idle => "",
        DictatePhase::Preparing => "Starting dictation…",
        DictatePhase::Listening => "Dictating…",
        DictatePhase::Finishing => "Finishing dictation…",
    }
}

#[component]
fn DictationLiveBanner(dictation: ManagerDictation, draft_text: RwSignal<String>) -> impl IntoView {
    let inserting_mid_draft = Memo::new(move |_| {
        dictation
            .insert_offset
            .get()
            .is_some_and(|offset| draft_text.with(|text| offset < text.encode_utf16().count()))
    });

    view! {
        <span class="sr-only" role="status" aria-live="polite">
            {move || dictation_phase_announcement(dictation.phase.get())}
        </span>
        <Show when=move || dictation.phase.get().is_active()>
            <div class="flex items-center justify-between gap-2 px-3.5 pt-2.5 pb-0 text-[12px]">
                <span class="inline-flex items-center gap-1.5 h-6 px-2 rounded-full bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] font-medium">
                    {move || {
                        let phase = dictation.phase.get();
                        match phase {
                            DictatePhase::Preparing | DictatePhase::Finishing => view! {
                                <IconLoaderCircle class="!w-3 !h-3 animate-spin flex-none" />
                                <span>{dictation_phase_announcement(phase)}</span>
                            }
                            .into_any(),
                            DictatePhase::Listening => view! {
                                <span
                                    class="w-[7px] h-[7px] rounded-full bg-danger flex-none motion-safe:animate-live-pulse"
                                    aria-hidden="true"
                                ></span>
                                <span>{dictation_phase_announcement(phase)}</span>
                                <span class="font-mono text-[11px] font-semibold tabular-nums">
                                    {move || format_elapsed(dictation.elapsed_secs.get())}
                                </span>
                            }
                            .into_any(),
                            DictatePhase::Idle => ().into_any(),
                        }
                    }}
                </span>
                <Show when=move || inserting_mid_draft.get()>
                    <span class="text-[11.5px] text-text-muted">"Inserting at cursor"</span>
                </Show>
            </div>
        </Show>
    }
}

fn sync_textarea_layout(el: &HtmlTextAreaElement, dictation: ManagerDictation) {
    resize_textarea(el);
    if el.value().is_empty() {
        el.set_scroll_top(0);
    }
    if let Some(insert_offset) = dictation.take_pending_caret() {
        sync_dictation_caret(el, insert_offset);
    }
}

fn sync_dictation_caret(el: &HtmlTextAreaElement, insert_offset: usize) {
    let value_utf16_len = el.value().encode_utf16().count();
    let target = insert_offset.min(value_utf16_len);
    if is_textarea_focused(el) {
        set_textarea_caret(el, target);
    }
    if insert_offset >= value_utf16_len {
        el.set_scroll_top(el.scroll_height());
    }
}

fn is_textarea_focused(el: &HtmlTextAreaElement) -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element())
        .is_some_and(|active| {
            let target: &web_sys::Element = el.as_ref();
            active.is_same_node(Some(target))
        })
}

fn read_textarea_caret(el: &HtmlTextAreaElement) -> Option<usize> {
    el.selection_end()
        .ok()
        .flatten()
        .and_then(|pos| usize::try_from(pos).ok())
}

fn focused_textarea_caret(textarea_ref: &NodeRef<Textarea>) -> Option<usize> {
    let el = textarea_ref.try_get_untracked().flatten()?;
    if !is_textarea_focused(&el) {
        return None;
    }
    read_textarea_caret(&el)
}

fn is_textarea_caret_collapsed(el: &HtmlTextAreaElement) -> bool {
    match (el.selection_start(), el.selection_end()) {
        (Ok(start), Ok(end)) => start == end,
        _ => false,
    }
}

fn set_textarea_caret(el: &HtmlTextAreaElement, utf16_offset: usize) {
    if !is_textarea_caret_collapsed(el) {
        return;
    }
    let pos = u32::try_from(utf16_offset).unwrap_or(u32::MAX);
    if let Err(err) = el.set_selection_range(pos, pos) {
        web_sys::console::warn_2(&"textarea caret update failed".into(), &err);
    }
}

fn sync_insert_offset_from_textarea(
    textarea_ref: &NodeRef<Textarea>,
    dictation: ManagerDictation,
    text_changed: bool,
) {
    if !dictation.phase.get_untracked().is_active() {
        return;
    }
    if let Some(el) = textarea_ref.try_get_untracked().flatten()
        && let Some(pos) = read_textarea_caret(&el)
        && (text_changed || dictation.insert_offset.get_untracked() != Some(pos))
    {
        dictation.update_insert_offset(pos);
    }
}

fn resize_textarea(el: &HtmlTextAreaElement) {
    let html_el: &HtmlElement = el.as_ref();
    let style = html_el.style();
    if let Err(err) = style.set_property("height", "auto") {
        web_sys::console::warn_2(&"textarea height reset failed".into(), &err);
    }
    let scroll_height = el.scroll_height().clamp(46, 150);
    if let Err(err) = style.set_property("height", &format!("{scroll_height}px")) {
        web_sys::console::warn_2(&"textarea height update failed".into(), &err);
    }
}

#[component]
fn ComposerTopStrip(
    quotes: RwSignal<Vec<String>>,
    attached_files: RwSignal<Vec<String>>,
) -> impl IntoView {
    view! {
        <Show when=move || !quotes.with(Vec::is_empty) || !attached_files.with(Vec::is_empty)>
            <div class="flex flex-col gap-2 px-3.5 pt-3 pb-0.5">
                <Show when=move || !quotes.with(Vec::is_empty)>
                    <div class="flex flex-col gap-1.5">
                        {move || {
                            quotes
                                .get()
                                .into_iter()
                                .enumerate()
                                .map(|(idx, quote)| {
                                    view! {
                                        <div class="flex items-start gap-2 pl-2.5 pr-1.5 py-1.5 rounded-[8px] bg-hover border-l-2 border-border-strong text-[12.5px] leading-[1.45] text-text-muted">
                                            <IconQuote class="!w-[13px] !h-[13px] mt-0.5 text-text-muted flex-none" />
                                            <span class="flex-1 min-w-0 line-clamp-2 [overflow-wrap:anywhere]">
                                                {quote}
                                            </span>
                                            <button
                                                type="button"
                                                aria-label="Remove quote"
                                                title="Remove quote"
                                                class="w-5 h-5 rounded-[5px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text flex-none cursor-pointer transition-colors"
                                                on:click=move |_| {
                                                    quotes.update(|list| {
                                                        if idx < list.len() {
                                                            drop(list.remove(idx));
                                                        }
                                                    });
                                                }
                                            >
                                                <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                                            </button>
                                        </div>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                </Show>

                <Show when=move || !attached_files.with(Vec::is_empty)>
                    <div class="flex flex-wrap gap-1.5">
                        {move || {
                            attached_files
                                .get()
                                .into_iter()
                                .enumerate()
                                .map(|(idx, path)| {
                                    let label = path.clone();
                                    let remove_label = format!("Remove {path}");
                                    view! {
                                        <span class="h-7 pl-2 pr-1 rounded-[7px] bg-active shadow-[inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] text-text max-w-full min-w-0">
                                            <IconFileText class="!w-[13px] !h-[13px] text-text-muted flex-none" />
                                            <span class="font-mono truncate" title=path>{label}</span>
                                            <button
                                                type="button"
                                                aria-label=remove_label
                                                class="w-5 h-5 rounded-[5px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text flex-none cursor-pointer transition-colors"
                                                on:click=move |_| {
                                                    attached_files.update(|list| {
                                                        if idx < list.len() {
                                                            drop(list.remove(idx));
                                                        }
                                                    });
                                                }
                                            >
                                                <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                                            </button>
                                        </span>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                </Show>
            </div>
        </Show>
    }
}

fn focus_element(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"focus restore failed".into(), &err);
    }
}

fn focus_button_ref(button_ref: &NodeRef<Button>) {
    if let Some(el) = button_ref.try_get_untracked().flatten() {
        focus_element(el.as_ref());
    }
}

fn focus_textarea_ref(textarea_ref: &NodeRef<Textarea>) {
    if let Some(el) = textarea_ref.try_get_untracked().flatten() {
        focus_element(el.as_ref());
    }
}

#[component]
fn ComposerLeftBar(
    signals: ComposerSignals,
    actions: ComposerActions,
    active_model: Memo<Option<ManagerModelDto>>,
    textarea_ref: NodeRef<Textarea>,
) -> impl IntoView {
    let attach_trigger_ref = NodeRef::<Button>::new();
    let toggle_popover = move |target: ComposerPopover| {
        signals.open_popover.update(|current| {
            *current = if *current == target {
                ComposerPopover::None
            } else {
                target
            };
        });
    };

    let on_attach_file = Callback::new(move |rel_path: String| {
        signals.attached_files.update(|files| {
            if !files.iter().any(|existing| existing == &rel_path) {
                files.push(rel_path);
            }
        });
        signals.open_popover.set(ComposerPopover::None);
        focus_textarea_ref(&textarea_ref);
    });

    let close_attach = Callback::new(move |()| {
        signals.open_popover.set(ComposerPopover::None);
        focus_button_ref(&attach_trigger_ref);
    });

    let has_efforts = Memo::new(move |_| {
        active_model.with(|m| {
            m.as_ref()
                .is_some_and(|item| !item.supported_efforts.is_empty())
        })
    });

    view! {
        <div class="flex items-center gap-1.5 max-sm:gap-1 min-w-0 flex-1">
            <div class="relative max-sm:static inline-flex flex-none">
                <button
                    node_ref=attach_trigger_ref
                    type="button"
                    aria-haspopup="dialog"
                    aria-expanded=move || if signals.open_popover.get() == ComposerPopover::Attach { "true" } else { "false" }
                    aria-label="Attach project file"
                    title="Attach project file"
                    class=move || icon_trigger_class(signals.open_popover.get() == ComposerPopover::Attach)
                    on:click=move |_| toggle_popover(ComposerPopover::Attach)
                >
                    <IconPaperclip class="!w-3.5 !h-3.5" />
                </button>
                <Show when=move || signals.open_popover.get() == ComposerPopover::Attach>
                    <AttachFilePopover
                        project_root=signals.project_root
                        on_attach=on_attach_file
                        on_close=close_attach
                        show_toast=actions.show_toast
                    />
                </Show>
            </div>

            <DictateButton dictation=actions.dictation textarea_ref=textarea_ref />

            <ModelTriggerButton
                signals=signals
                active_model=active_model
                textarea_ref=textarea_ref
                on_toggle=Callback::new(move |()| toggle_popover(ComposerPopover::Model))
                on_select=actions.select_model
                on_refresh=actions.refresh_catalog
            />

            <Show when=move || has_efforts.get()>
                <EffortTriggerButton
                    signals=signals
                    active_model=active_model
                    textarea_ref=textarea_ref
                    on_toggle=Callback::new(move |()| toggle_popover(ComposerPopover::Effort))
                    on_select=actions.select_effort
                />
            </Show>
        </div>
    }
}

#[component]
fn DictateButton(dictation: ManagerDictation, textarea_ref: NodeRef<Textarea>) -> impl IntoView {
    view! {
        <button
            type="button"
            aria-pressed=move || if dictation.phase.get().is_active() { "true" } else { "false" }
            aria-label=move || {
                if dictation.phase.get().is_active() {
                    "Stop dictation"
                } else {
                    "Dictate message"
                }
            }
            title=move || {
                if dictation.phase.get().is_active() {
                    "Stop dictation"
                } else {
                    "Dictate message"
                }
            }
            class=move || {
                if dictation.phase.get().is_active() {
                    "h-8 px-2.5 max-sm:px-2 rounded-[8px] inline-flex items-center justify-center gap-1.5 bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none cursor-pointer transition-colors"
                } else {
                    "w-8 h-8 rounded-[8px] inline-flex items-center justify-center bg-hover hover:bg-active hover:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] text-text-muted hover:text-text-strong flex-none cursor-pointer transition-colors"
                }
            }
            on:mousedown=move |event| event.prevent_default()
            on:click=move |_| {
                let was_active = dictation.phase.get_untracked().is_active();
                let anchor = if was_active {
                    None
                } else {
                    focused_textarea_caret(&textarea_ref)
                };
                dictation.toggle_at(anchor);
                if !was_active && dictation.phase.get_untracked().is_active() {
                    focus_textarea_ref(&textarea_ref);
                }
            }
        >
            {move || match dictation.phase.get() {
                DictatePhase::Idle => view! { <IconMic class="!w-3.5 !h-3.5" /> }.into_any(),
                DictatePhase::Preparing | DictatePhase::Finishing => {
                    view! { <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" /> }.into_any()
                }
                DictatePhase::Listening => view! {
                    <span
                        class="w-[7px] h-[7px] rounded-full bg-danger flex-none motion-safe:animate-live-pulse"
                        aria-hidden="true"
                    ></span>
                    <span class="font-mono text-[11.5px] font-semibold tabular-nums min-w-[30px] text-center">
                        {move || format_elapsed(dictation.elapsed_secs.get())}
                    </span>
                    <IconStop class="!w-3 !h-3 fill-current" />
                }
                .into_any(),
            }}
        </button>
    }
}

#[component]
fn ModelTriggerButton(
    signals: ComposerSignals,
    active_model: Memo<Option<ManagerModelDto>>,
    textarea_ref: NodeRef<Textarea>,
    on_toggle: Callback<()>,
    on_select: Callback<ManagerModelDto>,
    on_refresh: Callback<()>,
) -> impl IntoView {
    let trigger_ref = NodeRef::<Button>::new();
    let on_pick_model = Callback::new(move |model: ManagerModelDto| {
        on_select.run(model);
        focus_textarea_ref(&textarea_ref);
    });
    let on_close = Callback::new(move |()| {
        signals.open_popover.set(ComposerPopover::None);
        focus_button_ref(&trigger_ref);
    });

    view! {
        <div class="relative max-sm:static inline-flex flex-[0_1_auto] min-w-0">
            <button
                node_ref=trigger_ref
                type="button"
                aria-haspopup="listbox"
                aria-expanded=move || if signals.open_popover.get() == ComposerPopover::Model { "true" } else { "false" }
                aria-label=move || {
                    let name = active_model.with(|m| {
                        m.as_ref()
                            .map_or_else(|| String::from("Select model"), |item| item.name.clone())
                    });
                    format!("Select model: {name}")
                }
                class=move || trigger_class(signals.open_popover.get() == ComposerPopover::Model)
                on:click=move |_| on_toggle.run(())
            >
                <span class="font-semibold text-text-strong truncate max-w-[210px] max-sm:max-w-[118px] min-w-0">
                    {move || {
                        active_model.with(|m| {
                            if let Some(item) = m.as_ref() {
                                item.name.clone()
                            } else if signals
                                .catalog
                                .with(|cat| cat.as_ref().is_some_and(|c| c.models.is_empty()))
                            {
                                String::from("No models")
                            } else {
                                String::from("Select model")
                            }
                        })
                    }}
                </span>
                {move || {
                    active_model.with(|m| {
                        m.as_ref()
                            .and_then(|item| item.context.as_deref())
                            .map(|ctx| {
                                let label = format!("· {ctx}");
                                view! {
                                    <span class="text-[11.5px] text-text-muted whitespace-nowrap flex-none max-sm:hidden">
                                        {label}
                                    </span>
                                }
                            })
                    })
                }}
                <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted flex-none" />
            </button>
            <Show when=move || signals.open_popover.get() == ComposerPopover::Model>
                <ModelPickerPopover
                    catalog=signals.catalog
                    catalog_refreshing=signals.catalog_refreshing
                    selected_harness=signals.selected_harness
                    selected_model_id=signals.selected_model_id
                    pending_select_harness=signals.pending_select_harness
                    prefs=signals.model_prefs
                    on_select=on_pick_model
                    on_refresh=on_refresh
                    on_close=on_close
                />
            </Show>
        </div>
    }
}

#[component]
fn EffortTriggerButton(
    signals: ComposerSignals,
    active_model: Memo<Option<ManagerModelDto>>,
    textarea_ref: NodeRef<Textarea>,
    on_toggle: Callback<()>,
    on_select: Callback<ReasoningEffortLevel>,
) -> impl IntoView {
    let trigger_ref = NodeRef::<Button>::new();
    let on_pick_effort = Callback::new(move |effort: ReasoningEffortLevel| {
        on_select.run(effort);
        focus_textarea_ref(&textarea_ref);
    });
    let on_close = Callback::new(move |()| {
        signals.open_popover.set(ComposerPopover::None);
        focus_button_ref(&trigger_ref);
    });

    view! {
        <div class="relative max-md:static inline-flex flex-none">
            <button
                node_ref=trigger_ref
                type="button"
                aria-haspopup="menu"
                aria-expanded=move || if signals.open_popover.get() == ComposerPopover::Effort { "true" } else { "false" }
                aria-label=move || format!("Reasoning effort: {}", effort_label(signals.selected_effort.get()))
                class=move || trigger_class(signals.open_popover.get() == ComposerPopover::Effort)
                on:click=move |_| on_toggle.run(())
            >
                {move || view! { <EffortMeter level=signals.selected_effort.get().rank() /> }}
                <span class="text-[12.5px] font-medium text-text max-sm:hidden">
                    {move || effort_label(signals.selected_effort.get())}
                </span>
                <span class="hidden max-sm:inline text-[12px] font-medium text-text">
                    {move || effort_short_label(signals.selected_effort.get())}
                </span>
                <IconSlidersHorizontal class="!w-[13px] !h-[13px] text-text-muted flex-none max-sm:hidden" />
                <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted flex-none" />
            </button>
            <Show when=move || signals.open_popover.get() == ComposerPopover::Effort>
                {move || {
                    active_model.with(|m| {
                        m.as_ref()
                            .filter(|item| !item.supported_efforts.is_empty())
                            .map(|item| {
                                view! {
                                    <EffortPickerPopover
                                        model_name=item.name.clone()
                                        default_effort=item.default_effort
                                        supported_efforts=item.supported_efforts.clone()
                                        selected_effort=signals.selected_effort
                                        on_select=on_pick_effort
                                        on_close=on_close
                                    />
                                }
                            })
                    })
                }}
            </Show>
        </div>
    }
}

#[component]
fn ComposerRightBar(
    is_running: Memo<bool>,
    has_payload: Memo<bool>,
    has_model: Memo<bool>,
    sending: Memo<bool>,
    stopping: ReadSignal<bool>,
    on_send: Callback<()>,
    on_stop: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="flex items-center flex-none">
            <Show
                when=move || is_running.get()
                fallback=move || {
                    view! {
                        <button
                            type="button"
                            disabled=move || !has_payload.get() || !has_model.get() || sending.get()
                            aria-label="Send message"
                            title="Send message"
                            class="w-8 h-8 rounded-[8px] grid place-items-center bg-brand text-on-brand hover:opacity-90 disabled:bg-hover disabled:text-text-muted disabled:opacity-55 flex-none cursor-pointer disabled:cursor-default transition-all"
                            on:click=move |_| on_send.run(())
                        >
                            <Show
                                when=move || sending.get()
                                fallback=|| view! { <IconSendHorizontal class="!w-3.5 !h-3.5" /> }
                            >
                                <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" />
                            </Show>
                        </button>
                    }
                }
            >
                <button
                    type="button"
                    disabled=move || stopping.get()
                    aria-label="Stop response"
                    title="Stop response"
                    class="w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] hover:bg-danger-bg hover:text-danger-text hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] disabled:opacity-50 flex-none cursor-pointer transition-colors"
                    on:click=move |_| on_stop.run(())
                >
                    <IconStop class="!w-3 !h-3 fill-current" />
                </button>
            </Show>
        </div>
    }
}

const fn icon_trigger_class(expanded: bool) -> &'static str {
    if expanded {
        "w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] flex-none cursor-pointer transition-colors"
    } else {
        "w-8 h-8 rounded-[8px] grid place-items-center bg-hover hover:bg-active hover:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] text-text-muted hover:text-text-strong flex-none cursor-pointer transition-colors"
    }
}

const fn trigger_class(expanded: bool) -> &'static str {
    if expanded {
        "h-8 px-2.5 max-sm:px-2 rounded-[8px] inline-flex items-center gap-1.5 max-sm:gap-1 text-[12.5px] max-sm:text-[12px] font-medium text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] whitespace-nowrap min-w-0 max-w-full cursor-pointer transition-colors"
    } else {
        "h-8 px-2.5 max-sm:px-2 rounded-[8px] inline-flex items-center gap-1.5 max-sm:gap-1 text-[12.5px] max-sm:text-[12px] font-medium text-text bg-hover hover:bg-active hover:text-text-strong hover:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] whitespace-nowrap min-w-0 max-w-full cursor-pointer transition-colors"
    }
}

#[component]
fn AttachFilePopover(
    project_root: Memo<String>,
    on_attach: Callback<String>,
    on_close: Callback<()>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let requested_dir = RwSignal::new(project_root.get_untracked());
    let current_dir = RwSignal::new(project_root.get_untracked());
    let listing = RwSignal::new(Option::<FsBrowseResponse>::None);
    let loading = RwSignal::new(true);
    let req_seq = RwSignal::new(0_u64);

    attach_window_escape(on_close);

    let reset_on_project = Effect::new(move |_| {
        let root = project_root.get();
        requested_dir.set(root.clone());
        current_dir.set(root);
        listing.set(None);
    });

    let load_dir = Effect::new(move |_| {
        let dir = requested_dir.get();
        let request = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(request);
        loading.set(true);
        spawn_local(async move {
            let result = api::browse_fs(Some(&dir), false).await;
            if req_seq.try_get_untracked() != Some(request) {
                return;
            }
            if loading.try_set(false).is_some() {
                return;
            }
            match result {
                Ok(resp) => {
                    if current_dir.try_set(resp.current_path.clone()).is_some()
                        || listing.is_disposed()
                    {
                        return;
                    }
                    listing.set(Some(resp));
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });

    on_cleanup(move || {
        reset_on_project.stop();
        load_dir.stop();
    });

    let can_go_up = Memo::new(move |_| {
        let root = normalize_root(&project_root.get());
        let cur = normalize_root(&current_dir.get());
        cur.len() > root.len() && cur.starts_with(&root)
    });

    let relative_dir = Memo::new(move |_| {
        let root = project_root.get();
        let cur = current_dir.get();
        relative_to_root(&root, &cur)
            .filter(|rel| !rel.is_empty())
            .unwrap_or_else(|| String::from("."))
    });

    view! {
        <div
            class="absolute bottom-[calc(100%+8px)] left-0 max-sm:left-0 max-sm:right-0 max-sm:w-full w-[min(360px,calc(100vw-32px))] max-h-[320px] z-[60] flex flex-col overflow-hidden rounded-[14px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_22px_54px_-18px_var(--shade)] motion-safe:animate-rise"
            role="dialog"
            aria-label="Attach project file"
            on:click=move |event| event.stop_propagation()
        >
            <div class="flex-none flex items-center gap-2 px-3 py-2 border-b border-divider">
                <button
                    type="button"
                    disabled=move || !can_go_up.get()
                    aria-label="Parent folder"
                    title="Parent folder"
                    class="w-7 h-7 rounded-[7px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong disabled:opacity-35 disabled:cursor-default flex-none cursor-pointer transition-colors"
                    on:click=move |_| {
                        if let Some(parent) = listing.with_untracked(|resp| {
                            resp.as_ref().and_then(|item| item.parent_path.clone())
                        }) {
                            let root = normalize_root(&project_root.get_untracked());
                            if normalize_root(&parent).starts_with(&root) {
                                requested_dir.set(parent);
                            }
                        }
                    }
                >
                    <IconCornerUpLeft class="!w-3.5 !h-3.5" />
                </button>
                <span class="flex-1 min-w-0 font-mono text-[12px] text-text-strong truncate">
                    {move || relative_dir.get()}
                </span>
                <button
                    type="button"
                    aria-label="Close file picker"
                    class="w-7 h-7 rounded-[7px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors"
                    on:click=move |_| on_close.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>

            <div class="flex-1 min-h-0 overflow-y-auto p-1.5 flex flex-col gap-0.5">
                {move || {
                    let current = listing.get();
                    render_fs_entries(
                        loading.get(),
                        current.as_ref(),
                        &project_root.get(),
                        requested_dir,
                        on_attach,
                    )
                }}
            </div>
        </div>
    }
}

fn render_fs_entries(
    loading: bool,
    listing: Option<&FsBrowseResponse>,
    root: &str,
    requested_dir: RwSignal<String>,
    on_attach: Callback<String>,
) -> AnyView {
    if loading {
        return view! {
            <div class="py-6 flex items-center justify-center gap-2 text-[12.5px] text-text-muted">
                <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" />
                <span>"Loading files…"</span>
            </div>
        }
        .into_any();
    }
    let Some(entries) = listing.map(|item| &item.entries) else {
        return view! {
            <div class="py-6 text-center text-[12.5px] text-text-muted">
                "No files in this directory"
            </div>
        }
        .into_any();
    };
    if entries.is_empty() {
        return view! {
            <div class="py-6 text-center text-[12.5px] text-text-muted">
                "No files in this directory"
            </div>
        }
        .into_any();
    }
    entries
        .iter()
        .filter(|entry| entry.kind != FsEntryKind::Unknown)
        .map(|entry| {
            let is_dir = entry.kind == FsEntryKind::Directory;
            let entry_path = entry.path.clone();
            let rel = relative_to_root(root, &entry.path).unwrap_or_else(|| entry.name.clone());
            let name = entry.name.clone();
            view! {
                <button
                    type="button"
                    class="w-full min-h-8 px-2.5 py-1.5 rounded-[8px] flex items-center gap-2 text-left text-[12.5px] text-text hover:bg-hover hover:text-text-strong cursor-pointer transition-colors min-w-0"
                    on:click=move |_| {
                        if is_dir {
                            requested_dir.set(entry_path.clone());
                        } else {
                            on_attach.run(rel.clone());
                        }
                    }
                >
                    {if is_dir {
                        view! { <IconFolder class="!w-3.5 !h-3.5 text-text-muted flex-none" /> }.into_any()
                    } else {
                        view! { <IconFileText class="!w-3.5 !h-3.5 text-text-muted flex-none" /> }.into_any()
                    }}
                    <span class="flex-1 min-w-0 font-mono text-[12px] truncate">{name}</span>
                </button>
            }
        })
        .collect_view()
        .into_any()
}

fn normalize_root(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        String::from("/")
    } else {
        trimmed.to_owned()
    }
}

fn relative_to_root(root: &str, full: &str) -> Option<String> {
    let norm_root = normalize_root(root);
    let norm_full = normalize_root(full);
    if norm_full == norm_root {
        return Some(String::new());
    }
    let prefix = if norm_root == "/" {
        String::from("/")
    } else {
        format!("{norm_root}/")
    };
    norm_full.strip_prefix(&prefix).map(str::to_owned)
}
