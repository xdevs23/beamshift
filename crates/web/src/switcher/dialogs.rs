// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use super::keyboard::{self, list_key_action, perform_list_key_action};
use super::rows::{
    EmptyNote, FilterInput, FilterSize, PANE_SCROLL, ProjectRow, RowFit, SessionRow,
    no_projects_match_message, project_matches,
};
use super::{SwitcherCtx, SwitcherDialog};
use crate::access::AccessCtx;
use crate::board_draft_modal::focus_element;
use crate::icons::IconClose;
use crate::sessions::SessionEntry;
use crate::styles::{ICON_BTN, POP_SHEET, SEGMENT_GROUP, SEGMENT_OPTION};

const DIALOG_TITLE_ID: &str = "switcher-dialog-title";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionFilter {
    All,
    Projects,
    Scratch,
}

impl SessionFilter {
    const ALL: [Self; 3] = [Self::All, Self::Projects, Self::Scratch];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Projects => "Projects",
            Self::Scratch => "Scratch",
        }
    }

    fn admits(self, entry: &SessionEntry) -> bool {
        match self {
            Self::All => true,
            Self::Projects => matches!(entry.place, crate::sessions::SessionPlace::Project(_)),
            Self::Scratch => entry.is_scratch(),
        }
    }
}

#[component]
pub fn SwitcherDialogs(ctx: SwitcherCtx) -> impl IntoView {
    move || {
        ctx.dialog.get().map(|open| match open {
            SwitcherDialog::AllProjects => view! { <AllProjectsDialog ctx=ctx /> }.into_any(),
            SwitcherDialog::AllSessions => view! { <AllSessionsDialog ctx=ctx /> }.into_any(),
        })
    }
}

#[component]
fn DialogFrame(
    ctx: SwitcherCtx,
    title: &'static str,
    count: Signal<usize>,
    children: Children,
) -> impl IntoView {
    let frame = NodeRef::<html::Section>::new();
    let _focus = Effect::new(move |_| {
        request_animation_frame(move || {
            if let Some(element) = frame.try_get_untracked().flatten() {
                let start = element
                    .query_selector("[data-autofocus]")
                    .ok()
                    .flatten()
                    .and_then(|found| keyboard::as_html_element(&found));
                focus_element(start.as_ref().unwrap_or(&element));
            }
        });
    });

    view! {
        <div
            class="fixed inset-0 z-[90] flex items-center justify-center p-6 max-md:px-2.5 max-md:py-4 bg-shade motion-safe:transition-opacity motion-safe:duration-150 starting:opacity-0"
            on:click=move |_| ctx.close_dialog()
        >
            <section
                node_ref=frame
                role="dialog"
                aria-modal="true"
                aria-labelledby=DIALOG_TITLE_ID
                tabindex="-1"
                class=format!("{POP_SHEET} w-[min(440px,100%)] h-[min(560px,100%)] min-h-0 p-2 flex flex-col gap-1.5 focus:outline-none")
                on:click=move |event| event.stop_propagation()
                on:keydown=move |event: KeyboardEvent| {
                    if let (Some(action), Some(element)) = (list_key_action(&event), frame.get_untracked()) {
                        perform_list_key_action(action, &event, &element);
                    }
                }
            >
                <header class="flex-none flex items-center gap-2 pl-2.5 pr-1 pt-1 pb-0.5">
                    <h2 id=DIALOG_TITLE_ID class="font-display text-[15px] font-semibold tracking-[-0.01em] text-text-strong">{title}</h2>
                    <span class="min-w-[18px] h-[18px] px-1 rounded-md bg-active text-text text-[11px] font-semibold font-mono grid place-items-center">
                        {move || count.get()}
                    </span>
                    <button
                        type="button"
                        class=format!("{ICON_BTN} !w-8 !h-8 ml-auto")
                        aria-label="Close"
                        title="Close"
                        on:click=move |_| ctx.close_dialog()
                    >
                        <IconClose />
                    </button>
                </header>
                {children()}
            </section>
        </div>
    }
}

#[component]
fn AllProjectsDialog(ctx: SwitcherCtx) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let count = Signal::derive(move || ctx.projects.with(Vec::len));
    view! {
        <DialogFrame ctx=ctx title="All projects" count=count>
            <FilterInput
                query=query
                placeholder="Search projects…"
                label="Search projects"
                size=FilterSize::Dialog
            />
            <div data-filter-results="" class=format!("{PANE_SCROLL} py-0.5")>
                {move || {
                    let typed = query.get();
                    let needle = typed.trim().to_lowercase();
                    let hits: Vec<_> = ctx
                        .projects
                        .get()
                        .into_iter()
                        .filter(|project| project_matches(project, &needle))
                        .collect();
                    if hits.is_empty() {
                        return view! { <EmptyNote text=no_projects_match_message(&typed) /> }.into_any();
                    }
                    hits.into_iter()
                        .map(|project| view! { <ProjectRow ctx=ctx project=project fit=RowFit::Free /> })
                        .collect_view()
                        .into_any()
                }}
            </div>
        </DialogFrame>
    }
}

#[component]
fn AllSessionsDialog(ctx: SwitcherCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_scratch = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_scratch_use));
    let query = RwSignal::new(String::new());
    let filter = RwSignal::new(SessionFilter::All);
    let count = Signal::derive(move || ctx.sessions.with(Vec::len));
    view! {
        <DialogFrame ctx=ctx title="All sessions" count=count>
            <div role="radiogroup" aria-label="Filter sessions" class=format!("{SEGMENT_GROUP} flex-none")>
                {SessionFilter::ALL
                    .into_iter()
                    .map(|option| {
                        let matching = move || {
                            ctx.sessions.with(|entries| {
                                entries.iter().filter(|entry| option.admits(entry)).count()
                            })
                        };
                        view! {
                            <Show when=move || option != SessionFilter::Scratch || can_scratch.get()>
                                <button
                                    type="button"
                                    role="radio"
                                    aria-checked=move || if filter.get() == option { "true" } else { "false" }
                                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5")
                                    on:click=move |_| filter.set(option)
                                >
                                    <span>{option.label()}</span>
                                    <span class="font-mono text-[11px] text-text-faint">{matching}</span>
                                </button>
                            </Show>
                        }
                    })
                    .collect_view()}
            </div>
            <FilterInput
                query=query
                placeholder="Search sessions…"
                label="Search sessions"
                size=FilterSize::Dialog
            />
            <div data-filter-results="" class=format!("{PANE_SCROLL} py-0.5")>
                {move || {
                    let needle = query.get().trim().to_lowercase();
                    let selected = filter.get();
                    let hits: Vec<SessionEntry> = ctx
                        .sessions
                        .get()
                        .into_iter()
                        .filter(|entry| selected.admits(entry))
                        .filter(|entry| needle.is_empty() || entry.matches_query(&needle))
                        .collect();
                    if hits.is_empty() {
                        return view! { <EmptyNote text=String::from("No sessions match") /> }.into_any();
                    }
                    hits.into_iter()
                        .map(|entry| view! { <SessionRow ctx=ctx entry=entry fit=RowFit::Free /> })
                        .collect_view()
                        .into_any()
                }}
            </div>
        </DialogFrame>
    }
}
