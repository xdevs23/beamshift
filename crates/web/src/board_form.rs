// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TaskStatusWire;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::board_fields::{SaveError, SaveIndicator, SaveState, SyncedText};
use crate::board_state::{BOARD_COLUMNS, BoardCtx, BoardMenu, status_label};
use crate::icons::{IconCheck, IconChevronDown, IconClose};
use crate::styles::{
    FIELD, ICON_BTN, MENU_OPTION, PICKER, POP_SHEET, SEGMENT_GROUP, SEGMENT_OPTION,
};

#[derive(Clone, Copy)]
pub enum TextSource {
    Draft(RwSignal<String>),
    Synced {
        text: SyncedText,
        commit: Callback<String>,
    },
}

impl TextSource {
    fn shown(self) -> String {
        match self {
            Self::Draft(value) => value.get(),
            Self::Synced { text, .. } => text.shown(),
        }
    }

    fn is_rejected(self) -> bool {
        match self {
            Self::Draft(_) => false,
            Self::Synced { text, .. } => text.is_rejected(),
        }
    }

    fn focus(self) {
        if let Self::Synced { text, .. } = self {
            text.focus();
        }
    }

    fn input(self, value: String) {
        match self {
            Self::Draft(draft) => draft.set(value),
            Self::Synced { text, .. } => text.input(value),
        }
    }

    fn commit(self) {
        if let Self::Synced { text, commit } = self
            && let Some(value) = text.take_commit()
        {
            commit.run(value);
        }
    }

    const fn is_synced(self) -> bool {
        matches!(self, Self::Synced { .. })
    }

    fn revert(self) {
        if let Self::Synced { text, .. } = self {
            text.revert();
        }
    }
}

#[derive(Clone, Copy)]
pub struct FieldSaves {
    pub title: RwSignal<SaveState>,
    pub description: RwSignal<SaveState>,
    pub status: RwSignal<SaveState>,
    pub milestone: RwSignal<SaveState>,
}

impl FieldSaves {
    pub fn new() -> Self {
        Self {
            title: RwSignal::new(SaveState::Idle),
            description: RwSignal::new(SaveState::Idle),
            status: RwSignal::new(SaveState::Idle),
            milestone: RwSignal::new(SaveState::Idle),
        }
    }
}

pub const HEADER: &str = "flex items-center gap-1.5 h-[52px] max-md:h-[60px] pl-[18px] pr-2.5 max-md:pl-4 max-md:pr-2 flex-none shadow-[inset_0_-1px_0_0_var(--border)]";

pub const HEADER_KIND: &str = "inline-flex items-center gap-2 min-w-0 text-[12.5px] font-medium text-text-muted whitespace-nowrap";

pub const BODY: &str = "flex-1 min-h-0 overflow-y-auto px-[18px] max-md:px-4 pt-4 pb-7 max-md:pb-10 flex flex-col gap-[22px] [scrollbar-width:thin] [&>*]:flex-none";

pub const HEADER_BTN: &str = "max-md:!w-11 max-md:!h-11";

const PROP_LABEL: &str = "text-[12.5px] font-medium text-text-muted";

#[component]
pub fn TitleField(
    source: TextSource,
    save: RwSignal<SaveState>,
    placeholder: &'static str,
    #[prop(optional)] on_enter: Option<Callback<()>>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <textarea
                class="block w-[calc(100%+16px)] -mx-2 -mt-1.5 px-2 py-1.5 rounded-lg resize-none field-sizing-content overflow-hidden bg-transparent text-[19px] leading-[1.3] font-[640] [font-stretch:108%] tracking-[-0.014em] text-text-strong placeholder:text-text-faint hover:bg-hover focus:outline-none focus:bg-field focus:shadow-[inset_0_0_0_1px_var(--focus)] aria-[invalid=true]:shadow-[inset_0_0_0_1px_var(--danger-text)]"
                rows="1"
                aria-label="Title"
                placeholder=placeholder
                aria-invalid=move || if source.is_rejected() || save.with(|state| state.failure_message().is_some()) { "true" } else { "false" }
                prop:value=move || source.shown()
                on:focus=move |_| source.focus()
                on:input=move |event| {
                    if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                        save.set(SaveState::Idle);
                    }
                    source.input(event_target_value(&event));
                }
                on:blur=move |_| source.commit()
                on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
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
                    }
                    _ => {}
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
) -> impl IntoView {
    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">
                    <label for="board-inspector-description">"Description"</label>
                </h3>
                <span class="ml-auto"><SaveIndicator state=save /></span>
            </div>
            <textarea
                id="board-inspector-description"
                class=format!("block w-full min-h-[84px] px-[11px] py-2 rounded-[9px] resize-none field-sizing-content {FIELD}")
                placeholder=placeholder
                prop:value=move || source.shown()
                on:focus=move |_| source.focus()
                on:input=move |event| source.input(event_target_value(&event))
                on:blur=move |_| source.commit()
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Escape" && source.is_synced() {
                        event.stop_propagation();
                        source.revert();
                    }
                }
            ></textarea>
            <SaveError state=save />
        </section>
    }
}

#[component]
pub fn StatusPicker(
    current: Signal<TaskStatusWire>,
    on_pick: Callback<TaskStatusWire>,
    save: RwSignal<SaveState>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id="board-inspector-status" class=PROP_LABEL>"Status"</span>
                <SaveIndicator state=save />
            </div>
            <div
                class=SEGMENT_GROUP
                role="radiogroup"
                aria-labelledby="board-inspector-status"
            >
                {BOARD_COLUMNS.into_iter().map(|status| view! {
                    <button
                        type="button"
                        role="radio"
                        aria-checked=move || if current.get() == status { "true" } else { "false" }
                        class=SEGMENT_OPTION
                        on:click=move |_| on_pick.run(status)
                    >
                        {status_label(status)}
                    </button>
                }).collect_view()}
            </div>
            <SaveError state=save />
        </div>
    }
}

#[component]
pub fn MilestonePicker(
    ctx: BoardCtx,
    current: Signal<Option<i64>>,
    on_pick: Callback<Option<i64>>,
    save: RwSignal<SaveState>,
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
    let is_open = Memo::new(move |_| ctx.menu.get() == BoardMenu::InspectorMilestone);
    let pick = move |value: Option<i64>| {
        ctx.close_menu();
        on_pick.run(value);
    };

    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id="board-inspector-milestone" class=PROP_LABEL>"Milestone"</span>
                <SaveIndicator state=save />
            </div>
            <div class="relative min-w-0">
                <button
                    type="button"
                    class=format!("{PICKER} w-full")
                    aria-haspopup="listbox"
                    aria-labelledby="board-inspector-milestone"
                    aria-expanded=move || if is_open.get() { "true" } else { "false" }
                    on:click=move |event| {
                        event.stop_propagation();
                        ctx.toggle_menu(BoardMenu::InspectorMilestone);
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
                        aria-labelledby="board-inspector-milestone"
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

#[component]
pub fn CloseButton(ctx: BoardCtx) -> impl IntoView {
    view! {
        <button
            type="button"
            class=format!("{ICON_BTN} {HEADER_BTN}")
            aria-label="Close details"
            title="Close"
            on:click=move |_| ctx.close_inspector()
        >
            <IconClose />
        </button>
    }
}
