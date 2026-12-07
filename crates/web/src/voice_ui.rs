// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::icons::{
    IconAlertCircle, IconArrowDownToLine, IconDownload, IconLoaderCircle, IconMic, IconStop,
};
use crate::styles::{
    BTN, BTN_PRIMARY, COMPANION_DESKTOP_BASE, COMPANION_DESKTOP_BUSY, COMPANION_DESKTOP_IDLE,
    COMPANION_FOCUS, COMPANION_MOBILE_BASE, COMPANION_MOBILE_GLASS, COMPANION_MOTION, ISLAND,
    POP_SHEET,
};
use crate::voice::{VoiceController, VoiceFailure, VoicePhase, VoiceTrigger};

const MIC_DOWNLOAD_NOTCH: &str =
    "flex [clip-path:polygon(0_0,100%_0,100%_36%,70%_36%,70%_60%,54%_69%,54%_100%,0_100%)]";
const MIC_DOWNLOAD_ARROW: &str =
    "absolute -right-[3px] -bottom-[2px] !w-[11px] !h-[11px] ![stroke-width:2.55]";

const DESKTOP_LISTENING: &str = "w-auto px-2.5 bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer";
const DESKTOP_FAILED: &str =
    "w-9 bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer";

const MOBILE_DANGER: &str = "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring),0_14px_32px_-12px_var(--shade)]";

const METER_BAR: &str = "w-[3px] h-3.5 rounded-[1.5px] bg-current origin-center transition-transform duration-150 ease-out motion-reduce:transition-none";
const METER_BAR_SCALES: [&str; 4] = [
    "scale-y-[calc(0.3_+_0.45_*_var(--voice-level,0))]",
    "scale-y-[calc(0.3_+_0.7_*_var(--voice-level,0))]",
    "scale-y-[calc(0.3_+_0.6_*_var(--voice-level,0))]",
    "scale-y-[calc(0.3_+_0.4_*_var(--voice-level,0))]",
];

const POPOVER_BUTTON_SIZE: &str = "max-md:min-h-11 [@media(pointer:coarse)]:min-h-11";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IslandLook {
    Idle,
    Busy,
    Downloading,
    Listening,
    Failed,
}

