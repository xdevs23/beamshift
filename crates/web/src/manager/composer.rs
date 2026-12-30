// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, ManagerCatalogResponse, ManagerModelDto, MessageDeliveryMode, ReasoningEffortLevel,
    SlashCommandDescriptor, normalize_custom_model_slug,
};
use leptos::html::{Button, Div, Input, Textarea};
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{EventTarget, FocusEvent, HtmlElement, HtmlTextAreaElement, KeyboardEvent, Node};

use super::composer_scroll::{
    ComposerSubmitLayout, apply_textarea_value_preserving_scroll, install_textarea_sync,
    is_textarea_focused, resize_textarea_preserving_scroll,
};
use super::new_chat::ComposerFocusTransition;
use super::{cancel_animation_frame, schedule_animation_frame};
use crate::chat_role::ChatSurfaceRole;

use crate::attachment_drop::DragDropState;
use crate::client_state::ManagerModelPrefs;
use crate::dom_events::update_rim_pointer;
use crate::draft_sync::{
    DraftSyncController, DraftSyncMirror, draft_sync_textarea_class, should_render_body_mirror,
};
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconChevronDown, IconClock, IconClose, IconMic, IconPaperclip, IconPause,
    IconQuote, IconSendHorizontal, IconStop, IconZap,
};
use crate::manager::dictate::{DictatePhase, ManagerDictation, format_elapsed};
use crate::manager::pickers::{
    EffortMeter, EffortPickerPopover, ModelPickerPopover, custom_model_dto, effort_dial_spec,
    effort_label,
};
use crate::manager::slash_commands::{
    SLASH_COMMAND_BUSY_ERROR, SlashCommandPopover, SlashMenuDomIds, active_slash_query,
    command_requires_arguments, filter_slash_commands, resolve_harness_display_name,
};
use crate::spinner::Spinner;
use crate::staged_attachments::{
    StagedAttachmentController, attach_picked_files, handle_staged_drop, handle_staged_paste,
    send_block_reason,
};
use crate::staged_attachments_ui::{ComposerDropOverlay, StagedAttachmentStrip};
use crate::styles::{PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL_STRIP, RimTone};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerPopover {
    None,
    Model,
    Effort,
    SlashCommands,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComposerActivity {
    pub turn_running: bool,
    pub background_work: bool,
}

impl ComposerActivity {
    pub const fn is_active(self) -> bool {
        self.turn_running || self.background_work
    }
}

#[derive(Clone, Copy)]
pub struct ComposerSignals {
    pub catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    pub catalog_refreshing: ReadSignal<bool>,
    pub selected_harness: ReadSignal<Option<HarnessId>>,
    pub selected_model_id: ReadSignal<String>,
    pub selected_effort: ReadSignal<ReasoningEffortLevel>,
    pub pending_select_harness: RwSignal<Option<HarnessId>>,
    pub model_prefs: RwSignal<ManagerModelPrefs>,
    pub draft_text: RwSignal<String>,
    pub draft_sync: DraftSyncController,
    pub quotes: RwSignal<Vec<String>>,
    pub attachments: StagedAttachmentController,
    pub open_popover: RwSignal<ComposerPopover>,
    pub available_commands: Memo<Vec<SlashCommandDescriptor>>,
    pub command_error: RwSignal<Option<String>>,
    pub dismissed_slash_draft: RwSignal<Option<String>>,
    pub activity: Memo<ComposerActivity>,
    pub sending: Memo<bool>,
    pub sending_mode: Memo<Option<MessageDeliveryMode>>,
    pub stopping: ReadSignal<bool>,
    pub deleting_active: Memo<bool>,
}

#[derive(Clone, Copy)]
pub struct ComposerActions {
    pub dictation: ManagerDictation,
    pub select_model: Callback<ManagerModelDto>,
    pub select_effort: Callback<ReasoningEffortLevel>,
    pub refresh_catalog: Callback<()>,
    pub send: Callback<MessageDeliveryMode>,
    pub stop: Callback<()>,
    pub composer_blur: Callback<ComposerFocusTransition>,
    pub close_stage_popovers: Callback<()>,
    pub show_toast: Callback<(String, bool)>,
}

fn shell_contains_target(shell_ref: &NodeRef<Div>, target: &EventTarget) -> bool {
    let Some(shell) = shell_ref.try_get_untracked().flatten() else {
        return false;
    };
    let Some(target_node) = target.dyn_ref::<Node>() else {
        return false;
    };
    let shell_node: &Node = shell.as_ref();
    shell_node.contains(Some(target_node))
}

fn shell_contains_active_element(shell_ref: &NodeRef<Div>) -> bool {
    let Some(shell) = shell_ref.try_get_untracked().flatten() else {
        return false;
    };
    let Some(active) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element())
    else {
        return false;
    };
    let shell_node: &Node = shell.as_ref();
    let active_node: &Node = active.as_ref();
    shell_node.contains(Some(active_node))
}

#[derive(Clone, Copy)]
struct ComposerFocusGuard {
    shell_ref: NodeRef<Div>,
    pointer_inside: StoredValue<bool>,
    blur_frame: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>,
    pointer_reset_frame: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>,
    on_blur: Callback<ComposerFocusTransition>,
}

impl ComposerFocusGuard {
    fn new(shell_ref: NodeRef<Div>, on_blur: Callback<ComposerFocusTransition>) -> Self {
        let guard = Self {
            shell_ref,
            pointer_inside: StoredValue::new(false),
            blur_frame: StoredValue::new_local(None),
            pointer_reset_frame: StoredValue::new_local(None),
            on_blur,
        };
        on_cleanup(move || guard.cleanup());
        guard
    }

    fn is_pointer_inside(self) -> bool {
        self.pointer_inside.try_get_value().unwrap_or(false)
    }

    fn set_pointer_inside(self, inside: bool) {
        if !self.pointer_inside.is_disposed() {
            self.pointer_inside.set_value(inside);
        }
    }

    fn on_pointerdown(self) {
        self.set_pointer_inside(true);
        cancel_animation_frame(self.blur_frame);
        self.schedule_pointer_reset();
    }

    fn on_pointerup(self) {
        self.schedule_pointer_reset();
    }

    fn on_pointercancel(self) {
        cancel_animation_frame(self.pointer_reset_frame);
        self.set_pointer_inside(false);
    }

    fn on_focusin(self) {
        cancel_animation_frame(self.blur_frame);
    }

    fn on_focusout(self, event: &FocusEvent) {
        if let Some(related) = event.related_target() {
            cancel_animation_frame(self.blur_frame);
            cancel_animation_frame(self.pointer_reset_frame);
            self.set_pointer_inside(false);
            let transition = if shell_contains_target(&self.shell_ref, &related) {
                ComposerFocusTransition::StayedInside
            } else {
                ComposerFocusTransition::LeftComposer
            };
            self.on_blur.run(transition);
            return;
        }
        if self.is_pointer_inside() {
            cancel_animation_frame(self.blur_frame);
            self.schedule_pointer_reset();
            self.on_blur.run(ComposerFocusTransition::StayedInside);
            return;
        }
        schedule_animation_frame(self.blur_frame, "composer blur", move || {
            let stayed = self.is_pointer_inside() || shell_contains_active_element(&self.shell_ref);
            let transition = if stayed {
                ComposerFocusTransition::StayedInside
            } else {
                ComposerFocusTransition::LeftComposer
            };
            self.on_blur.run(transition);
        });
    }

    fn schedule_pointer_reset(self) {
        schedule_animation_frame(self.pointer_reset_frame, "composer pointer", move || {
            self.set_pointer_inside(false);
        });
    }

    fn cleanup(self) {
        cancel_animation_frame(self.pointer_reset_frame);
        let pending_blur = self.blur_frame.try_update_value(Option::take).flatten();
        if let Some(handle) = pending_blur {
            handle.cancel();
            if !self.is_pointer_inside() {
                self.on_blur.run(ComposerFocusTransition::LeftComposer);
            }
        }
    }
}

fn install_composer_effects(
    signals: &ComposerSignals,
    active_model: Memo<Option<ManagerModelDto>>,
    drop_state: DragDropState,
) {
    let open_popover = signals.open_popover;
    let deleting_active = signals.deleting_active;
    let close_unsupported_effort = Effect::new(move |_| {
        let supports_effort = active_model.with(|m| {
            m.as_ref()
                .is_some_and(|item| !item.supported_efforts.is_empty())
        });
        if !supports_effort && open_popover.get_untracked() == ComposerPopover::Effort {
            open_popover.set(ComposerPopover::None);
        }
    });
    let reset_drop_on_delete = Effect::new(move |_| {
        if deleting_active.get() {
            drop_state.reset();
        }
    });
    on_cleanup(move || {
        close_unsupported_effort.stop();
        reset_drop_on_delete.stop();
    });
}

#[derive(Clone, Copy)]
struct ComposerReadiness {
    has_payload: Memo<bool>,
    has_model: Memo<bool>,
    send_block: Memo<Option<&'static str>>,
    updating_worktree: Memo<bool>,
}

fn derive_composer_readiness(
    signals: &ComposerSignals,
    active_model: Memo<Option<ManagerModelDto>>,
    updating_worktree: Memo<bool>,
) -> ComposerReadiness {
    let draft_text = signals.draft_text;
    let quotes = signals.quotes;
    let attachments = signals.attachments;
    let has_payload = Memo::new(move |_| {
        !draft_text.with(|text| text.trim().is_empty())
            || !quotes.with(Vec::is_empty)
            || attachments.has_ready()
    });
    let has_model = Memo::new(move |_| active_model.with(Option::is_some));
    let send_block = Memo::new(move |_| {
        send_block_reason(attachments.has_uploading(), attachments.has_failed())
    });
    ComposerReadiness {
        has_payload,
        has_model,
        send_block,
        updating_worktree,
    }
}

#[derive(Clone, Copy)]
struct SlashMenuState {
    dom_ids: SlashMenuDomIds,
    filtered: Memo<Vec<SlashCommandDescriptor>>,
    total_available: Memo<usize>,
    query_text: Memo<String>,
    harness_label: Memo<Option<String>>,
    popover_open: Memo<bool>,
    active_descendant: Memo<Option<String>>,
    hi_index: RwSignal<usize>,
    scroll_tick: RwSignal<u64>,
    on_select: Callback<SlashCommandDescriptor>,
}

