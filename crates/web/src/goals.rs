// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    AttachTodoRequest, CreateGoalRequest, EditGoalRequest, GoalRecord, MarkGoalDoneRequest,
    ProjectRecord, SetDependencyRequest, SetPriorityRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::icons::{IconCheck, IconChevronDown, IconChevronRight, IconClose, IconPlus};
use crate::styles::{
    BADGE, BTN_COMPACT, BTN_COMPACT_DANGER, BTN_COMPACT_PRIMARY, BTN_PRIMARY, CARD, CARD_CLEARED,
    CARD_DONE, GACT, GACT_DANGER, ICON_BTN, INPUT_INLINE, SELECT_SM, SHEET_EMPTY, SIDE_SHEET,
};
use crate::url_state::{SheetView, UrlState};

#[derive(Debug, Clone, PartialEq, Eq)]
enum CardForm {
    EditText { id: i64, original: String },
    MarkDone { id: i64 },
    AttachTodo { id: i64 },
    ConfirmClear { id: i64 },
}

#[derive(Clone, Copy)]
struct GoalsState {
    active_project: Memo<Option<ProjectRecord>>,
    goals: ReadSignal<Vec<GoalRecord>>,
    add_text: RwSignal<String>,
    add_priority: RwSignal<String>,
    active_form: RwSignal<Option<CardForm>>,
    draft_primary: RwSignal<String>,
    draft_secondary: RwSignal<String>,
    card_error: RwSignal<Option<(i64, String)>>,
    add_error: RwSignal<Option<String>>,
    busy: RwSignal<bool>,
    show_cleared: RwSignal<bool>,
    on_toast: Callback<(String, bool)>,
}

impl GoalsState {
    fn new(
        active_project: Memo<Option<ProjectRecord>>,
        goals: ReadSignal<Vec<GoalRecord>>,
        on_toast: Callback<(String, bool)>,
    ) -> Self {
        Self {
            active_project,
            goals,
            add_text: RwSignal::new(String::new()),
            add_priority: RwSignal::new(String::new()),
            active_form: RwSignal::new(None),
            draft_primary: RwSignal::new(String::new()),
            draft_secondary: RwSignal::new(String::new()),
            card_error: RwSignal::new(None),
            add_error: RwSignal::new(None),
            busy: RwSignal::new(false),
            show_cleared: RwSignal::new(false),
            on_toast,
        }
    }

    fn close_form(self) {
        self.active_form.set(None);
        self.draft_primary.set(String::new());
        self.draft_secondary.set(String::new());
    }

    fn set_error(self, goal_id: i64, message: String) {
        self.card_error.set(Some((goal_id, message.clone())));
        self.on_toast.run((message, true));
    }
}

#[component]
pub fn GoalsDrawer(
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    active_project: Memo<Option<ProjectRecord>>,
    goals: ReadSignal<Vec<GoalRecord>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let st = GoalsState::new(active_project, goals, on_toast);
    let is_open = Memo::new(move |_| url_state.get().view == SheetView::Goals);

    // Reset open inline forms when switching projects.
    let _project_reset = Effect::new(move |_| {
        let _pid = active_project.get().map(|project| project.id);
        st.close_form();
        st.card_error.set(None);
        st.add_error.set(None);
    });

    let open_count = Memo::new(move |_| {
        goals
            .get()
            .iter()
            .filter(|goal| goal.cleared_at.is_none())
            .count()
    });

    view! {
        <Show when=move || is_open.get()>
            <aside class=SIDE_SHEET aria-label="Project goals">
                <header class="flex items-center justify-between min-h-[44px]">
                    <div class="flex items-center gap-2">
                        <h2 class="text-base font-semibold tracking-[-0.01em]">"Goals"</h2>
                        <span class="px-[7px] py-0.5 rounded-[5px] bg-well text-text-muted text-[12.5px] font-semibold font-mono">{move || open_count.get()}</span>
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
                            <p class=SHEET_EMPTY>"Add or select a project to track goals."</p>
                        }
                        .into_any();
                    }
                    view! {
                        <>
                            <AddGoalForm st=st />
                            <GoalsBody st=st />
                        </>
                    }
                    .into_any()
                }}
            </aside>
        </Show>
    }
}