impl IslandLook {
    const fn of(phase: &VoicePhase) -> Self {
        match phase {
            VoicePhase::Idle => Self::Idle,
            VoicePhase::Starting | VoicePhase::Loading | VoicePhase::Finishing => Self::Busy,
            VoicePhase::Downloading { .. } => Self::Downloading,
            VoicePhase::Listening => Self::Listening,
            VoicePhase::Error(_) => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Desktop,
    Mobile,
}

#[component]
pub fn VoiceCompanionDesktop(
    voice: VoiceController,
    active_tab_id: Memo<Option<String>>,
) -> impl IntoView {
    let look = Memo::new(move |_| voice.phase.with(IslandLook::of));
    let button_class = move || {
        let state = match look.get() {
            IslandLook::Idle => COMPANION_DESKTOP_IDLE,
            IslandLook::Busy | IslandLook::Downloading => COMPANION_DESKTOP_BUSY,
            IslandLook::Listening => DESKTOP_LISTENING,
            IslandLook::Failed => DESKTOP_FAILED,
        };
        format!("{COMPANION_DESKTOP_BASE} {state} {COMPANION_MOTION} {COMPANION_FOCUS}")
    };

    // Coarse-pointer tablets at desktop width show the extra-keys bar, which carries the mobile
    // control, so this one hides there to never show two microphone buttons.
    view! {
        <div class=format!("{ISLAND} p-[5px] flex-none relative [@media(pointer:coarse)]:hidden")>
            <Show when=move || look.get() == IslandLook::Failed>
                <VoiceErrorPopover
                    voice=voice
                    active_tab_id=active_tab_id
                    placement="absolute right-0 bottom-[calc(100%+8px)] min-w-[236px] max-w-[300px]"
                />
            </Show>
            <VoiceButton voice=voice active_tab_id=active_tab_id button_class=Signal::derive(button_class)>
                <IslandContent voice=voice look=look surface=Surface::Desktop />
            </VoiceButton>
        </div>
    }
}

#[component]
pub fn VoiceCompanionMobile(
    voice: VoiceController,
    active_tab_id: Memo<Option<String>>,
) -> impl IntoView {
    let look = Memo::new(move |_| voice.phase.with(IslandLook::of));
    let button_class = move || {
        let state = match look.get() {
            IslandLook::Idle => format!("w-11 {COMPANION_MOBILE_GLASS}"),
            IslandLook::Busy | IslandLook::Downloading => {
                format!("w-auto px-3 {COMPANION_MOBILE_GLASS}")
            }
            IslandLook::Listening => format!("w-auto px-3 {MOBILE_DANGER}"),
            IslandLook::Failed => format!("w-11 {MOBILE_DANGER}"),
        };
        format!("{COMPANION_MOBILE_BASE} {state} {COMPANION_MOTION} {COMPANION_FOCUS}")
    };

    view! {
        <div class="relative">
            <Show when=move || look.get() == IslandLook::Failed>
                <VoiceErrorPopover
                    voice=voice
                    active_tab_id=active_tab_id
                    placement="absolute left-0 bottom-[calc(100%+8px)] w-[min(260px,calc(100vw-72px))]"
                />
            </Show>
            <VoiceButton voice=voice active_tab_id=active_tab_id button_class=Signal::derive(button_class)>
                <IslandContent voice=voice look=look surface=Surface::Mobile />
            </VoiceButton>
        </div>
    }
}

#[component]
fn VoiceButton(
    voice: VoiceController,
    active_tab_id: Memo<Option<String>>,
    button_class: Signal<String>,
    children: Children,
) -> impl IntoView {
    let action = Memo::new(move |_| {
        let needs_download = voice.model.needs_download();
        voice
            .phase
            .with(|phase| VoiceButtonAction::of(phase, needs_download))
    });
    view! {
        <button
            type="button"
            class=button_class
            title=move || action.get().title()
            aria-label=move || action.get().label()
            on:mousedown=|event| event.prevent_default()
            on:click=move |_| {
                if let Some(tab_id) = active_tab_id.get_untracked() {
                    voice.toggle_tap(&tab_id);
                }
            }
        >
            {children()}
        </button>
    }
}

#[component]
fn IslandContent(
    voice: VoiceController,
    look: Memo<IslandLook>,
    surface: Surface,
) -> impl IntoView {
    let percent = Memo::new(move |_| voice.phase.with(download_percent));
    move || {
        match look.get() {
        IslandLook::Idle | IslandLook::Failed => {
            if voice.model.needs_download() {
                view! { <MicDownloadIcon /> }.into_any()
            } else {
                view! { <IconMic /> }.into_any()
            }
        }
        IslandLook::Busy => view! {
            <IconLoaderCircle class="!w-3.5 !h-3.5 motion-safe:animate-[spin_2.4s_linear_infinite]" />
            <span>{move || voice.phase.with(busy_label)}</span>
        }
        .into_any(),
        IslandLook::Downloading => view! {
            <IconDownload class="!w-3.5 !h-3.5" />
            <span>"Model"</span>
            <span class="tabular-nums min-w-[3ch] text-right">{move || format!("{}%", percent.get().unwrap_or(0))}</span>
        }
        .into_any(),
        IslandLook::Listening => match surface {
            Surface::Desktop => view! {
                <Show when=move || voice.trigger.get() == VoiceTrigger::Tap>
                    <IconStop class="!w-3.5 !h-3.5" />
                </Show>
                <LevelMeter level=voice.level />
                <span>"Listening"</span>
                <Show when=move || voice.trigger.get() == VoiceTrigger::Hold>
                    <kbd class="font-mono text-[11px] px-1.5 py-0.5 rounded-[5px] bg-surface-hi text-text shadow-[inset_0_0_0_1px_var(--border-strong)]">
                        "Ctrl+Space"
                    </kbd>
                </Show>
            }
            .into_any(),
            Surface::Mobile => view! {
                <IconStop class="!w-3.5 !h-3.5" />
                <LevelMeter level=voice.level />
                <span>"Stop"</span>
            }
            .into_any(),
        },
    }
    }
}

#[component]
fn MicDownloadIcon() -> impl IntoView {
    view! {
        <span class="relative inline-flex flex-none w-4 h-4">
            <span class=MIC_DOWNLOAD_NOTCH>
                <IconMic />
            </span>
            <IconArrowDownToLine class=MIC_DOWNLOAD_ARROW />
        </span>
    }
}

#[component]
fn LevelMeter(level: ReadSignal<f32>) -> impl IntoView {
    view! {
        <span
            class="h-3.5 flex-none inline-flex items-center gap-[2px]"
            aria-hidden="true"
            style:--voice-level=move || format!("{:.3}", level.get())
        >
            {METER_BAR_SCALES
                .iter()
                .map(|scale| view! { <span class=format!("{METER_BAR} {scale}")></span> })
                .collect_view()}
        </span>
    }
}

#[component]
fn VoiceErrorPopover(
    voice: VoiceController,
    active_tab_id: Memo<Option<String>>,
    placement: &'static str,
) -> impl IntoView {
    let message = move || {
        voice
            .phase
            .with(|phase| failure_of(phase).map(ToString::to_string))
    };
    let retryable = move || {
        voice
            .phase
            .with(|phase| failure_of(phase).is_some_and(VoiceFailure::is_retryable))
    };

    view! {
        <section
            role="alert"
            class=format!("{POP_SHEET} {placement} p-2.5 flex flex-col gap-2 z-50")
            on:mousedown=|event| event.prevent_default()
        >
            <div class="flex items-start gap-2">
                <IconAlertCircle class="mt-px text-danger-text" />
                <p class="min-w-0 text-[13px] leading-[1.45] text-text-strong">{message}</p>
            </div>
            <div class="flex justify-end gap-1.5">
                <button
                    type="button"
                    class=format!("{BTN} {POPOVER_BUTTON_SIZE}")
                    on:click=move |_| voice.dismiss_error()
                >
                    "Dismiss"
                </button>
                <Show when=retryable>
                    <button
                        type="button"
                        class=format!("{BTN_PRIMARY} {POPOVER_BUTTON_SIZE}")
                        on:click=move |_| {
                            if let Some(tab_id) = active_tab_id.get_untracked() {
                                voice.retry(&tab_id);
                            }
                        }
                    >
                        "Retry"
                    </button>
                </Show>
            </div>
        </section>
    }
}

fn failure_of(phase: &VoicePhase) -> Option<&VoiceFailure> {
    match phase {
        VoicePhase::Error(failure) => Some(failure),
        VoicePhase::Idle
        | VoicePhase::Starting
        | VoicePhase::Downloading { .. }
        | VoicePhase::Loading
        | VoicePhase::Listening
        | VoicePhase::Finishing => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceButtonAction {
    DownloadModel,
    StartDictation,
    Cancel,
    Stop,
}

impl VoiceButtonAction {
    const fn of(phase: &VoicePhase, needs_model_download: bool) -> Self {
        match phase {
            VoicePhase::Idle | VoicePhase::Error(_) if needs_model_download => Self::DownloadModel,
            VoicePhase::Idle | VoicePhase::Error(_) => Self::StartDictation,
            VoicePhase::Starting
            | VoicePhase::Downloading { .. }
            | VoicePhase::Loading
            | VoicePhase::Finishing => Self::Cancel,
            VoicePhase::Listening => Self::Stop,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::DownloadModel => "Download voice model",
            Self::StartDictation => "Start dictation",
            Self::Cancel => "Cancel dictation",
            Self::Stop => "Stop dictation",
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::DownloadModel => "Download voice model to dictate (click or hold Ctrl+Space)",
            Self::StartDictation => "Dictate (click to toggle, or hold Ctrl+Space)",
            Self::Cancel | Self::Stop => self.label(),
        }
    }
}

fn busy_label(phase: &VoicePhase) -> Option<&'static str> {
    match phase {
        VoicePhase::Starting => Some("Starting"),
        VoicePhase::Loading => Some("Loading"),
        VoicePhase::Finishing => Some("Finishing"),
        VoicePhase::Idle
        | VoicePhase::Downloading { .. }
        | VoicePhase::Listening
        | VoicePhase::Error(_) => None,
    }
}

fn download_percent(phase: &VoicePhase) -> Option<u8> {
    let VoicePhase::Downloading {
        bytes_done,
        bytes_total,
    } = *phase
    else {
        return None;
    };
    let percent = bytes_done
        .saturating_mul(100)
        .checked_div(bytes_total)
        .unwrap_or(0)
        .min(100);
    u8::try_from(percent).ok()
}