fn install_slash_popover_effects(
    signals: &ComposerSignals,
    actions: ComposerActions,
    updating_worktree: Memo<bool>,
    filtered: Memo<Vec<SlashCommandDescriptor>>,
    hi_index: RwSignal<usize>,
) {
    let draft_text = signals.draft_text;
    let quotes = signals.quotes;
    let attachments = signals.attachments;
    let deleting_active = signals.deleting_active;
    let command_error = signals.command_error;
    let dismissed_draft = signals.dismissed_slash_draft;
    let open_popover = signals.open_popover;
    let dictation = actions.dictation;
    let close_stage_popovers = actions.close_stage_popovers;

    let sync_popover = Effect::new(move |prev_draft: Option<String>| {
        let draft = draft_text.get();
        let quotes_empty = quotes.with(Vec::is_empty);
        let has_attachments = attachments.has_any();
        let deleting = deleting_active.get();
        let updating = updating_worktree.get();
        let dictating = dictation.phase.get().is_active();
        let has_error = command_error.with(Option::is_some);
        let dismissed = dismissed_draft.get();

        if prev_draft.as_deref() != Some(draft.as_str()) {
            hi_index.set(0);
            if dismissed.is_some() && dismissed.as_deref() != Some(draft.as_str()) {
                dismissed_draft.set(None);
            }
        }

        let can_show = active_slash_query(&draft).is_some()
            && dismissed.as_deref() != Some(draft.as_str())
            && quotes_empty
            && !has_attachments
            && !deleting
            && !updating
            && !dictating
            && !has_error;

        let current_popover = open_popover.get_untracked();
        if can_show {
            if current_popover == ComposerPopover::None {
                close_stage_popovers.run(());
                open_popover.set(ComposerPopover::SlashCommands);
            }
        } else if current_popover == ComposerPopover::SlashCommands {
            open_popover.set(ComposerPopover::None);
        }

        draft
    });

    let clamp_highlight = Effect::new(move |_| {
        let total = filtered.with(Vec::len);
        if total == 0 {
            hi_index.set(0);
        } else if hi_index.get_untracked() >= total {
            hi_index.set(total - 1);
        }
    });

    on_cleanup(move || {
        sync_popover.stop();
        clamp_highlight.stop();
    });
}

fn complete_slash_command_draft(
    signals: &ComposerSignals,
    textarea_ref: &NodeRef<Textarea>,
    command_name: &str,
) {
    signals.command_error.set(None);
    signals.draft_text.set(format!("/{command_name} "));
    signals.open_popover.set(ComposerPopover::None);
    focus_textarea_ref(textarea_ref);
}

fn build_slash_select_callback(
    signals: &ComposerSignals,
    actions: ComposerActions,
    readiness: ComposerReadiness,
    textarea_ref: NodeRef<Textarea>,
) -> Callback<SlashCommandDescriptor> {
    let sig = *signals;

    Callback::new(move |cmd: SlashCommandDescriptor| {
        if command_requires_arguments(&cmd) {
            complete_slash_command_draft(&sig, &textarea_ref, &cmd.name);
            return;
        }
        let command_text = format!("/{}", cmd.name);
        sig.dismissed_slash_draft.set(Some(command_text.clone()));
        sig.draft_text.set(command_text);
        sig.open_popover.set(ComposerPopover::None);
        focus_textarea_ref(&textarea_ref);
        if sig.activity.get_untracked().is_active() {
            sig.command_error
                .set(Some(String::from(SLASH_COMMAND_BUSY_ERROR)));
            return;
        }
        sig.command_error.set(None);
        if readiness.has_model.get_untracked()
            && !sig.sending.get_untracked()
            && !readiness.updating_worktree.get_untracked()
        {
            actions.send.run(MessageDeliveryMode::Queue);
        }
    })
}

fn setup_slash_menu(
    signals: &ComposerSignals,
    actions: ComposerActions,
    readiness: ComposerReadiness,
    textarea_ref: NodeRef<Textarea>,
) -> SlashMenuState {
    let dom_ids = SlashMenuDomIds::next();
    let hi_index = RwSignal::new(0_usize);
    let scroll_tick = RwSignal::new(0_u64);
    let draft_text = signals.draft_text;
    let available_commands = signals.available_commands;
    let selected_harness = signals.selected_harness;
    let catalog = signals.catalog;
    let open_popover = signals.open_popover;

    let query_text = Memo::new(move |_| {
        draft_text.with(|text| active_slash_query(text).unwrap_or_default().to_owned())
    });
    let filtered = Memo::new(move |_| {
        let query = query_text.get();
        available_commands.with(|commands| filter_slash_commands(commands, &query))
    });
    let total_available = Memo::new(move |_| available_commands.with(Vec::len));
    let harness_label = Memo::new(move |_| {
        let selected = selected_harness.get();
        catalog.with(|cat| resolve_harness_display_name(cat.as_ref(), selected.as_ref()))
    });
    let popover_open = Memo::new(move |_| open_popover.get() == ComposerPopover::SlashCommands);
    let active_descendant = Memo::new(move |_| {
        if !popover_open.get() {
            return None;
        }
        let idx = hi_index.get();
        let len = filtered.with(Vec::len);
        (idx < len).then(|| dom_ids.option_id(idx))
    });

    install_slash_popover_effects(
        signals,
        actions,
        readiness.updating_worktree,
        filtered,
        hi_index,
    );
    let on_select = build_slash_select_callback(signals, actions, readiness, textarea_ref);

    SlashMenuState {
        dom_ids,
        filtered,
        total_available,
        query_text,
        harness_label,
        popover_open,
        active_descendant,
        hi_index,
        scroll_tick,
        on_select,
    }
}

#[component]
fn SlashCommandPopoverSlot(slash_menu: SlashMenuState) -> impl IntoView {
    view! {
        <Show when=move || slash_menu.popover_open.get()>
            <SlashCommandPopover
                dom_ids=slash_menu.dom_ids
                filtered=slash_menu.filtered
                total_available=slash_menu.total_available
                query=slash_menu.query_text
                harness_label=slash_menu.harness_label
                hi_index=slash_menu.hi_index
                scroll_tick=slash_menu.scroll_tick
                on_select=slash_menu.on_select
            />
        </Show>
    }
}

#[component]
pub fn ManagerComposer(
    role: ChatSurfaceRole,
    signals: StoredValue<ComposerSignals>,
    updating_worktree: Memo<bool>,
    actions: ComposerActions,
) -> impl IntoView {
    let sig = signals.get_value();
    let shell_ref = NodeRef::<Div>::new();
    let textarea_ref = NodeRef::<Textarea>::new();
    let mirror_sync_tick = RwSignal::new(0_u64);
    let active_model = derive_active_model(&sig);
    let drop_state = DragDropState::new();
    install_composer_effects(&sig, active_model, drop_state);

    let readiness = derive_composer_readiness(&sig, active_model, updating_worktree);
    let submit_disabled = derive_submit_disabled(&sig, readiness);
    let submit_layout = derive_submit_layout(&sig, readiness);
    let focus_guard = ComposerFocusGuard::new(shell_ref, actions.composer_blur);
    let slash_menu = setup_slash_menu(&sig, actions, readiness, textarea_ref);
    let consent = use_context::<HarnessConsentCtx>();

    let on_keydown = Callback::new(move |event: KeyboardEvent| {
        handle_composer_keydown(
            &event,
            consent,
            &sig,
            actions,
            readiness,
            slash_menu,
            &textarea_ref,
        );
    });

    view! {
        <div
            node_ref=shell_ref
            data-manager-composer-shell="true"
            class=move || {
                composer_shell_class(actions.dictation.phase.get(), drop_state.active.get())
            }
            on:click=move |event| {
                event.stop_propagation();
                actions.close_stage_popovers.run(());
            }
            on:pointerdown=move |_| focus_guard.on_pointerdown()
            on:pointerup=move |_| focus_guard.on_pointerup()
            on:pointercancel=move |_| focus_guard.on_pointercancel()
            on:focusin=move |_| focus_guard.on_focusin()
            on:focusout=move |event| focus_guard.on_focusout(&event)
            on:dragenter=move |event| {
                if !sig.deleting_active.get_untracked() {
                    drop_state.handle_drag_enter(&event);
                }
            }
            on:dragover=move |event| {
                if !sig.deleting_active.get_untracked() {
                    DragDropState::handle_drag_over(&event);
                }
            }
            on:dragleave=move |event| drop_state.handle_drag_leave(&event)
            on:drop=move |event| {
                handle_staged_drop(drop_state, sig.attachments, sig.deleting_active, &event);
            }
        >
            <ComposerBanners
                signals=signals
                actions=actions
                slash_menu=slash_menu
                drop_active=drop_state.active
                textarea_ref=textarea_ref
            />
            <ComposerInputRow
                role=role
                signals=signals
                actions=actions
                readiness=readiness
                submit_disabled=submit_disabled
                submit_layout=submit_layout
                slash_menu=slash_menu
                textarea_ref=textarea_ref
                mirror_sync_tick=mirror_sync_tick
                on_keydown=on_keydown
            />
            <ComposerFooterBar
                signals=signals
                actions=actions
                active_model=active_model
                readiness=readiness
                submit_disabled=submit_disabled
                submit_layout=submit_layout
                textarea_ref=textarea_ref
            />
        </div>
    }
}

fn derive_submit_layout(
    signals: &ComposerSignals,
    readiness: ComposerReadiness,
) -> Memo<ComposerSubmitLayout> {
    let activity = signals.activity;
    let sending = signals.sending;
    Memo::new(move |_| {
        composer_submit_layout(
            activity.get().turn_running,
            readiness.has_payload.get() || sending.get(),
        )
    })
}