#[component]
fn AddGoalForm(st: GoalsState) -> impl IntoView {
    view! {
        <form
            class="flex flex-col gap-1.5"
            on:submit=move |event| {
                event.prevent_default();
                submit_add_goal(st);
            }
        >
            <div class="flex items-center gap-1.5">
                <input
                    type="text"
                    class="flex-1 min-w-0 h-9 px-[11px] rounded-[7px] border-0 bg-field text-[13.5px] shadow-[inset_0_0_0_1px_var(--edge)] focus-visible:outline-2 focus-visible:outline-focus"
                    placeholder="Add a goal…"
                    aria-label="New goal text"
                    prop:value=move || st.add_text.get()
                    disabled=move || st.busy.get()
                    on:input=move |event| {
                        st.add_error.set(None);
                        st.add_text.set(event_target_value(&event));
                    }
                />
                <select
                    class=SELECT_SM
                    aria-label="New goal priority"
                    prop:value=move || st.add_priority.get()
                    disabled=move || st.busy.get()
                    on:change=move |event| st.add_priority.set(event_target_value(&event))
                >
                    <option value="">"P—"</option>
                    <option value="0">"P0"</option>
                    <option value="1">"P1"</option>
                    <option value="2">"P2"</option>
                    <option value="3">"P3"</option>
                    <option value="4">"P4"</option>
                    <option value="5">"P5"</option>
                    <option value="6">"P6"</option>
                    <option value="7">"P7"</option>
                    <option value="8">"P8"</option>
                    <option value="9">"P9"</option>
                </select>
                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} !min-h-[36px] !px-[11px] !text-[13px]")
                    disabled=move || st.busy.get() || st.add_text.get().trim().is_empty()
                >
                    <IconPlus class="!w-[15px] !h-[15px]" />
                    <span>"Add"</span>
                </button>
            </div>
            <Show when=move || st.add_error.get().is_some()>
                <p class="text-[12.5px] text-danger-text w-full" role="alert">
                    {move || st.add_error.get().unwrap_or_default()}
                </p>
            </Show>
        </form>
    }
}

#[component]
fn GoalsBody(st: GoalsState) -> impl IntoView {
    view! {
        <div class="flex-1 min-h-0 overflow-auto flex flex-col gap-3 pr-0.5">
            {move || {
                let all = st.goals.get();
                let (open, cleared): (Vec<GoalRecord>, Vec<GoalRecord>) =
                    all.into_iter().partition(|goal| goal.cleared_at.is_none());

                let open_section = if open.is_empty() {
                    view! {
                        <p class=SHEET_EMPTY>"No open goals yet. Add one above to get started."</p>
                    }
                    .into_any()
                } else {
                    let open_snapshot = open.clone();
                    view! {
                        <div class="flex flex-col gap-2">
                            {open
                                .into_iter()
                                .map(|goal| render_open_goal_card(st, goal, &open_snapshot))
                                .collect_view()}
                        </div>
                    }
                    .into_any()
                };

                let cleared_count = cleared.len();
                let cleared_section = (cleared_count > 0).then(|| {
                    view! {
                        <div class="flex flex-col gap-2 pt-1">
                            <button
                                type="button"
                                class="flex items-center gap-1.5 h-[30px] px-1.5 rounded-md text-[12.5px] font-medium text-text-muted hover:bg-glass-hover hover:text-text w-fit cursor-pointer"
                                aria-expanded=move || if st.show_cleared.get() { "true" } else { "false" }
                                on:click=move |_| st.show_cleared.update(|shown| *shown = !*shown)
                            >
                                {move || if st.show_cleared.get() {
                                    view! { <IconChevronDown class="!w-[15px] !h-[15px]" /> }.into_any()
                                } else {
                                    view! { <IconChevronRight class="!w-[15px] !h-[15px]" /> }.into_any()
                                }}
                                <span>{format!("Cleared ({cleared_count})")}</span>
                            </button>
                            <Show when=move || st.show_cleared.get()>
                                <div class="flex flex-col gap-2">
                                    {cleared
                                        .clone()
                                        .into_iter()
                                        .map(render_cleared_goal_card)
                                        .collect_view()}
                                </div>
                            </Show>
                        </div>
                    }
                });

                view! {
                    <>
                        {open_section}
                        {cleared_section}
                    </>
                }
            }}
        </div>
    }
}

