// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{AuthorKindWire, TaskStatusWire, TaskTrackWire};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, KeyboardEvent};

use crate::board_fields::{SaveError, SaveState, SyncedText};
use crate::board_state::{
    BOARD_COLUMNS, BoardCtx, BoardMenu, TASK_TRACKS, TrackIcon, status_label, status_short_label,
    track_label,
};
use crate::icons::{IconBot, IconCheck, IconChevronDown, IconLink, IconUser};
use crate::styles::{FIELD, MENU_OPTION, PICKER, POP_SHEET, SEGMENT_GROUP, SEGMENT_OPTION};

pub fn blur_event_target(event: &KeyboardEvent) {
    if let Some(target) = event
        .current_target()
        .and_then(|target| target.dyn_into::<HtmlElement>().ok())
        && let Err(err) = target.blur()
    {
        web_sys::console::warn_2(&"blur failed".into(), &err);
    }
}

#[derive(Clone, Copy)]
pub enum TextSource {
    Draft(RwSignal<String>),
    Synced(SyncedText),
}

impl TextSource {
    fn shown(self) -> String {
        match self {
            Self::Draft(value) => value.get(),
            Self::Synced(text) => text.shown(),
        }
    }

    fn is_rejected(self) -> bool {
        match self {
            Self::Draft(_) => false,
            Self::Synced(text) => text.is_rejected(),
        }
    }

    fn focus(self) {
        if let Self::Synced(text) = self {
            text.focus();
        }
    }

    fn input(self, value: String) {
        match self {
            Self::Draft(draft) => draft.set(value),
            Self::Synced(text) => {
                text.input(value);
                text.schedule_autosave();
            }
        }
    }

    fn commit(self) {
        if let Self::Synced(text) = self {
            text.commit();
        }
    }

    const fn is_synced(self) -> bool {
        matches!(self, Self::Synced(_))
    }

    fn revert(self) {
        if let Self::Synced(text) = self {
            text.revert();
        }
    }
}

#[derive(Clone, Copy)]
pub struct FieldSaves {
    pub title: RwSignal<SaveState>,
    pub description: RwSignal<SaveState>,
    pub task_type: RwSignal<SaveState>,
    pub status: RwSignal<SaveState>,
    pub track: RwSignal<SaveState>,
    pub milestone: RwSignal<SaveState>,
}

impl FieldSaves {
    pub fn new() -> Self {
        Self {
            title: RwSignal::new(SaveState::Idle),
            description: RwSignal::new(SaveState::Idle),
            task_type: RwSignal::new(SaveState::Idle),
            status: RwSignal::new(SaveState::Idle),
            track: RwSignal::new(SaveState::Idle),
            milestone: RwSignal::new(SaveState::Idle),
        }
    }

    const fn signals(self) -> [RwSignal<SaveState>; 6] {
        [
            self.title,
            self.description,
            self.task_type,
            self.status,
            self.track,
            self.milestone,
        ]
    }

    pub fn any_saving(self) -> bool {
        self.signals()
            .into_iter()
            .any(|signal| signal.with(SaveState::is_saving))
    }

    pub fn aggregate_status(self) -> SaveState {
        let all = self.signals();
        if all.iter().any(|signal| signal.with(SaveState::is_saving)) {
            return SaveState::Saving;
        }
        if let Some(failure) = all.iter().find_map(|signal| {
            signal.with(|state| match state {
                SaveState::Failed(err) => Some(err.clone()),
                SaveState::Idle | SaveState::Saving | SaveState::Saved => None,
            })
        }) {
            return SaveState::Failed(failure);
        }
        if all
            .iter()
            .any(|signal| signal.with(|state| matches!(state, SaveState::Saved)))
        {
            return SaveState::Saved;
        }
        SaveState::Idle
    }
}

pub const HEADER: &str = "flex items-center gap-1.5 h-[46px] max-md:h-[54px] pl-4 pr-2.5 flex-none border-b border-divider";

pub const HEADER_KIND: &str = "inline-flex items-center gap-2 min-w-0 text-[12.5px] font-medium text-text-muted whitespace-nowrap";

pub const BODY: &str = "flex-1 min-h-0 overflow-y-auto overscroll-contain px-4 pt-4 pb-7 max-md:pb-10 flex flex-col gap-[20px] [scrollbar-width:thin] [&>*]:flex-none";

const PROP_LABEL: &str = "text-[12.5px] font-medium text-text-muted";