#[component]
fn ComposerBanners(
    signals: StoredValue<ComposerSignals>,
    actions: ComposerActions,
    slash_menu: SlashMenuState,
    drop_active: ReadSignal<bool>,
    textarea_ref: NodeRef<Textarea>,
) -> impl IntoView {
    let sig = signals.get_value();
    view! {
        <SlashCommandPopoverSlot slash_menu=slash_menu />
        <ComposerDropOverlay active=drop_active />
        <ComposerTopStrip
            quotes=sig.quotes
            attachments=sig.attachments
            disabled=sig.deleting_active
        />
        <DictationLiveBanner
            dictation=actions.dictation
            draft_text=sig.draft_text
            textarea_ref=textarea_ref
        />
        <SlashCommandErrorBanner
            command_error=sig.command_error
            draft_text=sig.draft_text
            dismissed_slash_draft=sig.dismissed_slash_draft
        />
    }
}

#[component]
fn ComposerInputRow(
    role: ChatSurfaceRole,
    signals: StoredValue<ComposerSignals>,
    actions: ComposerActions,
    readiness: ComposerReadiness,
    submit_disabled: Memo<bool>,
    submit_layout: Memo<ComposerSubmitLayout>,
    slash_menu: SlashMenuState,
    textarea_ref: NodeRef<Textarea>,
    mirror_sync_tick: RwSignal<u64>,
    on_keydown: Callback<KeyboardEvent>,
) -> impl IntoView {
    let sig = signals.get_value();
    view! {
        <div class="flex items-stretch min-w-0">
            <ComposerTextarea
                role=role
                textarea_ref=textarea_ref
                draft_text=sig.draft_text
                draft_sync=sig.draft_sync
                submit_layout=submit_layout
                mirror_sync_tick=mirror_sync_tick
                command_error=sig.command_error
                dom_ids=slash_menu.dom_ids
                slash_popover_open=slash_menu.popover_open
                active_descendant=slash_menu.active_descendant
                dictation=actions.dictation
                attachments=sig.attachments
                deleting_active=sig.deleting_active
                on_keydown=on_keydown
            />
            <MobileInputActions
                signals=signals
                readiness=readiness
                submit_disabled=submit_disabled
                submit_layout=submit_layout
                on_send=actions.send
            />
        </div>
    }
}

#[component]
fn ComposerFooterBar(
    signals: StoredValue<ComposerSignals>,
    actions: ComposerActions,
    active_model: Memo<Option<ManagerModelDto>>,
    readiness: ComposerReadiness,
    submit_disabled: Memo<bool>,
    submit_layout: Memo<ComposerSubmitLayout>,
    textarea_ref: NodeRef<Textarea>,
) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-2 max-md:gap-1 px-2.5 pt-1.5 pb-2.5 max-md:px-1.5 max-md:pt-0 max-md:pb-0.5 min-w-0">
            <ComposerLeftBar
                signals=signals
                actions=actions
                active_model=active_model
                textarea_ref=textarea_ref
            />
            <ComposerRightBar
                signals=signals
                readiness=readiness
                submit_disabled=submit_disabled
                submit_layout=submit_layout
                on_send=actions.send
                on_stop=actions.stop
            />
        </div>
    }
}