fn render_open_goal_card(
    st: GoalsState,
    goal: GoalRecord,
    open_goals: &[GoalRecord],
) -> impl IntoView + use<> {
    let goal_id = goal.id;
    let goal_num = goal.number;
    let is_done = goal.done_at.is_some();
    let card_cls = if is_done { CARD_DONE } else { CARD };
    let edit_text_orig = goal.text.clone();
    let done_evidence = goal.done_evidence.clone();
    let todos = goal.todos.clone();

    view! {
        <article class=card_cls data-goal-id=goal_id.to_string() data-goal-num=format!("G{goal_num}")>
            {render_goal_top(st, &goal, open_goals, is_done)}

            <p class="text-[13.5px] leading-[1.45] text-text [overflow-wrap:anywhere]">{goal.text}</p>

            {done_evidence.map(|ev| view! {
                <p class="text-[12.5px] leading-[1.35] text-done px-2 py-1 rounded-[5px] bg-[color-mix(in_oklch,var(--done)_10%,transparent)] font-mono [overflow-wrap:anywhere]">{ev}</p>
            })}

            {(!todos.is_empty()).then(|| render_goal_todos(st, goal_id, todos))}

            {move || render_card_inline_form(st, goal_id, goal_num)}

            <Show when=move || st.card_error.get().is_some_and(|(err_id, _)| err_id == goal_id)>
                <p class="text-[12.5px] text-danger-text w-full" role="alert">
                    {move || {
                        st.card_error
                            .get()
                            .filter(|(err_id, _)| *err_id == goal_id)
                            .map(|(_, msg)| msg)
                            .unwrap_or_default()
                    }}
                </p>
            </Show>

            {render_goal_actions(st, goal_id, is_done, edit_text_orig)}
        </article>
    }
}

fn render_goal_top(
    st: GoalsState,
    goal: &GoalRecord,
    open_goals: &[GoalRecord],
    is_done: bool,
) -> impl IntoView + use<> {
    let goal_id = goal.id;
    let goal_num = goal.number;
    let prio_val = goal.priority.map_or_else(String::new, |p| p.to_string());
    let dep_val = active_open_dep(open_goals, goal.depends_on_id)
        .map_or_else(String::new, |dep_id| dep_id.to_string());
    let dep_choices = valid_dependency_choices(open_goals, goal_id);
    let prio_cls = match goal.priority {
        Some(0) => format!(
            "{SELECT_SM} !text-danger-text !shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--danger-text)_35%,transparent)]"
        ),
        Some(1..=2) => format!("{SELECT_SM} !text-text font-semibold"),
        _ => String::from(SELECT_SM),
    };

    view! {
        <div class="flex items-center gap-1.5 flex-wrap">
            <span class=BADGE>{format!("G{goal_num}")}</span>
            <select
                class=prio_cls
                aria-label=format!("Priority for G{goal_num}")
                prop:value=prio_val
                disabled=move || st.busy.get()
                on:change=move |event| {
                    let raw = event_target_value(&event);
                    update_priority(st, goal_id, raw.parse::<u8>().ok());
                }
            >
                <option value="">"P—"</option>
                <option value="0">"P0"</option>
                <option value="1">"P1"</option>
                <option value="2">"P2"</option>
                <option value="3">"P3"</option>
                <option value="4">"P4"</option>
                <option value="5">"P5"</option>
                <option value="6">"P6"</option>
                <option value="7">"P7"</option>
                <option value="8">"P8"</option>
                <option value="9">"P9"</option>
            </select>
            <select
                class=format!("{SELECT_SM} max-w-[120px]")
                aria-label=format!("Dependency for G{goal_num}")
                prop:value=dep_val
                disabled=move || st.busy.get()
                on:change=move |event| {
                    let raw = event_target_value(&event);
                    update_dependency(st, goal_id, raw.parse::<i64>().ok());
                }
            >
                <option value="">"No dep"</option>
                {dep_choices
                    .into_iter()
                    .map(|(cand_id, cand_num)| {
                        view! {
                            <option value=cand_id.to_string()>{format!("After G{cand_num}")}</option>
                        }
                    })
                    .collect_view()}
            </select>
            {is_done.then(|| view! {
                <span class=format!("{BADGE} ml-auto !bg-[color-mix(in_oklch,var(--done)_18%,transparent)] !text-done")>
                    <IconCheck class="!w-[13px] !h-[13px]" />
                    <span>"Done"</span>
                </span>
            })}
        </div>
    }
}

