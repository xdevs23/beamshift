// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{GitStatusResponse, WorkspaceGitRepoDto};
use leptos::ev::KeyboardEvent;
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconCheck, IconChevronDown, IconClose, IconGitFork, IconSearch};
use crate::styles::{GLASS_SHEET, RimTone, SCROLL_INNER};

use super::GitPanelCtx;
use super::model::{filter_repos, format_repo_count_label, topology_badge_label};

const REPO_SEARCH_FIELD_CLASS: &str = "inline-flex items-center gap-1.5 w-full h-[30px] px-2.5 max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] focus-within:shadow-[inset_0_0_0_1px_var(--focus)] motion-safe:transition-shadow motion-safe:duration-150 motion-reduce:transition-none";

const REPO_SEARCH_INPUT_CLASS: &str = "flex-1 min-w-0 bg-transparent border-0 text-[12px] max-md:text-[16px] [@media(pointer:coarse)]:text-[16px] text-text-strong placeholder:text-text-muted outline-none";

const REPO_CLEAR_BTN_CLASS: &str = "w-6 h-6 max-md:w-11 max-md:h-11 max-md:-mr-2 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 [@media(pointer:coarse)]:-mr-2 rounded grid place-items-center text-text-muted hover:text-text-strong cursor-pointer flex-none focus-visible:outline-2 focus-visible:outline-focus";

const REPO_LISTBOX_ID: &str = "git-panel-repo-listbox";

fn focus_trigger_button(trigger_ref: NodeRef<html::Button>) {
    if let Some(button) = trigger_ref.try_get_untracked().flatten() {
        let html_el: &web_sys::HtmlElement = button.as_ref();
        if let Err(err) = html_el.focus() {
            web_sys::console::warn_2(&"repo selector trigger focus failed".into(), &err);
        }
    }
}