#[component]
fn SlashCommandErrorBanner(
    command_error: RwSignal<Option<String>>,
    draft_text: RwSignal<String>,
    dismissed_slash_draft: RwSignal<Option<String>>,
) -> impl IntoView {
    view! {
        <Show when=move || command_error.with(Option::is_some)>
            <div class="px-3 pt-2.5 pb-0">
                <div
                    role="alert"
                    class="flex items-start gap-2 pl-2.5 pr-1.5 py-1.5 rounded-[9px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-[1.4]"
                >
                    <IconAlertCircle class="!w-3.5 !h-3.5 mt-[2px] flex-none" />
                    <span class="flex-1 min-w-0 [overflow-wrap:anywhere]">
                        {move || command_error.get().unwrap_or_default()}
                    </span>
                    <button
                        type="button"
                        aria-label="Dismiss command error"
                        title="Dismiss"
                        class="w-5 h-5 rounded-[5px] grid place-items-center text-danger-text/80 hover:bg-danger-text/10 hover:text-danger-text flex-none cursor-pointer transition-colors"
                        on:mousedown=move |event| event.prevent_default()
                        on:click=move |_| {
                            dismissed_slash_draft.set(Some(draft_text.get_untracked()));
                            command_error.set(None);
                        }
                    >
                        <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn ComposerTextarea(
    role: ChatSurfaceRole,
    textarea_ref: NodeRef<Textarea>,
    draft_text: RwSignal<String>,
    draft_sync: DraftSyncController,
    submit_layout: Memo<ComposerSubmitLayout>,
    mirror_sync_tick: RwSignal<u64>,
    command_error: RwSignal<Option<String>>,
    dom_ids: SlashMenuDomIds,
    slash_popover_open: Memo<bool>,
    active_descendant: Memo<Option<String>>,
    dictation: ManagerDictation,
    attachments: StagedAttachmentController,
    deleting_active: Memo<bool>,
    on_keydown: Callback<KeyboardEvent>,
) -> impl IntoView {
    let synced_body = draft_sync.synced_body();
    let is_composing = draft_sync.is_composing();
    let mirror_active = Memo::new(move |_| {
        should_render_body_mirror(is_composing.get(), &synced_body.get(), &draft_text.get())
    });
    install_textarea_sync(
        textarea_ref,
        draft_text,
        dictation,
        submit_layout,
        mirror_sync_tick,
    );

    view! {
        <div class="relative w-full flex-1 flex flex-col min-w-0">
            <textarea
                node_ref=textarea_ref
                data-manager-composer-input="true"
                rows="1"
                enterkeyhint=move || if is_coarse_pointer_device() { "enter" } else { "send" }
                aria-autocomplete="list"
                aria-expanded=move || slash_popover_open.get().then_some("true")
                aria-controls=move || slash_popover_open.get().then(|| dom_ids.listbox_id())
                aria-activedescendant=move || active_descendant.get()
                aria-label=role.composer_aria_label()
                placeholder=move || match dictation.phase.get() {
                    DictatePhase::Preparing
                    | DictatePhase::Listening
                    | DictatePhase::Finishing => "Listening…",
                    DictatePhase::PausedForRestart => "Dictation paused — waiting for update…",
                    DictatePhase::Idle | DictatePhase::ResumePrompt => role.composer_placeholder(),
                }
                class=move || {
                    draft_sync_textarea_class(
                        "block w-full grow min-h-[46px] max-h-[150px] border-0 outline-none resize-none bg-transparent text-text-strong placeholder:text-text-muted text-[14px] leading-[1.55] px-4 max-md:pl-3.5 max-md:pr-2 pt-3 pb-2 overflow-y-auto disabled:opacity-55 disabled:cursor-default",
                        mirror_active.get(),
                    )
                }
                disabled=move || deleting_active.get()
                on:compositionstart=move |_| draft_sync.set_composing(true)
                on:compositionend=move |_| {
                    draft_sync.set_composing(false);
                    mirror_sync_tick.update(|tick| *tick = tick.wrapping_add(1));
                }
                on:blur=move |_| draft_sync.flush_now()
                on:scroll=move |_| {
                    mirror_sync_tick.update(|tick| *tick = tick.wrapping_add(1));
                }
                on:input=move |event| {
                    if deleting_active.get_untracked() {
                        return;
                    }
                    command_error.set(None);
                    let next = event_target_value(&event);
                    draft_text.set(next.clone());
                    draft_sync.set_body(next);
                    if dictation.phase.get_untracked().is_recording() {
                        draft_sync.flush_now();
                    }
                    if let Some(el) = textarea_ref.try_get_untracked().flatten() {
                        resize_textarea_preserving_scroll(&el);
                    }
                    sync_insert_offset_from_textarea(&textarea_ref, dictation, true);
                    mirror_sync_tick.update(|tick| *tick = tick.wrapping_add(1));
                }
                on:paste=move |event| handle_staged_paste(attachments, deleting_active, &event)
                on:select=move |_| {
                    sync_insert_offset_from_textarea(&textarea_ref, dictation, false);
                }
                on:mouseup=move |_| {
                    sync_insert_offset_from_textarea(&textarea_ref, dictation, false);
                }
                on:keyup=move |_| {
                    sync_insert_offset_from_textarea(&textarea_ref, dictation, false);
                }
                on:keydown=move |event| on_keydown.run(event)
            ></textarea>
            <DraftSyncMirror
                textarea_ref=textarea_ref
                synced_text=synced_body
                local_text=Signal::from(draft_text)
                is_composing=is_composing
                mirror_class=String::from(
                    "text-[14px] leading-[1.55] px-4 max-md:pl-3.5 max-md:pr-2 pt-3 pb-2",
                )
                sync_tick=Some(mirror_sync_tick.read_only())
            />
        </div>
    }
}

fn highlighted_slash_command(slash: SlashMenuState) -> Option<SlashCommandDescriptor> {
    let target = slash.hi_index.get_untracked();
    slash
        .filtered
        .with_untracked(|commands| commands.get(target).cloned())
}

fn handle_slash_popover_keydown(
    event: &KeyboardEvent,
    signals: &ComposerSignals,
    slash: SlashMenuState,
    textarea_ref: &NodeRef<Textarea>,
) -> bool {
    if event.is_composing() {
        return false;
    }
    let total = slash.filtered.with_untracked(Vec::len);
    match event.key().as_str() {
        "ArrowDown" => {
            if total > 0 {
                event.prevent_default();
                slash.hi_index.update(|idx| *idx = (*idx + 1) % total);
                slash
                    .scroll_tick
                    .update(|tick| *tick = tick.wrapping_add(1));
            }
            true
        }
        "ArrowUp" => {
            if total > 0 {
                event.prevent_default();
                slash
                    .hi_index
                    .update(|idx| *idx = if *idx == 0 { total - 1 } else { *idx - 1 });
                slash
                    .scroll_tick
                    .update(|tick| *tick = tick.wrapping_add(1));
            }
            true
        }
        "Tab" => {
            if let Some(cmd) = highlighted_slash_command(slash) {
                event.prevent_default();
                complete_slash_command_draft(signals, textarea_ref, &cmd.name);
                return true;
            }
            false
        }
        "Enter"
            if enter_sends_message(KeyModifiers::from_event(event), device_pointer_precision()) =>
        {
            if let Some(cmd) = highlighted_slash_command(slash) {
                event.prevent_default();
                slash.on_select.run(cmd);
                return true;
            }
            false
        }
        "Escape" => {
            event.prevent_default();
            let current_draft = signals.draft_text.get_untracked();
            signals.dismissed_slash_draft.set(Some(current_draft));
            signals.open_popover.set(ComposerPopover::None);
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct KeyModifiers(u8);

impl KeyModifiers {
    const SHIFT: Self = Self(1 << 0);
    const CTRL: Self = Self(1 << 1);
    const META: Self = Self(1 << 2);
    const ALT: Self = Self(1 << 3);

    pub(super) fn from_event(event: &KeyboardEvent) -> Self {
        let mut bits = 0_u8;
        if event.shift_key() {
            bits |= Self::SHIFT.0;
        }
        if event.ctrl_key() {
            bits |= Self::CTRL.0;
        }
        if event.meta_key() {
            bits |= Self::META.0;
        }
        if event.alt_key() {
            bits |= Self::ALT.0;
        }
        Self(bits)
    }

    const fn is_empty(self) -> bool {
        self.0 == 0
    }

    const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    #[cfg(test)]
    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerPrecision {
    Fine,
    Coarse,
}

fn is_steer_shortcut(key: &str, code: &str, modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::ALT)
        && !modifiers.contains(KeyModifiers::CTRL)
        && !modifiers.contains(KeyModifiers::META)
        && (code == "KeyM" || key.eq_ignore_ascii_case("m"))
}

pub(super) fn is_newline_shortcut(key: &str, code: &str, modifiers: KeyModifiers) -> bool {
    modifiers == KeyModifiers::CTRL && (code == "KeyJ" || key.eq_ignore_ascii_case("j"))
}

const fn enter_sends_message(modifiers: KeyModifiers, pointer: PointerPrecision) -> bool {
    matches!(pointer, PointerPrecision::Fine) && modifiers.is_empty()
}

fn is_coarse_pointer_device() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(pointer: coarse)").ok().flatten())
        .is_some_and(|query| query.matches())
}

fn device_pointer_precision() -> PointerPrecision {
    if is_coarse_pointer_device() {
        PointerPrecision::Coarse
    } else {
        PointerPrecision::Fine
    }
}

pub(super) fn insert_newline_at_utf16_selection(
    text: &str,
    start_utf16: usize,
    end_utf16: usize,
) -> (String, usize) {
    let (lo_utf16, hi_utf16) = if start_utf16 <= end_utf16 {
        (start_utf16, end_utf16)
    } else {
        (end_utf16, start_utf16)
    };
    let start_byte = super::dictate::utf16_offset_to_byte_index(text, lo_utf16);
    let end_byte = super::dictate::utf16_offset_to_byte_index(text, hi_utf16);
    let mut next = String::with_capacity(text.len().saturating_add(1));
    next.push_str(&text[..start_byte]);
    next.push('\n');
    next.push_str(&text[end_byte..]);
    let next_caret_utf16 =
        super::dictate::byte_index_to_utf16_offset(&next, start_byte.saturating_add(1));
    (next, next_caret_utf16)
}

pub(super) fn insert_newline_in_textarea(el: &HtmlTextAreaElement) -> (String, usize) {
    let current = el.value();
    let total_utf16 = current.encode_utf16().count();
    let start_utf16 = el
        .selection_start()
        .ok()
        .flatten()
        .and_then(|pos| usize::try_from(pos).ok())
        .unwrap_or(total_utf16);
    let end_utf16 = el
        .selection_end()
        .ok()
        .flatten()
        .and_then(|pos| usize::try_from(pos).ok())
        .unwrap_or(start_utf16);
    let (next, next_caret_utf16) =
        insert_newline_at_utf16_selection(&current, start_utf16, end_utf16);
    let scroll_to_end = next_caret_utf16 >= next.encode_utf16().count();
    apply_textarea_value_preserving_scroll(el, &next, next_caret_utf16, scroll_to_end);
    (next, next_caret_utf16)
}

const fn composer_submit_layout(turn_running: bool, has_payload: bool) -> ComposerSubmitLayout {
    if !turn_running {
        ComposerSubmitLayout::IdleSend
    } else if has_payload {
        ComposerSubmitLayout::RunningQueueAndSteer
    } else {
        ComposerSubmitLayout::RunningStopOnly
    }
}

fn trigger_composer_submit(
    signals: &ComposerSignals,
    actions: ComposerActions,
    readiness: ComposerReadiness,
    delivery_mode: MessageDeliveryMode,
) {
    if let Some(reason) = readiness.send_block.get_untracked() {
        actions.show_toast.run((
            String::from(reason),
            signals.attachments.has_failed_untracked(),
        ));
        return;
    }
    if readiness.has_payload.get_untracked()
        && readiness.has_model.get_untracked()
        && !signals.sending.get_untracked()
        && !readiness.updating_worktree.get_untracked()
    {
        actions.send.run(delivery_mode);
    }
}

fn handle_composer_keydown(
    event: &KeyboardEvent,
    consent: Option<HarnessConsentCtx>,
    signals: &ComposerSignals,
    actions: ComposerActions,
    readiness: ComposerReadiness,
    slash: SlashMenuState,
    textarea_ref: &NodeRef<Textarea>,
) {
    if consent.is_some_and(|ctx| ctx.is_unlock_open())
        || signals.deleting_active.get_untracked()
        || event.is_composing()
    {
        return;
    }
    let modifiers = KeyModifiers::from_event(event);
    if is_newline_shortcut(&event.key(), &event.code(), modifiers) {
        event.prevent_default();
        if let Some(el) = textarea_ref.try_get_untracked().flatten() {
            let (next, next_caret) = insert_newline_in_textarea(&el);
            signals.command_error.set(None);
            signals.draft_text.set(next.clone());
            signals.draft_sync.set_body(next);
            if actions.dictation.phase.get_untracked().is_recording() {
                signals.draft_sync.flush_now();
                actions.dictation.update_insert_offset(next_caret);
            }
        }
        return;
    }
    if signals.open_popover.get_untracked() == ComposerPopover::SlashCommands
        && handle_slash_popover_keydown(event, signals, slash, textarea_ref)
    {
        return;
    }
    if signals.activity.get_untracked().turn_running
        && is_steer_shortcut(&event.key(), &event.code(), modifiers)
    {
        event.prevent_default();
        trigger_composer_submit(signals, actions, readiness, MessageDeliveryMode::Steer);
    } else if event.key() == "Enter" && enter_sends_message(modifiers, device_pointer_precision()) {
        event.prevent_default();
        trigger_composer_submit(signals, actions, readiness, MessageDeliveryMode::Queue);
    } else if event.key() == "Escape"
        && signals.open_popover.get_untracked() != ComposerPopover::None
    {
        event.prevent_default();
        signals.open_popover.set(ComposerPopover::None);
    }
}

fn resolve_active_model(
    catalog: Option<&ManagerCatalogResponse>,
    selected_harness: Option<&HarnessId>,
    selected_model_id: &str,
) -> Option<ManagerModelDto> {
    let wanted_harness = selected_harness?;
    let trimmed_id = selected_model_id.trim();
    if trimmed_id.is_empty() {
        return None;
    }
    if let Some(found) = catalog.and_then(|cat| {
        cat.models
            .iter()
            .find(|model| model.harness == *wanted_harness && model.id == trimmed_id)
            .cloned()
    }) {
        return Some(found);
    }
    if catalog.is_some_and(|cat| {
        cat.enforce_allowlist || cat.is_model_disabled(wanted_harness, trimmed_id)
    }) {
        return None;
    }
    normalize_custom_model_slug(selected_model_id)
        .map(|slug| custom_model_dto(catalog, wanted_harness, slug))
}

fn derive_active_model(signals: &ComposerSignals) -> Memo<Option<ManagerModelDto>> {
    let selected_harness = signals.selected_harness;
    let selected_model_id = signals.selected_model_id;
    let catalog = signals.catalog;
    Memo::new(move |_| {
        let wanted_harness = selected_harness.get();
        let wanted_id = selected_model_id.get();
        catalog.with(|cat| resolve_active_model(cat.as_ref(), wanted_harness.as_ref(), &wanted_id))
    })
}

const fn composer_shell_class(phase: DictatePhase, dragging: bool) -> &'static str {
    if dragging {
        "relative w-full rounded-[16px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1.5px_var(--border-strong),0_22px_48px_-16px_var(--shade)] transition-shadow flex flex-col"
    } else if phase.is_recording() {
        "relative w-full rounded-[16px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--danger-ring),0_18px_42px_-20px_var(--shade)] focus-within:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--danger-ring),0_22px_48px_-18px_var(--shade)] transition-shadow flex flex-col"
    } else if phase.is_paused_or_prompt() {
        "relative w-full rounded-[16px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--info-ring),0_18px_42px_-20px_var(--shade)] focus-within:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--info-ring),0_22px_48px_-18px_var(--shade)] transition-shadow flex flex-col"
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
        DictatePhase::PausedForRestart => "Dictation paused — waiting for update…",
        DictatePhase::ResumePrompt => {
            "Dictation paused after update. Activate Resume dictation to continue."
        }
    }
}

#[component]
fn DictationLiveBanner(
    dictation: ManagerDictation,
    draft_text: RwSignal<String>,
    textarea_ref: NodeRef<Textarea>,
) -> impl IntoView {
    let inserting_mid_draft = Memo::new(move |_| {
        dictation.phase.get().is_recording()
            && dictation
                .insert_offset
                .get()
                .is_some_and(|offset| draft_text.with(|text| offset < text.encode_utf16().count()))
    });

    view! {
        <span class="sr-only" role="status" aria-live="polite">
            {move || dictation_phase_announcement(dictation.phase.get())}
        </span>
        <Show when=move || dictation.phase.get().is_active()>
            {move || match dictation.phase.get() {
                DictatePhase::Preparing | DictatePhase::Listening | DictatePhase::Finishing => {
                    let phase = dictation.phase.get();
                    view! {
                        <div class="flex items-center justify-between gap-2 px-3.5 pt-2.5 pb-0 text-[12px]">
                            <span class="inline-flex items-center gap-1.5 h-6 px-2 rounded-full bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] font-medium">
                                {match phase {
                                    DictatePhase::Preparing | DictatePhase::Finishing => view! {
                                        <Spinner class="!w-3 !h-3 flex-none" />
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
                                    DictatePhase::Idle
                                    | DictatePhase::PausedForRestart
                                    | DictatePhase::ResumePrompt => ().into_any(),
                                }}
                            </span>
                            <Show when=move || inserting_mid_draft.get()>
                                <span class="text-[11.5px] text-text-muted">"Inserting at cursor"</span>
                            </Show>
                        </div>
                    }
                    .into_any()
                }
                DictatePhase::PausedForRestart => view! {
                    <div class="px-3 pt-2.5 pb-0">
                        <div
                            role="status"
                            class="bs-rim-left relative overflow-hidden flex items-center gap-2 pl-[11px] pr-2 py-2 rounded-[9px] text-[12.5px] leading-[1.35]"
                            data-tone=RimTone::Info.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <IconPause class="!w-3.5 !h-3.5 text-info flex-none" />
                            <span class="bs-shimmer-live flex-1 min-w-0 font-medium">
                                "Dictation paused — waiting for update…"
                            </span>
                            <button
                                type="button"
                                aria-label="Cancel paused dictation"
                                title="Cancel"
                                class="w-6 h-6 rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                on:mousedown=move |event| event.prevent_default()
                                on:click=move |_| dictation.cancel()
                            >
                                <IconClose class="!w-3 !h-3 [stroke-width:2]" />
                            </button>
                            <div
                                class=format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_INDETERMINATE}")
                                aria-hidden="true"
                            ></div>
                        </div>
                    </div>
                }
                .into_any(),
                DictatePhase::ResumePrompt => view! {
                    <div class="px-3 pt-2.5 pb-0">
                        <div
                            role="region"
                            aria-label="Resume dictation"
                            class="bs-rim-left flex items-center flex-wrap gap-2 pl-[11px] pr-2 py-1.5 rounded-[9px] text-[12.5px] leading-[1.35]"
                            data-tone=RimTone::Info.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <IconMic class="!w-3.5 !h-3.5 text-info flex-none" />
                            <span class="flex-1 min-w-0 text-text-strong font-medium">
                                "Dictation paused after update"
                            </span>
                            <div class="flex items-center gap-1.5 flex-none">
                                <button
                                    type="button"
                                    class="h-7 px-2.5 rounded-[7px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] hover:bg-surface-hi cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                    on:keydown=move |event: KeyboardEvent| {
                                        if event.key() == "Escape" {
                                            event.prevent_default();
                                            dictation.dismiss_resume_prompt();
                                            focus_textarea_ref(&textarea_ref);
                                        }
                                    }
                                    on:click=move |_| {
                                        dictation.resume_from_prompt(None);
                                        focus_textarea_ref(&textarea_ref);
                                    }
                                >
                                    <IconMic class="!w-3 !h-3 flex-none" />
                                    <span>"Resume dictation"</span>
                                </button>
                                <button
                                    type="button"
                                    data-dictation-dismiss="true"
                                    aria-label="Dismiss resume dictation prompt"
                                    class="h-7 px-2 rounded-[7px] inline-flex items-center text-[12px] text-text-muted hover:text-text-strong hover:bg-hover cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                    on:keydown=move |event: KeyboardEvent| {
                                        if event.key() == "Escape" {
                                            event.prevent_default();
                                            dictation.dismiss_resume_prompt();
                                            focus_textarea_ref(&textarea_ref);
                                        }
                                    }
                                    on:click=move |_| {
                                        dictation.dismiss_resume_prompt();
                                        focus_textarea_ref(&textarea_ref);
                                    }
                                >
                                    "Dismiss"
                                </button>
                            </div>
                        </div>
                    </div>
                }
                .into_any(),
                DictatePhase::Idle => ().into_any(),
            }}
        </Show>
    }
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

fn sync_insert_offset_from_textarea(
    textarea_ref: &NodeRef<Textarea>,
    dictation: ManagerDictation,
    text_changed: bool,
) {
    if !dictation.phase.get_untracked().is_recording() {
        return;
    }
    if let Some(el) = textarea_ref.try_get_untracked().flatten()
        && let Some(pos) = read_textarea_caret(&el)
        && (text_changed || dictation.insert_offset.get_untracked() != Some(pos))
    {
        dictation.update_insert_offset(pos);
    }
}

#[component]
fn ComposerTopStrip(
    quotes: RwSignal<Vec<String>>,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || !quotes.with(Vec::is_empty) || attachments.has_any()>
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
                                        <div
                                            class="bs-rim-left flex items-start gap-2 pl-[11px] pr-[9px] py-[7px] rounded-[9px] text-[12.5px] leading-[1.45] text-text-muted"
                                            data-tone=RimTone::Neutral.as_data_tone()
                                            on:pointermove=move |event| update_rim_pointer(&event)
                                        >
                                            <IconQuote class="!w-[13px] !h-[13px] mt-0.5 text-text-muted flex-none" />
                                            <span class="flex-1 min-w-0 line-clamp-2 [overflow-wrap:anywhere]">
                                                {quote}
                                            </span>
                                            <button
                                                type="button"
                                                disabled=move || disabled.get()
                                                aria-label="Remove quote"
                                                title="Remove quote"
                                                class="w-5 h-5 rounded-[5px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default transition-colors"
                                                on:click=move |_| {
                                                    if disabled.get_untracked() {
                                                        return;
                                                    }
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

                <StagedAttachmentStrip attachments=attachments disabled=disabled />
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

pub(in crate::manager) fn toggle_composer_popover(
    open_popover: RwSignal<ComposerPopover>,
    target: ComposerPopover,
    close_stage_popovers: Callback<()>,
) {
    let opening = open_popover.get_untracked() != target;
    if opening {
        close_stage_popovers.run(());
    }
    open_popover.set(if opening {
        target
    } else {
        ComposerPopover::None
    });
}

#[component]
fn ComposerLeftBar(
    signals: StoredValue<ComposerSignals>,
    actions: ComposerActions,
    active_model: Memo<Option<ManagerModelDto>>,
    textarea_ref: NodeRef<Textarea>,
) -> impl IntoView {
    let sig = signals.get_value();
    let file_picker_ref = NodeRef::<Input>::new();
    let toggle_popover = move |target: ComposerPopover| {
        if sig.deleting_active.get_untracked() {
            return;
        }
        toggle_composer_popover(sig.open_popover, target, actions.close_stage_popovers);
    };

    let on_pick_files = move || {
        let disabled = sig.deleting_active.get_untracked();
        attach_picked_files(&file_picker_ref, sig.attachments, disabled);
        if !disabled {
            focus_textarea_ref(&textarea_ref);
        }
    };

    let has_efforts = Memo::new(move |_| {
        active_model.with(|m| {
            m.as_ref()
                .is_some_and(|item| !item.supported_efforts.is_empty())
        })
    });

    view! {
        <div class="flex items-center gap-1.5 max-md:gap-0 min-w-0 flex-1">
            <input
                node_ref=file_picker_ref
                type="file"
                multiple
                disabled=move || sig.deleting_active.get()
                class="hidden"
                tabindex="-1"
                aria-hidden="true"
                on:change=move |_| on_pick_files()
            />
            <button
                type="button"
                disabled=move || sig.deleting_active.get()
                aria-label="Attach files"
                title="Attach files"
                class="group w-8 h-8 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-none"
                on:mousedown=move |event| event.prevent_default()
                on:click=move |_| {
                    if sig.deleting_active.get_untracked() {
                        return;
                    }
                    sig.open_popover.set(ComposerPopover::None);
                    if let Some(picker) = file_picker_ref.get_untracked() {
                        picker.click();
                    }
                }
            >
                <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-hover group-[:enabled:hover]:bg-active group-[:enabled:hover]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 text-text-muted group-[:enabled:hover]:text-text-strong transition-colors">
                    <IconPaperclip class="!w-3.5 !h-3.5" />
                </span>
            </button>

            <DictateButton
                dictation=actions.dictation
                textarea_ref=textarea_ref
                disabled=sig.deleting_active
            />

            <div class="inline-flex items-center min-w-0 flex-[0_1_auto] max-w-full ml-0.5 md:contents">
                <ModelTriggerButton
                    signals=signals
                    active_model=active_model
                    has_efforts=has_efforts
                    textarea_ref=textarea_ref
                    on_toggle=Callback::new(move |()| toggle_popover(ComposerPopover::Model))
                    on_select=actions.select_model
                    on_refresh=actions.refresh_catalog
                />

                <Show when=move || has_efforts.get()>
                    <span
                        class="flex md:hidden items-center h-8 bg-hover flex-none"
                        aria-hidden="true"
                    >
                        <span class="block w-px h-3 bg-border-strong"></span>
                    </span>
                    <EffortTriggerButton
                        signals=signals
                        active_model=active_model
                        textarea_ref=textarea_ref
                        on_toggle=Callback::new(move |()| toggle_popover(ComposerPopover::Effort))
                        on_select=actions.select_effort
                    />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn DictateButton(
    dictation: ManagerDictation,
    textarea_ref: NodeRef<Textarea>,
    disabled: Memo<bool>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            disabled=move || disabled.get()
            aria-pressed=move || if dictation.phase.get().is_recording() { "true" } else { "false" }
            aria-label=move || match dictation.phase.get() {
                DictatePhase::Idle => "Dictate message",
                DictatePhase::ResumePrompt => "Resume dictation",
                DictatePhase::PausedForRestart => "Cancel paused dictation",
                DictatePhase::Preparing | DictatePhase::Listening | DictatePhase::Finishing => {
                    "Stop dictation"
                }
            }
            title=move || match dictation.phase.get() {
                DictatePhase::Idle => "Dictate message",
                DictatePhase::ResumePrompt => "Resume dictation",
                DictatePhase::PausedForRestart => "Cancel paused dictation",
                DictatePhase::Preparing | DictatePhase::Listening | DictatePhase::Finishing => {
                    "Stop dictation"
                }
            }
            class=move || match dictation.phase.get() {
                DictatePhase::Preparing | DictatePhase::Listening | DictatePhase::Finishing => {
                    "group h-8 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-none"
                }
                DictatePhase::PausedForRestart | DictatePhase::ResumePrompt | DictatePhase::Idle => {
                    "group w-8 h-8 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-none"
                }
            }
            on:mousedown=move |event| event.prevent_default()
            on:click=move |_| {
                if disabled.get_untracked() {
                    return;
                }
                let phase = dictation.phase.get_untracked();
                let starting = matches!(phase, DictatePhase::Idle | DictatePhase::ResumePrompt);
                let anchor = if starting {
                    focused_textarea_caret(&textarea_ref)
                } else {
                    None
                };
                dictation.toggle_at(anchor);
                if starting && dictation.phase.get_untracked().is_recording() {
                    focus_textarea_ref(&textarea_ref);
                }
            }
        >
            <span class=move || dictate_visual_class(dictation.phase.get())>
                {move || match dictation.phase.get() {
                    DictatePhase::Idle | DictatePhase::ResumePrompt => {
                        view! { <IconMic class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                    DictatePhase::PausedForRestart => {
                        view! { <IconPause class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                    DictatePhase::Preparing | DictatePhase::Finishing => {
                        view! { <Spinner class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                    DictatePhase::Listening => view! {
                        <span
                            class="w-[7px] h-[7px] rounded-full bg-danger flex-none motion-safe:animate-live-pulse max-md:hidden"
                            aria-hidden="true"
                        ></span>
                        <span class="font-mono text-[11.5px] font-semibold tabular-nums min-w-[30px] text-center max-md:hidden">
                            {move || format_elapsed(dictation.elapsed_secs.get())}
                        </span>
                        <IconStop class="!w-3 !h-3 fill-current" />
                    }
                    .into_any(),
                }}
            </span>
        </button>
    }
}

const fn dictate_visual_class(phase: DictatePhase) -> &'static str {
    match phase {
        DictatePhase::Preparing | DictatePhase::Listening | DictatePhase::Finishing => {
            "h-8 px-2.5 max-md:w-8 max-md:px-0 rounded-[8px] inline-flex items-center justify-center gap-1.5 max-md:gap-0 bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-colors"
        }
        DictatePhase::PausedForRestart | DictatePhase::ResumePrompt => {
            "w-8 h-8 rounded-[8px] inline-flex items-center justify-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-colors"
        }
        DictatePhase::Idle => {
            "w-8 h-8 rounded-[8px] inline-flex items-center justify-center bg-hover group-[:enabled:hover]:bg-active group-[:enabled:hover]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 text-text-muted group-[:enabled:hover]:text-text-strong transition-colors"
        }
    }
}

fn model_trigger_meta(provider: Option<&str>, context: Option<&str>) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    if let Some(provider) = provider.map(str::trim).filter(|value| !value.is_empty()) {
        parts.push(provider);
    }
    if let Some(ctx) = context.map(str::trim).filter(|value| !value.is_empty()) {
        parts.push(ctx);
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("· {}", parts.join(" · ")))
    }
}

fn model_trigger_aria_label(model: Option<&ManagerModelDto>) -> String {
    match model {
        Some(item) => match item
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(provider) => format!("Select model: {} ({provider})", item.name),
            None => format!("Select model: {}", item.name),
        },
        None => String::from("Select model"),
    }
}

fn model_trigger_title(model: Option<&ManagerModelDto>) -> Option<String> {
    let item = model?;
    match model_trigger_meta(item.provider.as_deref(), item.context.as_deref()) {
        Some(meta) => Some(format!("{} {meta}", item.name)),
        None => Some(item.name.clone()),
    }
}

#[component]
fn ModelTriggerButton(
    signals: StoredValue<ComposerSignals>,
    active_model: Memo<Option<ManagerModelDto>>,
    has_efforts: Memo<bool>,
    textarea_ref: NodeRef<Textarea>,
    on_toggle: Callback<()>,
    on_select: Callback<ManagerModelDto>,
    on_refresh: Callback<()>,
) -> impl IntoView {
    let signals = signals.get_value();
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
        <div class="relative max-md:static inline-flex flex-[0_1_auto] min-w-0">
            <button
                node_ref=trigger_ref
                type="button"
                disabled=move || signals.deleting_active.get()
                aria-haspopup="listbox"
                aria-expanded=move || if signals.open_popover.get() == ComposerPopover::Model { "true" } else { "false" }
                aria-label=move || active_model.with(|m| model_trigger_aria_label(m.as_ref()))
                title=move || active_model.with(|m| model_trigger_title(m.as_ref()))
                class="group inline-flex items-center h-8 max-md:h-11 [@media(pointer:coarse)]:min-h-11 min-w-0 max-w-full flex-[0_1_auto] cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-none"
                on:click=move |_| on_toggle.run(())
            >
                <span class=move || {
                    model_trigger_visual_class(
                        signals.open_popover.get() == ComposerPopover::Model,
                        has_efforts.get(),
                    )
                }>
                    <span class="font-semibold text-text-strong truncate max-w-[210px] max-md:max-w-none min-w-0">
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
                            let item = m.as_ref()?;
                            let label = model_trigger_meta(
                                item.provider.as_deref(),
                                item.context.as_deref(),
                            )?;
                            Some(view! {
                                <span class="text-[11.5px] text-text-muted whitespace-nowrap flex-none max-md:hidden">
                                    {label}
                                </span>
                            })
                        })
                    }}
                    <span class=move || {
                        if has_efforts.get() {
                            "inline-flex flex-none max-md:hidden"
                        } else {
                            "inline-flex flex-none"
                        }
                    }>
                        <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted" />
                    </span>
                </span>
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
    signals: StoredValue<ComposerSignals>,
    active_model: Memo<Option<ManagerModelDto>>,
    textarea_ref: NodeRef<Textarea>,
    on_toggle: Callback<()>,
    on_select: Callback<ReasoningEffortLevel>,
) -> impl IntoView {
    let signals = signals.get_value();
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
                disabled=move || signals.deleting_active.get()
                aria-haspopup="menu"
                aria-expanded=move || if signals.open_popover.get() == ComposerPopover::Effort { "true" } else { "false" }
                aria-label=move || format!("Reasoning effort: {}", effort_label(signals.selected_effort.get()))
                title=move || format!("Reasoning effort: {}", effort_label(signals.selected_effort.get()))
                class="group inline-flex items-center h-8 max-md:h-11 [@media(pointer:coarse)]:min-h-11 flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-none"
                on:click=move |_| on_toggle.run(())
            >
                <span class=move || {
                    effort_trigger_visual_class(
                        signals.open_popover.get() == ComposerPopover::Effort,
                    )
                }>
                    {move || {
                        let effort = signals.selected_effort.get();
                        let spec = active_model.with(|m| {
                            let supported = m
                                .as_ref()
                                .map_or(&[][..], |item| item.supported_efforts.as_slice());
                            effort_dial_spec(effort, supported)
                        });
                        view! { <EffortMeter spec=spec /> }
                    }}
                    <span class="text-[12.5px] font-medium text-text max-md:sr-only">
                        {move || effort_label(signals.selected_effort.get())}
                    </span>
                    <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted flex-none" />
                </span>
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

fn steer_shortcut_label_for_platform(platform: &str, user_agent: &str) -> &'static str {
    let platform_lower = platform.to_ascii_lowercase();
    let ua_lower = user_agent.to_ascii_lowercase();
    if platform_lower.contains("mac")
        || ua_lower.contains("mac os x")
        || ua_lower.contains("macintosh")
    {
        "⌥M"
    } else {
        "Alt+M"
    }
}

fn steer_shortcut_label() -> &'static str {
    let Some(navigator) = web_sys::window().map(|window| window.navigator()) else {
        return "Alt+M";
    };
    let platform = navigator.platform().unwrap_or_default();
    let user_agent = navigator.user_agent().unwrap_or_default();
    steer_shortcut_label_for_platform(&platform, &user_agent)
}

fn send_action_label(readiness: ComposerReadiness) -> &'static str {
    if readiness.updating_worktree.get() {
        "Updating worktree…"
    } else {
        readiness.send_block.get().unwrap_or("Send message")
    }
}

fn mobile_queue_action_label(readiness: ComposerReadiness) -> &'static str {
    if readiness.updating_worktree.get() {
        "Updating worktree…"
    } else {
        readiness.send_block.get().unwrap_or("Queue message")
    }
}