fn render_goal_todos(
    st: GoalsState,
    goal_id: i64,
    todos: Vec<beamshift_contracts::AttachedTodoRecord>,
) -> impl IntoView {
    view! {
        <div class="flex flex-wrap gap-[5px]">
            {todos
                .into_iter()
                .map(|todo| {
                    let detach_num = todo.entry_number.clone();
                    view! {
                        <span class="inline-flex items-center gap-[5px] max-w-full py-0.5 pr-1 pl-[7px] rounded-[5px] bg-glass-hover shadow-[inset_0_0_0_1px_var(--edge)] text-xs text-text-muted">
                            <span class="font-mono text-xs text-text flex-none">{todo.entry_number}</span>
                            <span class="overflow-hidden text-ellipsis whitespace-nowrap">{todo.title}</span>
                            <button
                                type="button"
                                class="w-5 h-5 flex-none grid place-items-center rounded text-text-faint hover:bg-glass-raised hover:text-text cursor-pointer"
                                title="Detach entry"
                                aria-label="Detach entry"
                                disabled=move || st.busy.get()
                                on:click=move |_| detach_todo(st, goal_id, detach_num.clone())
                            >
                                <IconClose class="!w-[11px] !h-[11px]" />
                            </button>
                        </span>
                    }
                })
                .collect_view()}
        </div>
    }
}

fn render_goal_actions(
    st: GoalsState,
    goal_id: i64,
    is_done: bool,
    edit_text_orig: String,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-1 pt-0.5">
            {if is_done {
                view! {
                    <button
                        type="button"
                        class=GACT
                        disabled=move || st.busy.get()
                        on:click=move |_| unmark_done(st, goal_id)
                    >
                        "Unmark"
                    </button>
                }
                .into_any()
            } else {
                view! {
                    <button
                        type="button"
                        class=GACT
                        disabled=move || st.busy.get()
                        on:click=move |_| {
                            st.card_error.set(None);
                            st.draft_primary.set(String::new());
                            st.active_form.set(Some(CardForm::MarkDone { id: goal_id }));
                        }
                    >
                        "Mark done"
                    </button>
                }
                .into_any()
            }}
            <button
                type="button"
                class=GACT
                disabled=move || st.busy.get()
                on:click=move |_| {
                    st.card_error.set(None);
                    st.draft_primary.set(edit_text_orig.clone());
                    st.active_form.set(Some(CardForm::EditText {
                        id: goal_id,
                        original: edit_text_orig.clone(),
                    }));
                }
            >
                "Edit"
            </button>
            <button
                type="button"
                class=GACT
                disabled=move || st.busy.get()
                on:click=move |_| {
                    st.card_error.set(None);
                    st.draft_primary.set(String::new());
                    st.draft_secondary.set(String::new());
                    st.active_form.set(Some(CardForm::AttachTodo { id: goal_id }));
                }
            >
                "+ Entry"
            </button>
            <button
                type="button"
                class=GACT_DANGER
                disabled=move || st.busy.get()
                on:click=move |_| {
                    st.card_error.set(None);
                    st.active_form.set(Some(CardForm::ConfirmClear { id: goal_id }));
                }
            >
                "Clear"
            </button>
        </div>
    }
}