#[component]
pub fn GitRepoSelectorBar(ctx: GitPanelCtx, picker_open: RwSignal<bool>) -> impl IntoView {
    let repo_query = RwSignal::new(String::new());
    let trigger_ref = NodeRef::<html::Button>::new();

    let is_multi_repo = Memo::new(move |_| {
        ctx.status
            .with(|s| s.as_ref().is_some_and(GitStatusResponse::is_multi_repo))
    });
    let repo_count_text = Memo::new(move |_| {
        ctx.status.with(|s| {
            s.as_ref().map_or_else(String::new, |st| {
                format_repo_count_label(st.repos.len(), st.repos_truncated)
            })
        })
    });
    let topology_text = Memo::new(move |_| {
        ctx.status.with(|s| {
            s.as_ref()
                .map_or("Git", |st| topology_badge_label(st.topology))
        })
    });
    let active_repo = Memo::new(move |_| {
        ctx.selected_repo.get().or_else(|| {
            ctx.status
                .with(|s| s.as_ref().and_then(|st| st.selected_repo.clone()))
        })
    });

    let sync_picker_close = Effect::new(move |prev_open: Option<bool>| {
        let open = picker_open.get();
        if !open && prev_open.unwrap_or(false) {
            repo_query.set(String::new());
            request_animation_frame(move || focus_trigger_button(trigger_ref));
        }
        open
    });
    on_cleanup(move || sync_picker_close.stop());

    let close_picker = Callback::new(move |()| picker_open.set(false));
    let on_pick_repo = Callback::new(move |rel_path: String| {
        picker_open.set(false);
        ctx.actions().select_repo.run(Some(rel_path));
    });

    view! {
        <Show when=move || is_multi_repo.get()>
            <div class="relative px-3.5 py-2 border-b border-divider flex-none">
                <div class="flex items-center gap-2 min-w-0">
                    <GitRepoSelectorTrigger
                        trigger_ref=trigger_ref
                        picker_open=picker_open
                        active_repo=active_repo
                        repo_count_text=repo_count_text
                        on_close=close_picker
                    />
                    <span class="text-[11px] text-text-muted whitespace-nowrap flex-none max-sm:hidden">
                        {move || topology_text.get()}
                    </span>
                </div>

                <Show when=move || picker_open.get()>
                    <GitRepoDropdown
                        ctx=ctx
                        query=repo_query
                        active_repo=active_repo
                        on_select=on_pick_repo
                        on_close=close_picker
                    />
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn GitRepoSelectorTrigger(
    trigger_ref: NodeRef<html::Button>,
    picker_open: RwSignal<bool>,
    active_repo: Memo<Option<String>>,
    repo_count_text: Memo<String>,
    on_close: Callback<()>,
) -> impl IntoView {
    view! {
        <button
            node_ref=trigger_ref
            type="button"
            aria-haspopup="listbox"
            aria-controls=REPO_LISTBOX_ID
            aria-expanded=move || if picker_open.get() { "true" } else { "false" }
            aria-label=move || {
                match active_repo.get() {
                    Some(repo) => format!("Select repository, current {repo}"),
                    None => String::from("Select repository"),
                }
            }
            class="bs-rim-card flex-1 min-w-0 min-h-[34px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 !rounded-[8px] inline-flex items-center justify-between gap-2 text-left text-[12px] text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
            data-tone=RimTone::Neutral.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| {
                if picker_open.get_untracked() {
                    on_close.run(());
                } else {
                    picker_open.set(true);
                }
            }
        >
            <span class="inline-flex items-center gap-1.5 min-w-0 flex-1">
                <IconGitFork class="!w-3.5 !h-3.5 text-info flex-none" />
                <span class="font-mono text-[12px] font-medium truncate">
                    {move || {
                        active_repo
                            .get()
                            .unwrap_or_else(|| String::from("Select repository"))
                    }}
                </span>
            </span>
            <span class="inline-flex items-center gap-1.5 flex-none text-[11px] text-text-muted tabular-nums">
                <span>{move || repo_count_text.get()}</span>
                <span class=move || {
                    if picker_open.get() {
                        "inline-flex text-text-muted rotate-180 transition-transform motion-reduce:transition-none"
                    } else {
                        "inline-flex text-text-muted transition-transform motion-reduce:transition-none"
                    }
                }>
                    <IconChevronDown class="!w-3.5 !h-3.5" />
                </span>
            </span>
        </button>
    }
}

#[component]
fn GitRepoDropdown(
    ctx: GitPanelCtx,
    query: RwSignal<String>,
    active_repo: Memo<Option<String>>,
    on_select: Callback<String>,
    on_close: Callback<()>,
) -> impl IntoView {
    let filtered = Memo::new(move |_| {
        let q = query.get();
        ctx.status.with(|s| {
            let Some(st) = s.as_ref() else {
                return (Vec::new(), 0_usize, 0_usize);
            };
            let (items, total_matched) = filter_repos(&st.repos, &q);
            let owned: Vec<WorkspaceGitRepoDto> = items.into_iter().cloned().collect();
            (owned, total_matched, st.repos.len())
        })
    });

    let on_keydown = move |event: KeyboardEvent| {
        if event.key() == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            on_close.run(());
        }
    };

    view! {
        <div
            class=format!("{GLASS_SHEET} absolute left-3.5 right-3.5 top-[calc(100%-2px)] z-30 !rounded-[12px] p-2 flex flex-col gap-2 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_18px_40px_-14px_var(--shade)]")
            on:keydown=on_keydown
        >
            <label class=REPO_SEARCH_FIELD_CLASS>
                <IconSearch class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                <input
                    type="text"
                    class=REPO_SEARCH_INPUT_CLASS
                    placeholder="Filter repositories..."
                    aria-label="Filter repositories"
                    aria-controls=REPO_LISTBOX_ID
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || query.get()
                    on:input=move |event| query.set(event_target_value(&event))
                />
                <Show when=move || !query.with(String::is_empty)>
                    <button
                        type="button"
                        class=REPO_CLEAR_BTN_CLASS
                        aria-label="Clear repository filter"
                        on:click=move |_| query.set(String::new())
                    >
                        <IconClose class="!w-3 h-3" />
                    </button>
                </Show>
            </label>

            <Show
                when=move || !filtered.with(|(items, _, _)| items.is_empty())
                fallback=|| view! {
                    <div class="py-5 px-3 text-center text-[12px] text-text-muted">
                        "No matching repositories."
                    </div>
                }
            >
                <div
                    id=REPO_LISTBOX_ID
                    role="listbox"
                    aria-label="Workspace repositories"
                    class=format!("{SCROLL_INNER} max-h-[min(320px,50dvh)] flex flex-col gap-0.5")
                >
                    <For
                        each=move || filtered.with(|(items, _, _)| items.clone())
                        key=|repo| repo.rel_path.clone()
                        let:repo
                    >
                        <RepoOptionRow
                            repo=repo
                            active_repo=active_repo
                            on_select=on_select
                        />
                    </For>
                </div>
            </Show>

            {move || {
                let (shown, matched, total) = filtered.with(|(items, m, t)| (items.len(), *m, *t));
                (matched > shown).then(|| view! {
                    <div class="px-1.5 pt-1 border-t border-divider text-[11px] text-text-muted tabular-nums">
                        {format!("Showing {shown} of {matched} matches ({total} total). Type to filter.")}
                    </div>
                })
            }}
        </div>
    }
}

#[component]
pub fn MultiRepoPickerEmptyState(ctx: GitPanelCtx) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let active_repo = Memo::new(move |_| ctx.selected_repo.get());
    let on_select = Callback::new(move |rel_path: String| {
        ctx.actions().select_repo.run(Some(rel_path));
    });

    let filtered = Memo::new(move |_| {
        let q = query.get();
        ctx.status.with(|s| {
            let Some(st) = s.as_ref() else {
                return (Vec::new(), 0_usize, 0_usize, false);
            };
            let (items, total_matched) = filter_repos(&st.repos, &q);
            let owned: Vec<WorkspaceGitRepoDto> = items.into_iter().cloned().collect();
            (owned, total_matched, st.repos.len(), st.repos_truncated)
        })
    });

    view! {
        <div class="flex-1 min-h-0 flex flex-col px-3.5 py-3 gap-2.5">
            <div class="flex flex-col gap-0.5 flex-none">
                <p class="font-display text-[13.5px] font-semibold text-text-strong">
                    "Select repository"
                </p>
                <p class="text-[12px] text-text-muted">
                    {move || {
                        let (_, _, total, truncated) = filtered.with(|v| (v.0.len(), v.1, v.2, v.3));
                        if total == 1 && !truncated {
                            String::from("Select a repository to view status, diffs, and sync.")
                        } else {
                            let label = format_repo_count_label(total, truncated);
                            format!("Select from {label} to view status, diffs, and sync.")
                        }
                    }}
                </p>
            </div>

            <label class=REPO_SEARCH_FIELD_CLASS>
                <IconSearch class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                <input
                    type="text"
                    class=REPO_SEARCH_INPUT_CLASS
                    placeholder="Filter repositories..."
                    aria-label="Filter repositories"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || query.get()
                    on:input=move |event| query.set(event_target_value(&event))
                />
                <Show when=move || !query.with(String::is_empty)>
                    <button
                        type="button"
                        class=REPO_CLEAR_BTN_CLASS
                        aria-label="Clear repository filter"
                        on:click=move |_| query.set(String::new())
                    >
                        <IconClose class="!w-3 h-3" />
                    </button>
                </Show>
            </label>

            <Show
                when=move || !filtered.with(|(items, _, _, _)| items.is_empty())
                fallback=|| view! {
                    <div class="py-6 px-3 text-center text-[12px] text-text-muted">
                        "No matching repositories."
                    </div>
                }
            >
                <div
                    role="listbox"
                    aria-label="Workspace repositories"
                    class=format!("{SCROLL_INNER} flex-1 min-h-0 flex flex-col gap-0.5")
                >
                    <For
                        each=move || filtered.with(|(items, _, _, _)| items.clone())
                        key=|repo| repo.rel_path.clone()
                        let:repo
                    >
                        <RepoOptionRow
                            repo=repo
                            active_repo=active_repo
                            on_select=on_select
                        />
                    </For>
                </div>
            </Show>

            {move || {
                let (shown, matched, total) = filtered.with(|(items, m, t, _)| (items.len(), *m, *t));
                (matched > shown).then(|| view! {
                    <div class="pt-1 border-t border-divider text-[11px] text-text-muted tabular-nums flex-none">
                        {format!("Showing {shown} of {matched} matches ({total} total). Type to filter.")}
                    </div>
                })
            }}
        </div>
    }
}