#[component]
pub fn TitleField(
    source: TextSource,
    save: RwSignal<SaveState>,
    placeholder: &'static str,
    #[prop(optional)] on_enter: Option<Callback<()>>,
    #[prop(optional)] on_input_change: Option<Callback<String>>,
    #[prop(optional)] on_revert: Option<Callback<()>>,
    #[prop(optional)] auto_focus: Option<Callback<(), bool>>,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    let textarea_ref = NodeRef::<html::Textarea>::new();
    if let Some(should_focus) = auto_focus {
        let focus_effect = Effect::new(move |_| {
            if !read_only.get()
                && let Some(element) = textarea_ref.get()
                && should_focus.run(())
            {
                request_animation_frame(move || {
                    if let Err(err) = element.focus() {
                        web_sys::console::warn_2(&"title focus failed".into(), &err);
                    }
                });
            }
        });
        on_cleanup(move || focus_effect.stop());
    }

    view! {
        <div class="flex flex-col gap-1.5">
            <textarea
                node_ref=textarea_ref
                class="block w-[calc(100%+12px)] -mx-1.5 -mt-1 px-1.5 py-1.5 rounded-lg resize-none field-sizing-content overflow-hidden bg-transparent font-display text-[18px] leading-[1.3] font-[640] tracking-[-0.014em] text-text-strong placeholder:text-text-faint placeholder:font-medium hover:bg-hover focus:outline-none focus:bg-field focus:shadow-[inset_0_0_0_1px_var(--focus)] aria-[invalid=true]:shadow-[inset_0_0_0_1px_var(--danger-text)] read-only:hover:bg-transparent read-only:cursor-default"
                rows="1"
                aria-label="Title"
                placeholder=placeholder
                readonly=move || read_only.get()
                aria-invalid=move || if source.is_rejected() || save.with(|state| state.failure_message().is_some()) { "true" } else { "false" }
                prop:value=move || source.shown()
                on:focus=move |_| {
                    if !read_only.get_untracked() {
                        source.focus();
                    }
                }
                on:input=move |event| {
                    if read_only.get_untracked() {
                        return;
                    }
                    if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                        save.set(SaveState::Idle);
                    }
                    let next = event_target_value(&event);
                    if let Some(cb) = on_input_change {
                        cb.run(next.clone());
                    }
                    source.input(next);
                }
                on:blur=move |_| {
                    if !read_only.get_untracked() {
                        source.commit();
                    }
                }
                on:keydown=move |event: KeyboardEvent| {
                    if read_only.get_untracked() {
                        return;
                    }
                    match event.key().as_str() {
                        "Enter" => {
                            event.prevent_default();
                            source.commit();
                            if let Some(callback) = on_enter {
                                callback.run(());
                            }
                        }
                        "Escape" if source.is_synced() => {
                            event.stop_propagation();
                            source.revert();
                            if let Some(cb) = on_revert {
                                cb.run(());
                            }
                        }
                        _ => {}
                    }
                }
            ></textarea>
            <SaveError state=save />
        </div>
    }
}

#[component]
pub fn DescriptionField(
    source: TextSource,
    save: RwSignal<SaveState>,
    placeholder: &'static str,
    #[prop(default = String::from("board-inspector-description"))] input_id: String,
    #[prop(optional)] on_input_change: Option<Callback<()>>,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    let is_synced = source.is_synced();
    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">
                    <label for=input_id.clone()>"Description"</label>
                </h3>
                {move || (is_synced && !read_only.get()).then(|| view! {
                    <span class="text-[11.2px] text-text-faint">"Auto-saves on pause & blur"</span>
                })}
            </div>
            <textarea
                id=input_id
                class=format!("block w-full min-h-[96px] px-[11px] py-2 rounded-[9px] resize-none field-sizing-content {FIELD} read-only:cursor-default")
                placeholder=placeholder
                readonly=move || read_only.get()
                prop:value=move || source.shown()
                on:focus=move |_| {
                    if !read_only.get_untracked() {
                        source.focus();
                    }
                }
                on:input=move |event| {
                    if !read_only.get_untracked() {
                        if let Some(cb) = on_input_change {
                            cb.run(());
                        }
                        source.input(event_target_value(&event));
                    }
                }
                on:blur=move |_| {
                    if !read_only.get_untracked() {
                        source.commit();
                    }
                }
                on:keydown=move |event: KeyboardEvent| {
                    if !read_only.get_untracked() && event.key() == "Escape" && source.is_synced() {
                        event.stop_propagation();
                        source.revert();
                    }
                }
            ></textarea>
            <SaveError state=save />
        </section>
    }
}

const STATUS_GROUP: &str = "grid grid-cols-5 md:flex w-full p-[3px] gap-0.5 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)]";