fn render_card_inline_form(st: GoalsState, goal_id: i64, goal_num: u32) -> Option<AnyView> {
    match st.active_form.get()? {
        CardForm::EditText { id, original } if id == goal_id => {
            Some(render_edit_text_form(st, goal_id, goal_num, original))
        }
        CardForm::MarkDone { id } if id == goal_id => {
            Some(render_mark_done_form(st, goal_id, goal_num))
        }
        CardForm::AttachTodo { id } if id == goal_id => Some(render_attach_todo_form(st, goal_id)),
        CardForm::ConfirmClear { id } if id == goal_id => {
            Some(render_confirm_clear_form(st, goal_id, goal_num))
        }
        _ => None,
    }
}

fn render_edit_text_form(st: GoalsState, goal_id: i64, goal_num: u32, original: String) -> AnyView {
    view! {
        <form
            class="flex flex-col gap-1.5 p-2 rounded-md bg-glass-hover"
            on:submit=move |event| {
                event.prevent_default();
                submit_edit_text(st, goal_id, original.clone());
            }
        >
            <input
                type="text"
                class=INPUT_INLINE
                aria-label=format!("Edit text for G{goal_num}")
                prop:value=move || st.draft_primary.get()
                disabled=move || st.busy.get()
                on:input=move |event| st.draft_primary.set(event_target_value(&event))
            />
            <div class="flex justify-end gap-1.5">
                <button type="button" class=BTN_COMPACT on:click=move |_| st.close_form()>
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=BTN_COMPACT_PRIMARY
                    disabled=move || st.busy.get() || st.draft_primary.get().trim().is_empty()
                >
                    "Save"
                </button>
            </div>
        </form>
    }
    .into_any()
}

fn render_mark_done_form(st: GoalsState, goal_id: i64, goal_num: u32) -> AnyView {
    view! {
        <form
            class="flex flex-col gap-1.5 p-2 rounded-md bg-glass-hover"
            on:submit=move |event| {
                event.prevent_default();
                submit_mark_done(st, goal_id);
            }
        >
            <input
                type="text"
                class=format!("{INPUT_INLINE} font-mono text-[12.5px]")
                maxlength="80"
                placeholder="One-line evidence (≤80 chars)…"
                aria-label=format!("Done evidence for G{goal_num}")
                prop:value=move || st.draft_primary.get()
                disabled=move || st.busy.get()
                on:input=move |event| st.draft_primary.set(event_target_value(&event))
            />
            <div class="flex justify-end gap-1.5">
                <button type="button" class=BTN_COMPACT on:click=move |_| st.close_form()>
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=BTN_COMPACT_PRIMARY
                    disabled=move || st.busy.get() || st.draft_primary.get().trim().is_empty()
                >
                    "Mark done"
                </button>
            </div>
        </form>
    }
    .into_any()
}

fn render_attach_todo_form(st: GoalsState, goal_id: i64) -> AnyView {
    view! {
        <form
            class="flex flex-col gap-1.5 p-2 rounded-md bg-glass-hover"
            on:submit=move |event| {
                event.prevent_default();
                submit_attach_todo(st, goal_id);
            }
        >
            <div class="grid grid-cols-[92px_minmax(0,1fr)] gap-1.5">
                <input
                    type="text"
                    class=format!("{INPUT_INLINE} font-mono text-[12.5px]")
                    placeholder="#351.4"
                    aria-label="Entry number"
                    prop:value=move || st.draft_primary.get()
                    disabled=move || st.busy.get()
                    on:input=move |event| st.draft_primary.set(event_target_value(&event))
                />
                <input
                    type="text"
                    class=INPUT_INLINE
                    placeholder="Entry title"
                    aria-label="Entry title"
                    prop:value=move || st.draft_secondary.get()
                    disabled=move || st.busy.get()
                    on:input=move |event| st.draft_secondary.set(event_target_value(&event))
                />
            </div>
            <div class="flex justify-end gap-1.5">
                <button type="button" class=BTN_COMPACT on:click=move |_| st.close_form()>
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=BTN_COMPACT_PRIMARY
                    disabled=move || {
                        st.busy.get()
                            || st.draft_primary.get().trim().is_empty()
                            || st.draft_secondary.get().trim().is_empty()
                    }
                >
                    "Attach"
                </button>
            </div>
        </form>
    }
    .into_any()
}