fn mobile_steer_action_label(readiness: ComposerReadiness) -> &'static str {
    if readiness.updating_worktree.get() {
        "Updating worktree…"
    } else {
        readiness.send_block.get().unwrap_or("Steer active turn")
    }
}

fn queue_action_label(readiness: ComposerReadiness) -> &'static str {
    if readiness.updating_worktree.get() {
        "Updating worktree…"
    } else {
        readiness
            .send_block
            .get()
            .unwrap_or("Queue message for end of turn (Enter)")
    }
}

fn steer_action_label(readiness: ComposerReadiness, shortcut_label: &'static str) -> &'static str {
    let default_label = if shortcut_label == "⌥M" {
        "Steer active turn (⌥M)"
    } else {
        "Steer active turn (Alt+M)"
    };
    if readiness.updating_worktree.get() {
        "Updating worktree…"
    } else {
        readiness.send_block.get().unwrap_or(default_label)
    }
}

fn derive_submit_disabled(signals: &ComposerSignals, readiness: ComposerReadiness) -> Memo<bool> {
    let sending = signals.sending;
    let deleting_active = signals.deleting_active;
    Memo::new(move |_| {
        !readiness.has_payload.get()
            || !readiness.has_model.get()
            || sending.get()
            || readiness.send_block.get().is_some()
            || deleting_active.get()
            || readiness.updating_worktree.get()
    })
}

#[component]
fn MobileInputActions(
    signals: StoredValue<ComposerSignals>,
    readiness: ComposerReadiness,
    submit_disabled: Memo<bool>,
    submit_layout: Memo<ComposerSubmitLayout>,
    on_send: Callback<MessageDeliveryMode>,
) -> impl IntoView {
    let sig = signals.get_value();
    let sending = sig.sending;
    let sending_mode = sig.sending_mode;

    view! {
        <Show when=move || submit_layout.get() != ComposerSubmitLayout::RunningStopOnly>
            <div class="flex md:hidden items-center self-end flex-none pr-1.5">
                <Show when=move || submit_layout.get() == ComposerSubmitLayout::IdleSend>
                    <button
                        type="button"
                        disabled=move || submit_disabled.get()
                        aria-label=move || send_action_label(readiness)
                        title=move || send_action_label(readiness)
                        class="group w-11 h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:cursor-default focus-visible:outline-none"
                        on:mousedown=move |event| event.prevent_default()
                        on:click=move |_| on_send.run(MessageDeliveryMode::Queue)
                    >
                        <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] group-[:enabled:hover]:bg-surface-hi group-disabled:bg-hover group-disabled:text-text-muted group-disabled:shadow-none group-disabled:opacity-55 group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-all">
                            <Show
                                when=move || sending.get()
                                fallback=|| view! { <IconSendHorizontal class="!w-3.5 !h-3.5" /> }
                            >
                                <Spinner class="!w-3.5 !h-3.5" />
                            </Show>
                        </span>
                    </button>
                </Show>
                <Show
                    when=move || {
                        submit_layout.get() == ComposerSubmitLayout::RunningQueueAndSteer
                    }
                >
                    <button
                        type="button"
                        disabled=move || submit_disabled.get()
                        aria-label=move || mobile_queue_action_label(readiness)
                        title=move || mobile_queue_action_label(readiness)
                        class="group w-11 h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:cursor-default focus-visible:outline-none"
                        on:mousedown=move |event| event.prevent_default()
                        on:click=move |_| on_send.run(MessageDeliveryMode::Queue)
                    >
                        <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-hover text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-[:enabled:hover]:bg-active group-disabled:bg-hover group-disabled:text-text-muted group-disabled:shadow-none group-disabled:opacity-50 group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-all">
                            <Show
                                when=move || sending_mode.get() == Some(MessageDeliveryMode::Queue)
                                fallback=|| view! { <IconClock class="!w-3.5 !h-3.5" /> }
                            >
                                <Spinner class="!w-3.5 !h-3.5" />
                            </Show>
                        </span>
                    </button>
                    <button
                        type="button"
                        disabled=move || submit_disabled.get()
                        aria-label=move || mobile_steer_action_label(readiness)
                        title=move || mobile_steer_action_label(readiness)
                        class="group w-11 h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:cursor-default focus-visible:outline-none"
                        on:mousedown=move |event| event.prevent_default()
                        on:click=move |_| on_send.run(MessageDeliveryMode::Steer)
                    >
                        <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] group-[:enabled:hover]:bg-surface-hi group-disabled:bg-hover group-disabled:text-text-muted group-disabled:shadow-none group-disabled:opacity-50 group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-all">
                            <Show
                                when=move || sending_mode.get() == Some(MessageDeliveryMode::Steer)
                                fallback=|| view! { <IconZap class="!w-3.5 !h-3.5" /> }
                            >
                                <Spinner class="!w-3.5 !h-3.5" />
                            </Show>
                        </span>
                    </button>
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn DesktopQueueSteerButtons(
    signals: StoredValue<ComposerSignals>,
    readiness: ComposerReadiness,
    submit_disabled: Memo<bool>,
    submit_layout: Memo<ComposerSubmitLayout>,
    on_send: Callback<MessageDeliveryMode>,
) -> impl IntoView {
    let sending_mode = signals.get_value().sending_mode;
    let shortcut_label = steer_shortcut_label();

    view! {
        <Show when=move || submit_layout.get() == ComposerSubmitLayout::RunningQueueAndSteer>
            <div class="hidden md:inline-flex items-center gap-1.5 flex-none">
                <button
                    type="button"
                    disabled=move || submit_disabled.get()
                    aria-label=move || queue_action_label(readiness)
                    title=move || queue_action_label(readiness)
                    class="h-8 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-hover text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] enabled:hover:bg-active disabled:bg-hover disabled:text-text-muted disabled:shadow-none disabled:opacity-50 flex-none cursor-pointer disabled:cursor-default transition-all focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:mousedown=move |event| event.prevent_default()
                    on:click=move |_| on_send.run(MessageDeliveryMode::Queue)
                >
                    <Show
                        when=move || sending_mode.get() == Some(MessageDeliveryMode::Queue)
                        fallback=|| view! { <IconClock class="!w-3.5 !h-3.5 flex-none" /> }
                    >
                        <Spinner class="!w-3.5 !h-3.5 flex-none" />
                    </Show>
                    <span>"Queue"</span>
                </button>
                <button
                    type="button"
                    disabled=move || submit_disabled.get()
                    aria-label=move || steer_action_label(readiness, shortcut_label)
                    title=move || steer_action_label(readiness, shortcut_label)
                    class="h-8 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] enabled:hover:bg-surface-hi disabled:bg-hover disabled:text-text-muted disabled:shadow-none disabled:opacity-50 flex-none cursor-pointer disabled:cursor-default transition-all focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:mousedown=move |event| event.prevent_default()
                    on:click=move |_| on_send.run(MessageDeliveryMode::Steer)
                >
                    <Show
                        when=move || sending_mode.get() == Some(MessageDeliveryMode::Steer)
                        fallback=|| view! { <IconZap class="!w-3.5 !h-3.5 flex-none" /> }
                    >
                        <Spinner class="!w-3.5 !h-3.5 flex-none" />
                    </Show>
                    <span>"Steer"</span>
                    <kbd class="font-mono text-[10.5px] text-text-muted font-normal">
                        {shortcut_label}
                    </kbd>
                </button>
            </div>
        </Show>
    }
}

#[component]
fn ComposerRightBar(
    signals: StoredValue<ComposerSignals>,
    readiness: ComposerReadiness,
    submit_disabled: Memo<bool>,
    submit_layout: Memo<ComposerSubmitLayout>,
    on_send: Callback<MessageDeliveryMode>,
    on_stop: Callback<()>,
) -> impl IntoView {
    let sig = signals.get_value();
    let activity = sig.activity;
    let sending = sig.sending;
    let stopping = sig.stopping;
    let deleting_active = sig.deleting_active;
    let stop_label = move || {
        if activity.get().turn_running {
            "Stop response"
        } else {
            "Stop background work"
        }
    };

    view! {
        <div class=move || {
            if activity.get().is_active() {
                "flex items-center gap-1.5 max-md:gap-0 flex-none"
            } else {
                "flex items-center gap-1.5 flex-none max-md:hidden"
            }
        }>
            <Show when=move || activity.get().is_active()>
                <button
                    type="button"
                    disabled=move || stopping.get() || deleting_active.get()
                    aria-label=stop_label
                    title=stop_label
                    class="group w-8 h-8 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 inline-flex items-center justify-center flex-none cursor-pointer disabled:opacity-50 disabled:cursor-default focus-visible:outline-none"
                    on:click=move |_| on_stop.run(())
                >
                    <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] group-[:enabled:hover]:bg-danger-bg group-[:enabled:hover]:text-danger-text group-[:enabled:hover]:shadow-[inset_0_0_0_1px_var(--danger-ring)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-colors">
                        <IconStop class="!w-3 !h-3 fill-current" />
                    </span>
                </button>
            </Show>
            <Show when=move || submit_layout.get() == ComposerSubmitLayout::IdleSend>
                <button
                    type="button"
                    disabled=move || submit_disabled.get()
                    aria-label=move || send_action_label(readiness)
                    title=move || send_action_label(readiness)
                    class="hidden md:inline-flex items-center justify-center group w-8 h-8 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 flex-none cursor-pointer disabled:cursor-default focus-visible:outline-none"
                    on:mousedown=move |event| event.prevent_default()
                    on:click=move |_| on_send.run(MessageDeliveryMode::Queue)
                >
                    <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] group-[:enabled:hover]:bg-surface-hi group-disabled:bg-hover group-disabled:text-text-muted group-disabled:shadow-none group-disabled:opacity-55 group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 transition-all">
                        <Show
                            when=move || sending.get()
                            fallback=|| view! { <IconSendHorizontal class="!w-3.5 !h-3.5" /> }
                        >
                            <Spinner class="!w-3.5 !h-3.5" />
                        </Show>
                    </span>
                </button>
            </Show>
            <DesktopQueueSteerButtons
                signals=signals
                readiness=readiness
                submit_disabled=submit_disabled
                submit_layout=submit_layout
                on_send=on_send
            />
        </div>
    }
}