const STATUS_OPTION: &str = "min-w-0 md:flex-[1_1_auto] h-[30px] max-md:h-11 px-1 md:px-1.5 rounded-lg text-[12px] max-md:text-[11.5px] font-medium whitespace-nowrap overflow-hidden text-ellipsis text-text-muted hover:text-text-strong cursor-pointer aria-checked:bg-surface-hi aria-checked:text-text-strong aria-checked:font-semibold aria-checked:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus";

#[component]
pub fn StatusPicker(
    current: Signal<TaskStatusWire>,
    on_pick: Callback<TaskStatusWire>,
    save: RwSignal<SaveState>,
    #[prop(default = String::from("board-inspector-status"))] label_id: String,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id=label_id.clone() class=PROP_LABEL>"Status"</span>
            </div>
            <div
                class=STATUS_GROUP
                role="radiogroup"
                aria-labelledby=label_id
            >
                {BOARD_COLUMNS.into_iter().map(|status| {
                    let full = status_label(status);
                    let short = status_short_label(status);
                    let class = if status == TaskStatusWire::InReview {
                        format!("{STATUS_OPTION} aria-checked:!bg-review-bg aria-checked:!text-review aria-checked:!shadow-[inset_0_0_0_1px_var(--review-ring)] disabled:cursor-default disabled:opacity-80")
                    } else {
                        format!("{STATUS_OPTION} disabled:cursor-default disabled:opacity-80")
                    };
                    view! {
                        <button
                            type="button"
                            role="radio"
                            disabled=move || read_only.get()
                            aria-checked=move || if current.get() == status { "true" } else { "false" }
                            aria-label=full
                            class=class
                            on:click=move |_| {
                                if !read_only.get_untracked() {
                                    on_pick.run(status);
                                }
                            }
                        >
                            <span class="max-md:hidden">{full}</span>
                            <span class="md:hidden">{short}</span>
                        </button>
                    }
                }).collect_view()}
            </div>
            <SaveError state=save />
        </div>
    }
}

#[component]
pub fn TrackPicker(
    current: Signal<TaskTrackWire>,
    on_pick: Callback<TaskTrackWire>,
    save: RwSignal<SaveState>,
    #[prop(default = String::from("board-inspector-track"))] label_id: String,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id=label_id.clone() class=PROP_LABEL>"Track"</span>
            </div>
            <div
                class=SEGMENT_GROUP
                role="radiogroup"
                aria-labelledby=label_id
            >
                {TASK_TRACKS.into_iter().map(|track| {
                    let tone = if track == TaskTrackWire::Orchestrated {
                        "inline-flex items-center justify-center gap-1.5 aria-checked:!bg-info-bg aria-checked:!text-info aria-checked:!shadow-[inset_0_0_0_1px_var(--info-ring)] disabled:cursor-default disabled:opacity-80"
                    } else {
                        "inline-flex items-center justify-center gap-1.5 disabled:cursor-default disabled:opacity-80"
                    };
                    view! {
                        <button
                            type="button"
                            role="radio"
                            disabled=move || read_only.get()
                            aria-checked=move || if current.get() == track { "true" } else { "false" }
                            class=format!("{SEGMENT_OPTION} {tone}")
                            on:click=move |_| {
                                if !read_only.get_untracked() {
                                    on_pick.run(track);
                                }
                            }
                        >
                            <TrackIcon track=track class="!w-3 !h-3" />
                            <span>{track_label(track)}</span>
                        </button>
                    }
                }).collect_view()}
            </div>
            <SaveError state=save />
        </div>
    }
}

#[component]
pub fn AuthorBadge(
    kind: AuthorKindWire,
    label: String,
    #[prop(default = None)] actor_link_id: Option<i64>,
    #[prop(default = None)] actor_link_label: Option<String>,
) -> impl IntoView {
    let trimmed = if label.trim().len() == label.len() {
        label
    } else {
        label.trim().to_owned()
    };
    let link_chip = actor_link_label
        .and_then(|text| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() == text.len() {
                Some(text)
            } else {
                Some(trimmed.to_owned())
            }
        })
        .or_else(|| actor_link_id.map(|id| format!("Link #{id}")));
    let (tone, name, icon) = match kind {
        AuthorKindWire::Agent => (
            "bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]",
            "Agent",
            view! { <IconBot class="!w-3 !h-3" /> }.into_any(),
        ),
        AuthorKindWire::User => (
            "bg-surface-hi text-text shadow-[inset_0_0_0_1px_var(--border)]",
            "You",
            view! { <IconUser class="!w-3 !h-3" /> }.into_any(),
        ),
        AuthorKindWire::Unknown => (
            "bg-surface-hi text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
            "Unknown",
            view! { <IconUser class="!w-3 !h-3" /> }.into_any(),
        ),
    };
    view! {
        <span class="inline-flex items-center gap-1.5 min-w-0">
            <span class=format!("inline-flex items-center gap-[4.5px] h-5 px-[7px] rounded-md text-[11.5px] font-[560] whitespace-nowrap flex-none max-w-[200px] overflow-hidden {tone}")>
                {icon}
                <span class="flex-none">{name}</span>
                {(!trimmed.is_empty()).then(|| view! {
                    <span class="font-mono text-[11px] opacity-85 overflow-hidden text-ellipsis">{trimmed}</span>
                })}
            </span>
            {link_chip.map(|chip| {
                let title = actor_link_id.map_or_else(
                    || format!("Access link: {chip}"),
                    |id| format!("Access link #{id}: {chip}"),
                );
                view! {
                    <span
                        class="inline-flex items-center gap-1 h-5 px-[7px] rounded-md bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] text-[11px] font-medium whitespace-nowrap flex-none max-w-[160px] overflow-hidden"
                        title=title
                    >
                        <IconLink class="!w-2.5 !h-2.5 flex-none" />
                        <span class="truncate">{chip}</span>
                    </span>
                }
            })}
        </span>
    }
}