#[component]
fn RepoOptionRow(
    repo: WorkspaceGitRepoDto,
    active_repo: Memo<Option<String>>,
    on_select: Callback<String>,
) -> impl IntoView {
    let rel_for_selected = repo.rel_path.clone();
    let rel_for_click = repo.rel_path.clone();
    let is_selected = Memo::new(move |_| {
        active_repo.with(|cur| cur.as_deref() == Some(rel_for_selected.as_str()))
    });

    view! {
        <button
            type="button"
            role="option"
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            data-tone=RimTone::Info.as_data_tone()
            class=move || {
                let active_cls = if is_selected.get() {
                    "!bg-dock-active text-text-strong"
                } else {
                    "text-text hover:text-text-strong"
                };
                format!(
                    "bs-rim-row w-full min-h-[32px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 py-1.5 flex items-center justify-between gap-2 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus {active_cls}"
                )
            }
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_select.run(rel_for_click.clone())
        >
            <div class="min-w-0 flex-1 flex flex-col gap-0.5">
                <span class="font-mono text-[12px] font-medium truncate">{repo.rel_path}</span>
                {repo.revision.map(|rev| view! {
                    <span class="font-mono text-[10.6px] text-text-muted truncate">{rev}</span>
                })}
            </div>
            <Show when=move || is_selected.get()>
                <IconCheck class="!w-3.5 !h-3.5 text-info flex-none" />
            </Show>
        </button>
    }
}