const fn model_trigger_visual_class(expanded: bool, has_efforts: bool) -> &'static str {
    match (expanded, has_efforts) {
        (true, true) => {
            "h-8 px-2.5 max-md:pl-2.5 max-md:pr-2 rounded-[8px] max-md:rounded-r-none inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap min-w-0 max-w-full transition-colors"
        }
        (true, false) => {
            "h-8 px-2.5 max-md:pl-2.5 max-md:pr-2 rounded-[8px] inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap min-w-0 max-w-full transition-colors"
        }
        (false, true) => {
            "h-8 px-2.5 max-md:pl-2.5 max-md:pr-2 rounded-[8px] max-md:rounded-r-none inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text bg-hover group-[:enabled:hover]:bg-active group-[:enabled:hover]:text-text-strong group-[:enabled:hover]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap min-w-0 max-w-full transition-colors"
        }
        (false, false) => {
            "h-8 px-2.5 max-md:pl-2.5 max-md:pr-2 rounded-[8px] inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text bg-hover group-[:enabled:hover]:bg-active group-[:enabled:hover]:text-text-strong group-[:enabled:hover]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap min-w-0 max-w-full transition-colors"
        }
    }
}

const fn effort_trigger_visual_class(expanded: bool) -> &'static str {
    if expanded {
        "h-8 px-2.5 max-md:px-2 rounded-[8px] max-md:rounded-l-none inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap transition-colors"
    } else {
        "h-8 px-2.5 max-md:px-2 rounded-[8px] max-md:rounded-l-none inline-flex items-center gap-1.5 max-md:gap-1 text-[12.5px] max-md:text-[12px] font-medium text-text bg-hover group-[:enabled:hover]:bg-active group-[:enabled:hover]:text-text-strong group-[:enabled:hover]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] group-focus-visible:outline-2 group-focus-visible:outline-focus group-focus-visible:outline-offset-2 whitespace-nowrap transition-colors"
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, HarnessId, InvalidHarnessId,
        ManagerCatalogResponse, ManagerModelDto, MessageDeliveryMode, ReasoningEffortLevel,
        SendManagerMessageRequest,
    };

    use super::{
        ComposerSubmitLayout, KeyModifiers, PointerPrecision, composer_submit_layout,
        enter_sends_message, insert_newline_at_utf16_selection, is_newline_shortcut,
        is_steer_shortcut, model_trigger_aria_label, model_trigger_meta, model_trigger_title,
        resolve_active_model, steer_shortcut_label_for_platform,
    };

    #[test]
    fn model_trigger_helpers_include_provider_and_context() -> Result<(), InvalidHarnessId> {
        assert_eq!(
            model_trigger_meta(Some("openrouter"), Some("1M")).as_deref(),
            Some("· openrouter · 1M")
        );
        assert_eq!(
            model_trigger_meta(Some("openrouter"), None).as_deref(),
            Some("· openrouter")
        );
        assert_eq!(
            model_trigger_meta(None, Some("1M")).as_deref(),
            Some("· 1M")
        );
        assert_eq!(model_trigger_meta(None, None), None);
        assert_eq!(model_trigger_meta(Some("   "), Some("")), None);

        let pi = HarnessId::parse("pi")?;
        let with_provider = ManagerModelDto {
            id: String::from("openrouter/minimax/minimax-m2.5"),
            name: String::from("MiniMax M2.5"),
            harness: pi.clone(),
            provider: Some(String::from("openrouter")),
            context: Some(String::from("1M")),
            default_effort: ReasoningEffortLevel::High,
            supported_efforts: vec![ReasoningEffortLevel::High],
        };
        assert_eq!(
            model_trigger_aria_label(Some(&with_provider)),
            "Select model: MiniMax M2.5 (openrouter)"
        );
        assert_eq!(
            model_trigger_title(Some(&with_provider)).as_deref(),
            Some("MiniMax M2.5 · openrouter · 1M")
        );

        let without_provider = ManagerModelDto {
            id: String::from("gemini-neon"),
            name: String::from("Gemini Neon"),
            harness: pi.clone(),
            provider: None,
            context: Some(String::from("1M")),
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: vec![ReasoningEffortLevel::Medium],
        };
        assert_eq!(
            model_trigger_aria_label(Some(&without_provider)),
            "Select model: Gemini Neon"
        );
        assert_eq!(
            model_trigger_title(Some(&without_provider)).as_deref(),
            Some("Gemini Neon · 1M")
        );

        let minimal = ManagerModelDto {
            id: String::from("codex"),
            name: String::from("Codex"),
            harness: pi,
            provider: None,
            context: None,
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: vec![ReasoningEffortLevel::Medium],
        };
        assert_eq!(
            model_trigger_title(Some(&minimal)).as_deref(),
            Some("Codex")
        );
        assert_eq!(model_trigger_aria_label(None), "Select model");
        assert_eq!(model_trigger_title(None), None);
        Ok(())
    }

    #[test]
    fn resolves_custom_model_slug_with_harness_derived_efforts() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let catalog = ManagerCatalogResponse {
            harnesses: Vec::new(),
            models: vec![ManagerModelDto {
                id: String::from("claude-sonnet-4-6"),
                name: String::from("Claude Sonnet 4.6"),
                harness: cc.clone(),
                provider: None,
                context: Some(String::from("200k")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
            }],
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        };

        let custom = resolve_active_model(
            Some(&catalog),
            Some(&cc),
            "deepseek/deepseek-v4.1-flash-1214",
        );
        assert_eq!(
            custom,
            Some(ManagerModelDto {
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
            })
        );

        let without_catalog =
            resolve_active_model(None, Some(&cc), "deepseek/deepseek-v4.1-flash-1214");
        assert_eq!(
            without_catalog,
            Some(ManagerModelDto {
                id: String::from("deepseek/deepseek-v4.1-flash-1214"),
                name: String::from("deepseek/deepseek-v4.1-flash-1214"),
                harness: cc.clone(),
                provider: None,
                context: None,
                default_effort: CUSTOM_MODEL_DEFAULT_EFFORT,
                supported_efforts: CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec(),
            })
        );

        assert_eq!(resolve_active_model(Some(&catalog), Some(&cc), ""), None);
        assert_eq!(
            resolve_active_model(Some(&catalog), Some(&cc), "bad slug"),
            None
        );
        assert_eq!(
            resolve_active_model(Some(&catalog), None, "deepseek/deepseek-v4.1-flash-1214"),
            None
        );
        Ok(())
    }

    #[test]
    fn steer_shortcut_matches_alt_m_and_macos_option_m_code() {
        assert!(is_steer_shortcut("m", "KeyM", KeyModifiers::ALT));
        assert!(is_steer_shortcut("M", "KeyM", KeyModifiers::ALT));
        assert!(is_steer_shortcut("µ", "KeyM", KeyModifiers::ALT));
        assert!(is_steer_shortcut("m", "", KeyModifiers::ALT));
        assert!(!is_steer_shortcut("m", "KeyM", KeyModifiers::default()));
        assert!(!is_steer_shortcut(
            "m",
            "KeyM",
            KeyModifiers::ALT.union(KeyModifiers::CTRL)
        ));
        assert!(!is_steer_shortcut(
            "m",
            "KeyM",
            KeyModifiers::ALT.union(KeyModifiers::META)
        ));
        assert!(!is_steer_shortcut("Enter", "Enter", KeyModifiers::ALT));
    }

    #[test]
    fn composer_submit_layout_switches_between_idle_stop_only_and_queue_steer() {
        assert_eq!(
            composer_submit_layout(false, false),
            ComposerSubmitLayout::IdleSend
        );
        assert_eq!(
            composer_submit_layout(false, true),
            ComposerSubmitLayout::IdleSend
        );
        assert_eq!(
            composer_submit_layout(true, false),
            ComposerSubmitLayout::RunningStopOnly
        );
        assert_eq!(
            composer_submit_layout(true, true),
            ComposerSubmitLayout::RunningQueueAndSteer
        );
    }

    #[test]
    fn send_manager_message_request_serializes_queue_and_steer_modes()
    -> Result<(), serde_json::Error> {
        let queue_req = SendManagerMessageRequest {
            conversation_id: Some(7),
            content: String::from("after turn"),
            attachment_ids: Vec::new(),
            harness: None,
            model: None,
            reasoning_effort: None,
            delivery_mode: MessageDeliveryMode::Queue,
            draft_target_id: None,
            draft_revision: None,
        };
        let steer_req = SendManagerMessageRequest {
            delivery_mode: MessageDeliveryMode::Steer,
            ..queue_req.clone()
        };
        assert!(serde_json::to_string(&queue_req)?.contains(r#""delivery_mode":"queue""#));
        assert!(serde_json::to_string(&steer_req)?.contains(r#""delivery_mode":"steer""#));
        Ok(())
    }

    #[test]
    fn steer_shortcut_label_formats_macos_and_other_platforms() {
        assert_eq!(steer_shortcut_label_for_platform("MacIntel", ""), "⌥M");
        assert_eq!(
            steer_shortcut_label_for_platform(
                "",
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"
            ),
            "⌥M"
        );
        assert_eq!(
            steer_shortcut_label_for_platform("Linux x86_64", "Mozilla/5.0 (X11; Linux x86_64)"),
            "Alt+M"
        );
        assert_eq!(steer_shortcut_label_for_platform("Win32", ""), "Alt+M");
    }

    #[test]
    fn enter_send_disabled_on_coarse_pointer_and_modified_enter() {
        assert!(enter_sends_message(
            KeyModifiers::default(),
            PointerPrecision::Fine
        ));
        assert!(!enter_sends_message(
            KeyModifiers::default(),
            PointerPrecision::Coarse
        ));
        assert!(!enter_sends_message(
            KeyModifiers::SHIFT,
            PointerPrecision::Fine
        ));
        assert!(!enter_sends_message(
            KeyModifiers::CTRL,
            PointerPrecision::Fine
        ));
        assert!(!enter_sends_message(
            KeyModifiers::META,
            PointerPrecision::Fine
        ));
        assert!(!enter_sends_message(
            KeyModifiers::ALT,
            PointerPrecision::Fine
        ));
    }

    #[test]
    fn ctrl_j_shortcut_matches_only_unmodified_ctrl_j() {
        assert!(is_newline_shortcut("j", "KeyJ", KeyModifiers::CTRL));
        assert!(is_newline_shortcut("J", "KeyJ", KeyModifiers::CTRL));
        assert!(is_newline_shortcut("\n", "KeyJ", KeyModifiers::CTRL));
        assert!(!is_newline_shortcut("j", "KeyJ", KeyModifiers::default()));
        assert!(!is_newline_shortcut(
            "j",
            "KeyJ",
            KeyModifiers::CTRL.union(KeyModifiers::META)
        ));
        assert!(!is_newline_shortcut(
            "j",
            "KeyJ",
            KeyModifiers::CTRL.union(KeyModifiers::ALT)
        ));
        assert!(!is_newline_shortcut(
            "j",
            "KeyJ",
            KeyModifiers::CTRL.union(KeyModifiers::SHIFT)
        ));
        assert!(!is_newline_shortcut("k", "KeyK", KeyModifiers::CTRL));
    }

    #[test]
    fn insert_newline_at_utf16_selection_handles_caret_ranges_and_emojis() {
        assert_eq!(
            insert_newline_at_utf16_selection("", 0, 0),
            (String::from("\n"), 1)
        );
        assert_eq!(
            insert_newline_at_utf16_selection("hello world", 5, 5),
            (String::from("hello\n world"), 6)
        );
        assert_eq!(
            insert_newline_at_utf16_selection("hello world", 5, 6),
            (String::from("hello\nworld"), 6)
        );
        assert_eq!(
            insert_newline_at_utf16_selection("hello world", 11, 5),
            (String::from("hello\n"), 6)
        );
        assert_eq!(
            insert_newline_at_utf16_selection("hi 🚀 there", 5, 5),
            (String::from("hi 🚀\n there"), 6)
        );
        assert_eq!(
            insert_newline_at_utf16_selection("hi 🚀 there", 4, 6),
            (String::from("hi 🚀\nthere"), 6)
        );
    }
}
