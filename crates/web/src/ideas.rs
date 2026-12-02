// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateIdeaLinkRequest, CreateIdeaRequest, GoalRecord, IdeaLinkWire, IdeaRecord, ProjectRecord,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::icons::{IconClose, IconPlus};
use crate::styles::{
    BADGE, BTN_COMPACT, BTN_COMPACT_DANGER, BTN_PRIMARY, CARD, GACT, GACT_DANGER, ICON_BTN,
    SELECT_SM, SHEET_EMPTY, SIDE_SHEET,
};
use crate::url_state::{SheetView, UrlState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdeaFilter {
    All,
    Entry,
    Goal,
    Project,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftLinkKind {
    Project,
    Goal,
    Entry,
}

#[derive(Clone, Copy)]
struct IdeasState {
    active_project: Memo<Option<ProjectRecord>>,
    goals: ReadSignal<Vec<GoalRecord>>,
    ideas: ReadSignal<Vec<IdeaRecord>>,
    filter: RwSignal<IdeaFilter>,
    draft_words: RwSignal<String>,
    draft_kind: RwSignal<DraftLinkKind>,
    draft_goal_id: RwSignal<String>,
    draft_entry: RwSignal<String>,
    confirm_delete: RwSignal<Option<i64>>,
    form_error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
    on_toast: Callback<(String, bool)>,
}

impl IdeasState {
    fn new(
        active_project: Memo<Option<ProjectRecord>>,
        goals: ReadSignal<Vec<GoalRecord>>,
        ideas: ReadSignal<Vec<IdeaRecord>>,
        on_toast: Callback<(String, bool)>,
    ) -> Self {
        Self {
            active_project,
            goals,
            ideas,
            filter: RwSignal::new(IdeaFilter::All),
            draft_words: RwSignal::new(String::new()),
            draft_kind: RwSignal::new(DraftLinkKind::Project),
            draft_goal_id: RwSignal::new(String::new()),
            draft_entry: RwSignal::new(String::new()),
            confirm_delete: RwSignal::new(None),
            form_error: RwSignal::new(None),
            busy: RwSignal::new(false),
            on_toast,
        }
    }
}

#[component]
pub fn IdeasDrawer(
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    active_project: Memo<Option<ProjectRecord>>,
    goals: ReadSignal<Vec<GoalRecord>>,
    ideas: ReadSignal<Vec<IdeaRecord>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let st = IdeasState::new(active_project, goals, ideas, on_toast);
    let is_open = Memo::new(move |_| url_state.get().view == SheetView::Ideas);
    let total_count = Memo::new(move |_| ideas.get().len());

    let _project_reset = Effect::new(move |_| {
        let _pid = active_project.get().map(|project| project.id);
        st.confirm_delete.set(None);
        st.form_error.set(None);
        st.draft_goal_id.set(String::new());
    });

    view! {
        <Show when=move || is_open.get()>
            <aside class=SIDE_SHEET aria-label="Project ideas">
                <header class="flex items-center justify-between min-h-[44px]">
                    <div class="flex items-center gap-2">
                        <h2 class="text-base font-semibold tracking-[-0.01em]">"Ideas"</h2>
                        <span class="px-[7px] py-0.5 rounded-[5px] bg-well text-text-muted text-[12.5px] font-semibold font-mono">{move || total_count.get()}</span>
                    </div>
                    <button
                        type="button"
                        class=ICON_BTN
                        aria-label="Close"
                        on:click=move |_| {
                            set_url_state.update(|state| state.view = SheetView::None);
                        }
                    >
                        <IconClose />
                    </button>
                </header>

                {move || {
                    if st.active_project.get().is_none() {
                        return view! {
                            <p class=SHEET_EMPTY>"Add or select a project to record ideas."</p>
                        }
                        .into_any();
                    }
                    view! {
                        <>
                            <RecordIdeaForm st=st />
                            <IdeaFilterBar st=st />
                            <IdeasList st=st />
                        </>
                    }
                    .into_any()
                }}
            </aside>
        </Show>
    }
}

#[component]
fn RecordIdeaForm(st: IdeasState) -> impl IntoView {
    let open_goals = Memo::new(move |_| {
        st.goals
            .get()
            .into_iter()
            .filter(|goal| goal.cleared_at.is_none())
            .collect::<Vec<_>>()
    });

    view! {
        <form
            class="flex flex-col gap-1.5"
            on:submit=move |event| {
                event.prevent_default();
                submit_create_idea(st);
            }
        >
            <textarea
                class="w-full min-h-[58px] max-h-[150px] resize-y px-[11px] py-2 rounded-[7px] border-0 bg-field text-[13.5px] leading-[1.45] shadow-[inset_0_0_0_1px_var(--edge)] focus-visible:outline-2 focus-visible:outline-focus"
                rows="2"
                placeholder="Record exact verbatim words…"
                aria-label="Verbatim idea words"
                prop:value=move || st.draft_words.get()
                disabled=move || st.busy.get()
                on:input=move |event| {
                    st.form_error.set(None);
                    st.draft_words.set(event_target_value(&event));
                }
            />
            <div class="flex items-center gap-1.5">
                <select
                    class=format!("{SELECT_SM} !h-[34px] !font-sans")
                    aria-label="Idea link type"
                    prop:value=move || match st.draft_kind.get() {
                        DraftLinkKind::Project => "project",
                        DraftLinkKind::Goal => "goal",
                        DraftLinkKind::Entry => "entry",
                    }
                    disabled=move || st.busy.get()
                    on:change=move |event| {
                        let next = match event_target_value(&event).as_str() {
                            "goal" => DraftLinkKind::Goal,
                            "entry" => DraftLinkKind::Entry,
                            _ => DraftLinkKind::Project,
                        };
                        st.form_error.set(None);
                        st.draft_kind.set(next);
                        if next == DraftLinkKind::Goal && st.draft_goal_id.get_untracked().is_empty()
                            && let Some(first) = open_goals.get_untracked().first()
                        {
                            st.draft_goal_id.set(first.id.to_string());
                        }
                    }
                >
                    <option value="project">"Project"</option>
                    <option value="goal">"Goal"</option>
                    <option value="entry">"Entry"</option>
                </select>

                {move || match st.draft_kind.get() {
                    DraftLinkKind::Project => view! { <span class="flex-1"></span> }.into_any(),
                    DraftLinkKind::Goal => {
                        let list = open_goals.get();
                        let no_goals = list.is_empty();
                        view! {
                            <select
                                class=format!("{SELECT_SM} !h-[34px] flex-1 min-w-0")
                                aria-label="Target open goal"
                                prop:value=move || st.draft_goal_id.get()
                                disabled=move || st.busy.get() || no_goals
                                on:change=move |event| st.draft_goal_id.set(event_target_value(&event))
                            >
                                {if no_goals {
                                    view! { <option value="">"No open goals"</option> }.into_any()
                                } else {
                                    list.into_iter()
                                        .map(|goal| {
                                            view! {
                                                <option value=goal.id.to_string()>
                                                    {format!("G{} — {}", goal.number, goal.text)}
                                                </option>
                                            }
                                        })
                                        .collect_view()
                                        .into_any()
                                }}
                            </select>
                        }
                        .into_any()
                    }
                    DraftLinkKind::Entry => view! {
                        <input
                            type="text"
                            class="flex-1 min-w-0 h-[34px] px-2.5 rounded-md border-0 bg-field font-mono text-[12.5px] shadow-[inset_0_0_0_1px_var(--edge)] focus-visible:outline-2 focus-visible:outline-focus"
                            placeholder="#351.5"
                            aria-label="Target entry number"
                            prop:value=move || st.draft_entry.get()
                            disabled=move || st.busy.get()
                            on:input=move |event| {
                                st.form_error.set(None);
                                st.draft_entry.set(event_target_value(&event));
                            }
                        />
                    }
                    .into_any(),
                }}

                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} !min-h-[36px] !px-[11px] !text-[13px]")
                    disabled=move || !can_submit_idea(st)
                >
                    <IconPlus class="!w-[15px] !h-[15px]" />
                    <span>"Record"</span>
                </button>
            </div>
            <Show when=move || st.form_error.get().is_some()>
                <p class="text-[12.5px] text-danger-text w-full" role="alert">
                    {move || st.form_error.get().unwrap_or_default()}
                </p>
            </Show>
        </form>
    }
}

#[component]
fn IdeaFilterBar(st: IdeasState) -> impl IntoView {
    view! {
        <div class="flex items-center gap-1 flex-wrap" role="tablist" aria-label="Filter ideas by link">
            {move || {
                let list = st.ideas.get();
                let all_n = list.len();
                let entry_n = list
                    .iter()
                    .filter(|idea| matches!(idea.link, IdeaLinkWire::Entry { .. }))
                    .count();
                let goal_n = list
                    .iter()
                    .filter(|idea| matches!(idea.link, IdeaLinkWire::Goal { .. }))
                    .count();
                let proj_n = list
                    .iter()
                    .filter(|idea| matches!(idea.link, IdeaLinkWire::Project { .. }))
                    .count();

                let tabs = [
                    (IdeaFilter::All, format!("All ({all_n})")),
                    (IdeaFilter::Entry, format!("Entries ({entry_n})")),
                    (IdeaFilter::Goal, format!("Goals ({goal_n})")),
                    (IdeaFilter::Project, format!("Project ({proj_n})")),
                ];
                let current = st.filter.get();

                tabs.into_iter()
                    .map(|(kind, label)| {
                        let cls = if current == kind {
                            "h-7 px-[9px] rounded-md text-xs font-semibold text-text bg-glass-raised shadow-[inset_0_0_0_1px_var(--edge)] transition-colors cursor-pointer"
                        } else {
                            "h-7 px-[9px] rounded-md text-xs font-medium text-text-muted bg-well hover:bg-glass-hover hover:text-text shadow-[inset_0_0_0_1px_var(--edge)] transition-colors cursor-pointer"
                        };
                        view! {
                            <button
                                type="button"
                                class=cls
                                role="tab"
                                aria-selected=if current == kind { "true" } else { "false" }
                                on:click=move |_| st.filter.set(kind)
                            >
                                {label}
                            </button>
                        }
                    })
                    .collect_view()
            }}
        </div>
    }
}

#[component]
fn IdeasList(st: IdeasState) -> impl IntoView {
    view! {
        <div class="flex-1 min-h-0 overflow-auto flex flex-col gap-3 pr-0.5">
            {move || {
                let current_filter = st.filter.get();
                let filtered: Vec<IdeaRecord> = st
                    .ideas
                    .get()
                    .into_iter()
                    .filter(|idea| matches_filter(&idea.link, current_filter))
                    .collect();

                if filtered.is_empty() {
                    let msg = if current_filter == IdeaFilter::All {
                        "No ideas recorded yet. Capture exact words above."
                    } else {
                        "No ideas match this filter."
                    };
                    return view! { <p class=SHEET_EMPTY>{msg}</p> }.into_any();
                }

                view! {
                    <div class="flex flex-col gap-2">
                        {filtered
                            .into_iter()
                            .map(|idea| render_idea_card(st, idea))
                            .collect_view()}
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}

fn render_idea_card(st: IdeasState, idea: IdeaRecord) -> impl IntoView + use<> {
    let idea_id = idea.id;
    let can_relink = !matches!(idea.link, IdeaLinkWire::Project { .. });
    let header = render_idea_link_header(&idea.link);

    view! {
        <article class=CARD data-idea-id=idea_id.to_string()>
            <div class="flex items-center gap-1.5 flex-wrap">{header}</div>
            <blockquote class="text-[13.5px] leading-normal text-text whitespace-pre-wrap [overflow-wrap:anywhere] px-2.5 py-1.5 rounded-[5px] bg-[color-mix(in_oklch,var(--glass-hover)_60%,transparent)]">{idea.words}</blockquote>

            {move || if st.confirm_delete.get() == Some(idea_id) {
                view! {
                    <div class="flex flex-col gap-1.5 p-2 rounded-md bg-glass-hover text-[12.5px] text-text-muted">
                        <span>"Delete this recorded idea?"</span>
                        <div class="flex justify-end gap-1.5">
                            <button
                                type="button"
                                class=BTN_COMPACT
                                on:click=move |_| st.confirm_delete.set(None)
                            >
                                "Keep"
                            </button>
                            <button
                                type="button"
                                class=BTN_COMPACT_DANGER
                                disabled=move || st.busy.get()
                                on:click=move |_| submit_delete_idea(st, idea_id)
                            >
                                "Delete"
                            </button>
                        </div>
                    </div>
                }
                .into_any()
            } else {
                view! {
                    <div class="flex items-center gap-1 pt-0.5">
                        {can_relink.then(|| view! {
                            <button
                                type="button"
                                class=GACT
                                disabled=move || st.busy.get()
                                on:click=move |_| submit_relink_project(st, idea_id)
                            >
                                "Relink to project"
                            </button>
                        })}
                        <button
                            type="button"
                            class=GACT_DANGER
                            disabled=move || st.busy.get()
                            on:click=move |_| st.confirm_delete.set(Some(idea_id))
                        >
                            "Delete"
                        </button>
                    </div>
                }
                .into_any()
            }}
        </article>
    }
}

fn render_idea_link_header(link: &IdeaLinkWire) -> AnyView {
    match link {
        IdeaLinkWire::Entry { entry_number } => view! {
            <>
                <span class=BADGE>{entry_number.clone()}</span>
                <span class=format!("{BADGE} !text-text-muted !font-medium !font-sans")>"Entry"</span>
            </>
        }
        .into_any(),
        IdeaLinkWire::Goal {
            goal_id,
            goal_number,
            goal_text,
        } => {
            let num_label =
                goal_number.map_or_else(|| format!("Goal {goal_id}"), |n| format!("G{n}"));
            let title_opt = goal_text.clone();
            view! {
                <>
                    <span class=format!("{BADGE} !bg-[color-mix(in_oklch,var(--info)_20%,transparent)]")>{num_label}</span>
                    <span class=format!("{BADGE} !text-text-muted !font-medium !font-sans")>"Goal"</span>
                    {title_opt.map(|text| {
                        let title_attr = text.clone();
                        view! {
                            <span class="flex-1 min-w-0 text-xs text-text-muted overflow-hidden text-ellipsis whitespace-nowrap" title=title_attr>{text}</span>
                        }
                    })}
                </>
            }
            .into_any()
        }
        IdeaLinkWire::Project { was_for_label, .. } => {
            let former = was_for_label.clone();
            view! {
                <>
                    <span class=format!("{BADGE} !font-sans !bg-[color-mix(in_oklch,var(--done)_16%,transparent)] !text-done")>"Project"</span>
                    {former.map(|label| view! {
                        <span class=format!("{BADGE} !text-text-muted !font-medium")>{format!("was {label}")}</span>
                    })}
                </>
            }
            .into_any()
        }
        IdeaLinkWire::Unknown => view! { <span class=format!("{BADGE} !text-text-muted !font-medium !font-sans")>"Idea"</span> }.into_any(),
    }
}

const fn matches_filter(link: &IdeaLinkWire, filter: IdeaFilter) -> bool {
    match filter {
        IdeaFilter::All => true,
        IdeaFilter::Entry => matches!(link, IdeaLinkWire::Entry { .. }),
        IdeaFilter::Goal => matches!(link, IdeaLinkWire::Goal { .. }),
        IdeaFilter::Project => matches!(link, IdeaLinkWire::Project { .. }),
    }
}

fn can_submit_idea(st: IdeasState) -> bool {
    if st.busy.get() || st.draft_words.get().trim().is_empty() {
        return false;
    }
    match st.draft_kind.get() {
        DraftLinkKind::Project => true,
        DraftLinkKind::Goal => st.draft_goal_id.get().parse::<i64>().is_ok(),
        DraftLinkKind::Entry => !st.draft_entry.get().trim().is_empty(),
    }
}

fn submit_create_idea(st: IdeasState) {
    if st.busy.get_untracked() {
        return;
    }
    let Some(project) = st.active_project.get_untracked() else {
        return;
    };
    let words = st.draft_words.get_untracked().trim().to_owned();
    if words.is_empty() {
        return;
    }
    let link = match st.draft_kind.get_untracked() {
        DraftLinkKind::Project => CreateIdeaLinkRequest::Project,
        DraftLinkKind::Goal => {
            let Ok(goal_id) = st.draft_goal_id.get_untracked().parse::<i64>() else {
                st.form_error
                    .set(Some(String::from("Select an open goal first.")));
                return;
            };
            CreateIdeaLinkRequest::Goal { goal_id }
        }
        DraftLinkKind::Entry => {
            let entry_number = st.draft_entry.get_untracked().trim().to_owned();
            if entry_number.is_empty() {
                st.form_error
                    .set(Some(String::from("Enter an entry number like #351.5.")));
                return;
            }
            CreateIdeaLinkRequest::Entry { entry_number }
        }
    };

    st.busy.set(true);
    st.form_error.set(None);
    spawn_local(async move {
        let result = api::create_idea(&project.id, &CreateIdeaRequest { link, words }).await;
        st.busy.set(false);
        match result {
            Ok(_) => {
                st.draft_words.set(String::new());
                st.draft_entry.set(String::new());
                st.on_toast.run((String::from("Recorded idea"), false));
            }
            Err(err) => st.form_error.set(Some(err.to_string())),
        }
    });
}

fn submit_relink_project(st: IdeasState, idea_id: i64) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    spawn_local(async move {
        let result = api::relink_idea_to_project(idea_id).await;
        st.busy.set(false);
        match result {
            Ok(()) => st
                .on_toast
                .run((String::from("Relinked to project"), false)),
            Err(err) => st.on_toast.run((err.to_string(), true)),
        }
    });
}

fn submit_delete_idea(st: IdeasState, idea_id: i64) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    spawn_local(async move {
        let result = api::delete_idea(idea_id).await;
        st.busy.set(false);
        match result {
            Ok(()) => {
                st.confirm_delete.set(None);
                st.on_toast.run((String::from("Deleted idea"), false));
            }
            Err(err) => st.on_toast.run((err.to_string(), true)),
        }
    });
}