fn render_confirm_clear_form(st: GoalsState, goal_id: i64, goal_num: u32) -> AnyView {
    view! {
        <div class="flex flex-col gap-1.5 p-2 rounded-md bg-glass-hover text-[12.5px] text-text-muted">
            <span>{format!("Retire G{goal_num}? Number will not be reused.")}</span>
            <div class="flex justify-end gap-1.5">
                <button type="button" class=BTN_COMPACT on:click=move |_| st.close_form()>
                    "Keep"
                </button>
                <button
                    type="button"
                    class=BTN_COMPACT_DANGER
                    disabled=move || st.busy.get()
                    on:click=move |_| submit_clear_goal(st, goal_id, goal_num)
                >
                    "Clear"
                </button>
            </div>
        </div>
    }
    .into_any()
}

fn render_cleared_goal_card(goal: GoalRecord) -> impl IntoView {
    view! {
        <article class=CARD_CLEARED>
            <div class="flex items-center gap-1.5 flex-wrap">
                <span class=BADGE>{format!("G{}", goal.number)}</span>
                {goal.priority.map(|p| view! {
                    <span class=BADGE>{format!("P{p}")}</span>
                })}
                <span class=BADGE>"Cleared"</span>
            </div>
            <p class="text-[13.5px] leading-[1.45] text-text [overflow-wrap:anywhere]">{goal.text}</p>
            {goal.done_evidence.map(|ev| view! {
                <p class="text-[12.5px] leading-[1.35] text-done px-2 py-1 rounded-[5px] bg-[color-mix(in_oklch,var(--done)_10%,transparent)] font-mono [overflow-wrap:anywhere]">{ev}</p>
            })}
        </article>
    }
}

fn active_open_dep(open_goals: &[GoalRecord], dep_id: Option<i64>) -> Option<i64> {
    let target = dep_id?;
    open_goals
        .iter()
        .any(|goal| goal.id == target)
        .then_some(target)
}

fn valid_dependency_choices(open_goals: &[GoalRecord], goal_id: i64) -> Vec<(i64, u32)> {
    let dep_map: HashMap<i64, Option<i64>> = open_goals
        .iter()
        .map(|goal| (goal.id, goal.depends_on_id))
        .collect();
    let mut choices: Vec<(i64, u32)> = open_goals
        .iter()
        .filter(|candidate| !would_cycle(&dep_map, goal_id, candidate.id))
        .map(|candidate| (candidate.id, candidate.number))
        .collect();
    choices.sort_by_key(|&(_, number)| number);
    choices
}

fn would_cycle(dep_map: &HashMap<i64, Option<i64>>, goal_id: i64, candidate_id: i64) -> bool {
    let mut visited = HashSet::new();
    let mut current = Some(candidate_id);
    while let Some(node) = current {
        if node == goal_id {
            return true;
        }
        if !visited.insert(node) {
            break;
        }
        current = dep_map.get(&node).copied().flatten();
    }
    false
}