#[component]
pub fn MilestonePicker(
    ctx: BoardCtx,
    current: Signal<Option<i64>>,
    on_pick: Callback<Option<i64>>,
    save: RwSignal<SaveState>,
    #[prop(default = String::from("board-inspector-milestone"))] label_id: String,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    let options = Memo::new(move |_| {
        ctx.snapshot.with(|snapshot| {
            snapshot.as_ref().map_or_else(Vec::new, |snapshot| {
                snapshot
                    .milestones
                    .iter()
                    .map(|lane| {
                        (
                            lane.milestone.id,
                            lane.milestone.key.clone(),
                            lane.milestone.title.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let chosen = Memo::new(move |_| {
        current.get().and_then(|wanted| {
            options.with(|list| {
                list.iter()
                    .find(|(id, _, _)| *id == wanted)
                    .map(|(_, key, title)| (key.clone(), title.clone()))
            })
        })
    });
    let is_open =
        Memo::new(move |_| !read_only.get() && ctx.menu.get() == BoardMenu::InspectorMilestone);
    let pick = move |value: Option<i64>| {
        ctx.close_menu();
        if !read_only.get_untracked() {
            on_pick.run(value);
        }
    };

    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id=label_id.clone() class=PROP_LABEL>"Milestone"</span>
            </div>
            <div class="relative min-w-0">
                <button
                    type="button"
                    disabled=move || read_only.get()
                    class=format!("{PICKER} w-full disabled:cursor-default disabled:opacity-80")
                    aria-haspopup="listbox"
                    aria-labelledby=label_id.clone()
                    aria-expanded=move || if is_open.get() { "true" } else { "false" }
                    on:click=move |event| {
                        event.stop_propagation();
                        if !read_only.get_untracked() {
                            ctx.toggle_menu(BoardMenu::InspectorMilestone);
                        }
                    }
                >
                    {move || match chosen.get() {
                        Some((key, title)) => view! {
                            <span class="font-mono text-[12.5px] text-text-muted flex-none">{key}</span>
                            <span class="flex-1 min-w-0 text-left overflow-hidden text-ellipsis">{title}</span>
                        }
                        .into_any(),
                        None => view! { <span class="flex-1 min-w-0 text-left">"Unassigned"</span> }.into_any(),
                    }}
                    <IconChevronDown class="!w-3.5 !h-3.5 text-text-muted" />
                </button>
                <Show when=move || is_open.get()>
                    <div
                        class=format!("{POP_SHEET} absolute left-0 right-0 top-[calc(100%+6px)] z-10 p-1.5 max-h-[300px] overflow-y-auto flex flex-col")
                        role="listbox"
                        aria-labelledby=label_id.clone()
                        on:click=move |event| event.stop_propagation()
                    >
                        {move || options.get().into_iter().map(|(id, key, title)| {
                            let selected = current.get() == Some(id);
                            view! {
                                <button type="button" role="option" class=MENU_OPTION aria-selected=if selected { "true" } else { "false" } on:click=move |_| pick(Some(id))>
                                    <span class="font-mono text-[12px] text-text-muted flex-none">{key}</span>
                                    <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{title}</span>
                                    {selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                                </button>
                            }
                        }).collect_view()}
                        {move || {
                            let selected = current.get().is_none();
                            view! {
                                <button type="button" role="option" class=MENU_OPTION aria-selected=if selected { "true" } else { "false" } on:click=move |_| pick(None)>
                                    <span class="flex-1 min-w-0">"Unassigned"</span>
                                    {selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                                </button>
                            }
                        }}
                    </div>
                </Show>
            </div>
            <SaveError state=save />
        </div>
    }
}