fn submit_add_goal(st: GoalsState) {
    if st.busy.get_untracked() {
        return;
    }
    let Some(project) = st.active_project.get_untracked() else {
        return;
    };
    let text = st.add_text.get_untracked().trim().to_owned();
    if text.is_empty() {
        return;
    }
    let priority = st.add_priority.get_untracked().parse::<u8>().ok();
    st.busy.set(true);
    st.add_error.set(None);

    spawn_local(async move {
        let result = api::create_goal(
            &project.id,
            &CreateGoalRequest {
                text,
                priority,
                depends_on_id: None,
            },
        )
        .await;
        st.busy.set(false);
        match result {
            Ok(created) => {
                st.add_text.set(String::new());
                st.add_priority.set(String::new());
                st.on_toast
                    .run((format!("Added G{}", created.number), false));
            }
            Err(err) => st.add_error.set(Some(err.to_string())),
        }
    });
}

fn submit_edit_text(st: GoalsState, goal_id: i64, original: String) {
    if st.busy.get_untracked() {
        return;
    }
    let text = st.draft_primary.get_untracked().trim().to_owned();
    if text.is_empty() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);

    spawn_local(async move {
        let result = api::edit_goal_text(
            goal_id,
            &EditGoalRequest {
                text,
                edited_from: Some(original),
            },
        )
        .await;
        st.busy.set(false);
        match result {
            Ok(()) => st.close_form(),
            Err(err) => st.set_error(goal_id, err.to_string()),
        }
    });
}

fn update_priority(st: GoalsState, goal_id: i64, priority: Option<u8>) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::set_goal_priority(goal_id, &SetPriorityRequest { priority }).await;
        st.busy.set(false);
        if let Err(err) = result {
            st.set_error(goal_id, err.to_string());
        }
    });
}

fn update_dependency(st: GoalsState, goal_id: i64, depends_on_id: Option<i64>) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result =
            api::set_goal_dependency(goal_id, &SetDependencyRequest { depends_on_id }).await;
        st.busy.set(false);
        if let Err(err) = result {
            st.set_error(goal_id, err.to_string());
        }
    });
}

fn submit_mark_done(st: GoalsState, goal_id: i64) {
    if st.busy.get_untracked() {
        return;
    }
    let evidence = st.draft_primary.get_untracked().trim().to_owned();
    if evidence.is_empty() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::mark_goal_done(goal_id, &MarkGoalDoneRequest { evidence }).await;
        st.busy.set(false);
        match result {
            Ok(()) => st.close_form(),
            Err(err) => st.set_error(goal_id, err.to_string()),
        }
    });
}

fn unmark_done(st: GoalsState, goal_id: i64) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::unmark_goal_done(goal_id).await;
        st.busy.set(false);
        if let Err(err) = result {
            st.set_error(goal_id, err.to_string());
        }
    });
}

fn submit_clear_goal(st: GoalsState, goal_id: i64, goal_num: u32) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::clear_goal(goal_id).await;
        st.busy.set(false);
        match result {
            Ok(()) => {
                st.close_form();
                st.on_toast.run((format!("Cleared G{goal_num}"), false));
            }
            Err(err) => st.set_error(goal_id, err.to_string()),
        }
    });
}

fn submit_attach_todo(st: GoalsState, goal_id: i64) {
    if st.busy.get_untracked() {
        return;
    }
    let entry_number = st.draft_primary.get_untracked().trim().to_owned();
    let title = st.draft_secondary.get_untracked().trim().to_owned();
    if entry_number.is_empty() || title.is_empty() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::attach_goal_todo(
            goal_id,
            &AttachTodoRequest {
                entry_number,
                title,
            },
        )
        .await;
        st.busy.set(false);
        match result {
            Ok(()) => st.close_form(),
            Err(err) => st.set_error(goal_id, err.to_string()),
        }
    });
}

fn detach_todo(st: GoalsState, goal_id: i64, entry_number: String) {
    if st.busy.get_untracked() {
        return;
    }
    st.busy.set(true);
    st.card_error.set(None);
    spawn_local(async move {
        let result = api::detach_goal_todo(goal_id, &entry_number).await;
        st.busy.set(false);
        if let Err(err) = result {
            st.set_error(goal_id, err.to_string());
        }
    });
}
