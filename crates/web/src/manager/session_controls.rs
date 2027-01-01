// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ManagerConversationDto, ProjectWorktreeRecord};
use leptos::prelude::*;

use crate::client_state::SessionsMode;
use crate::icons::{
    IconCheck, IconChevronDown, IconGitBranch, IconMessageSquare, IconPlus, IconTerminal,
};
use crate::manager::pickers::attach_window_escape;
use crate::project_display::{default_project_worktree, worktree_branch_label};
use crate::spinner::Spinner;
use crate::styles::{FIELD, POP_SHEET};
use crate::url_state::{ChatRouteTarget, UrlState};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorktreeChoice {
    #[default]
    Default,
    InTree,
    Existing(String),
    CreateNew {
        branch: Option<String>,
    },
}

impl WorktreeChoice {
    #[must_use]
    pub const fn defers_materialization_for_project(&self, is_local_project: bool) -> bool {
        match self {
            Self::CreateNew { .. } => true,
            Self::Default => is_local_project,
            Self::InTree | Self::Existing(_) => false,
        }
    }

    #[must_use]
    pub fn to_create_worktree_fields_for_project(
        &self,
        git_backed: bool,
        is_local_project: bool,
        worktrees: &[ProjectWorktreeRecord],
    ) -> (Option<String>, Option<String>, bool, bool) {
        if !git_backed {
            return (None, None, false, false);
        }
        match self {
            Self::Existing(id) => (Some(id.clone()), None, false, false),
            Self::CreateNew { branch } => (None, branch.clone(), true, false),
            Self::InTree => (None, None, false, is_local_project),
            Self::Default => {
                if is_local_project {
                    (None, None, false, false)
                } else {
                    (
                        default_project_worktree(worktrees).map(|wt| wt.id.clone()),
                        None,
                        false,
                        false,
                    )
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadlessChatLaunchRequest {
    pub project_id: String,
    pub worktree: WorktreeChoice,
}

#[derive(Clone, Copy)]
pub struct HeadlessChatLaunchCtx {
    pending: RwSignal<Option<HeadlessChatLaunchRequest>>,
    set_url_state: WriteSignal<UrlState>,
    on_close_overlays: Callback<()>,
}

impl HeadlessChatLaunchCtx {
    #[must_use]
    pub fn new(set_url_state: WriteSignal<UrlState>, on_close_overlays: Callback<()>) -> Self {
        Self {
            pending: RwSignal::new(None),
            set_url_state,
            on_close_overlays,
        }
    }

    pub fn launch(self, project_id: String, worktree: WorktreeChoice) {
        self.on_close_overlays.run(());
        self.set_url_state.update(|current| {
            current.close_sheet();
            current.open_project_headless_chat_target(project_id.clone(), ChatRouteTarget::NewChat);
        });
        self.pending.set(Some(HeadlessChatLaunchRequest {
            project_id,
            worktree,
        }));
    }

    pub fn track_pending(self) {
        self.pending.track();
    }

    pub fn clear_if_stale_for_url(self, url_state: &UrlState) {
        let stale = self.pending.with_untracked(|slot| {
            slot.as_ref().is_some_and(|req| {
                !url_state.is_headless_chat_mode()
                    || url_state.project_id() != Some(req.project_id.as_str())
            })
        });
        if stale {
            self.pending.set(None);
        }
    }

    #[must_use]
    pub fn take_for_project(self, project_id: &str) -> Option<HeadlessChatLaunchRequest> {
        let matches = self.pending.with_untracked(|slot| {
            slot.as_ref()
                .is_some_and(|req| req.project_id == project_id)
        });
        if !matches {
            return None;
        }
        self.pending.try_update(Option::take).flatten()
    }
}

#[derive(Clone, Copy)]
pub(in crate::manager) struct CodingSessionControlsCtx {
    pub(in crate::manager) is_managed_git: Memo<bool>,
    pub(in crate::manager) is_local_project: Memo<bool>,
    pub(in crate::manager) worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub(in crate::manager) active_conversation: Memo<Option<ManagerConversationDto>>,
    pub(in crate::manager) pending_worktree: RwSignal<WorktreeChoice>,
    pub(in crate::manager) worktree_menu_open: RwSignal<bool>,
    pub(in crate::manager) updating_worktree: Memo<bool>,
    pub(in crate::manager) worktree_switch_disabled: Memo<bool>,
    pub(in crate::manager) worktree_disabled_running: Memo<bool>,
    pub(in crate::manager) sessions_mode: Memo<SessionsMode>,
    pub(in crate::manager) terminal_count: Memo<usize>,
    pub(in crate::manager) on_select_existing_worktree: Callback<String>,
    pub(in crate::manager) on_select_in_tree: Callback<()>,
    pub(in crate::manager) on_create_worktree: Callback<Option<String>>,
    pub(in crate::manager) on_select_sessions_mode: Callback<SessionsMode>,
    pub(in crate::manager) on_before_open_worktree_menu: Callback<()>,
    pub(in crate::manager) on_open_board_task: Callback<i64>,
}

#[component]
pub fn SessionsModeSwitcher(
    #[prop(into)] active_mode: Signal<SessionsMode>,
    terminal_count: Memo<usize>,
    on_select_mode: Callback<SessionsMode>,
    #[prop(default = false)] compact: bool,
    #[prop(default = false)] attached: bool,
) -> impl IntoView {
    let wrap_cls = if attached {
        "inline-flex items-center gap-0.5 p-0.5 rounded-[8.5px] bg-dock-seg-well flex-none"
    } else if compact {
        "inline-flex items-center gap-0.5 p-0.5 rounded-[8.5px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] flex-none"
    } else {
        "inline-flex items-center gap-0.5 p-0.5 rounded-[9px] bg-surface/85 shadow-[inset_0_0_0_1px_var(--border)] flex-none"
    };

    let option_cls = move |selected: bool| {
        let size = if compact {
            "h-7 min-w-7 px-1.5 text-[11.5px]"
        } else {
            "h-[34px] min-w-[34px] px-2 text-[12px]"
        };
        if selected {
            format!(
                "{size} rounded-[7px] inline-flex items-center justify-center gap-1 font-semibold text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-default whitespace-nowrap focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            )
        } else {
            format!(
                "{size} rounded-[7px] inline-flex items-center justify-center gap-1 font-medium text-text-muted hover:text-text-strong hover:bg-hover transition-colors cursor-pointer whitespace-nowrap focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            )
        }
    };

    view! {
        <div
            class=wrap_cls
            role="group"
            aria-label="Sessions mode"
            on:click=move |event| event.stop_propagation()
        >
            <button
                type="button"
                aria-label="Headless chat"
                aria-pressed=move || if active_mode.get() == SessionsMode::Chat { "true" } else { "false" }
                title="Headless chat"
                class=move || option_cls(active_mode.get() == SessionsMode::Chat)
                on:click=move |_| {
                    if active_mode.get_untracked() != SessionsMode::Chat {
                        on_select_mode.run(SessionsMode::Chat);
                    }
                }
            >
                <IconMessageSquare class="!w-3.5 !h-3.5 flex-none" />
            </button>
            <button
                type="button"
                aria-label="Terminal"
                aria-pressed=move || if active_mode.get() == SessionsMode::Terminal { "true" } else { "false" }
                title="Terminal"
                class=move || option_cls(active_mode.get() == SessionsMode::Terminal)
                on:click=move |_| {
                    if active_mode.get_untracked() != SessionsMode::Terminal {
                        on_select_mode.run(SessionsMode::Terminal);
                    }
                }
            >
                <IconTerminal class="!w-3.5 !h-3.5 flex-none" />
                <Show when=move || terminal_count.get() != 0>
                    <span class="min-w-[16px] h-[16px] px-1 rounded-[5px] bg-hover text-text text-[10.5px] font-semibold font-mono grid place-items-center tabular-nums">
                        {move || terminal_count.get()}
                    </span>
                </Show>
            </button>
        </div>
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeBadgeDisplay {
    label: String,
    is_primary: bool,
    selected_id: Option<String>,
    is_in_tree: bool,
}

fn resolve_worktree_badge(
    active_conversation: Option<&ManagerConversationDto>,
    pending_worktree: &WorktreeChoice,
    worktrees: &[ProjectWorktreeRecord],
    is_local_project: bool,
) -> WorktreeBadgeDisplay {
    if let Some(conv) = active_conversation {
        let matched = conv
            .worktree_id
            .as_deref()
            .and_then(|id| worktrees.iter().find(|wt| wt.id == id));
        let is_in_tree =
            conv.worktree_id.is_none() && is_local_project && conv.checkout_mode.is_in_tree();
        let fallback_label = if is_in_tree {
            "Local checkout"
        } else if conv.worktree_id.is_none() && is_local_project {
            "New worktree"
        } else {
            "Worktree"
        };
        let label = conv
            .worktree_branch
            .as_deref()
            .filter(|branch| !branch.is_empty())
            .or_else(|| matched.map(worktree_branch_label))
            .unwrap_or(fallback_label)
            .to_owned();
        return WorktreeBadgeDisplay {
            label,
            is_primary: matched.is_some_and(|wt| wt.is_primary),
            selected_id: conv.worktree_id.clone(),
            is_in_tree,
        };
    }

    match pending_worktree {
        WorktreeChoice::Existing(id) => {
            let matched = worktrees.iter().find(|wt| wt.id == *id);
            let label = matched.map_or_else(
                || String::from("Worktree"),
                |wt| worktree_branch_label(wt).to_owned(),
            );
            WorktreeBadgeDisplay {
                label,
                is_primary: matched.is_some_and(|wt| wt.is_primary),
                selected_id: Some(id.clone()),
                is_in_tree: false,
            }
        }
        WorktreeChoice::InTree => WorktreeBadgeDisplay {
            label: String::from("Local checkout"),
            is_primary: false,
            selected_id: None,
            is_in_tree: true,
        },
        WorktreeChoice::CreateNew { branch } => WorktreeBadgeDisplay {
            label: branch
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .map_or_else(
                    || String::from("New worktree"),
                    |name| format!("New: {name}"),
                ),
            is_primary: false,
            selected_id: None,
            is_in_tree: false,
        },
        WorktreeChoice::Default => {
            if is_local_project {
                WorktreeBadgeDisplay {
                    label: String::from("New worktree"),
                    is_primary: false,
                    selected_id: None,
                    is_in_tree: false,
                }
            } else if let Some(default_wt) = default_project_worktree(worktrees) {
                WorktreeBadgeDisplay {
                    label: worktree_branch_label(default_wt).to_owned(),
                    is_primary: default_wt.is_primary,
                    selected_id: Some(default_wt.id.clone()),
                    is_in_tree: false,
                }
            } else {
                WorktreeBadgeDisplay {
                    label: String::from("Default branch"),
                    is_primary: false,
                    selected_id: None,
                    is_in_tree: false,
                }
            }
        }
    }
}

#[component]
pub(in crate::manager) fn SessionWorktreeSelector(ctx: CodingSessionControlsCtx) -> impl IntoView {
    let is_local_project = ctx.is_local_project;
    let badge = Memo::new(move |_| {
        let local = is_local_project.get();
        ctx.active_conversation.with(|conv| {
            ctx.pending_worktree.with(|choice| {
                ctx.worktrees
                    .with(|list| resolve_worktree_badge(conv.as_ref(), choice, list, local))
            })
        })
    });

    let close_when_disabled = Effect::new(move |_| {
        if ctx.worktree_switch_disabled.get() && ctx.worktree_menu_open.get_untracked() {
            ctx.worktree_menu_open.set(false);
        }
    });
    on_cleanup(move || close_when_disabled.stop());

    let trigger_cls = move || {
        let state = if ctx.worktree_menu_open.get() {
            "bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)]"
        } else {
            "bg-surface/80 hover:enabled:bg-surface-hi text-text hover:enabled:text-text-strong shadow-[inset_0_0_0_1px_var(--border)]"
        };
        format!(
            "h-7 max-md:h-[38px] px-2 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] font-medium max-w-[180px] max-md:max-w-full min-w-0 cursor-pointer transition-colors flex-[0_1_auto] disabled:opacity-50 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus {state}"
        )
    };

    view! {
        <Show when=move || ctx.is_managed_git.get()>
            <div
                class="md:relative max-md:static inline-flex items-center min-w-0 flex-[0_1_auto]"
                on:click=move |event| event.stop_propagation()
            >
                <button
                    type="button"
                    aria-label="Select worktree"
                    aria-haspopup="dialog"
                    aria-expanded=move || if ctx.worktree_menu_open.get() { "true" } else { "false" }
                    disabled=move || ctx.worktree_switch_disabled.get()
                    title=move || {
                        if ctx.updating_worktree.get() {
                            String::from("Updating worktree…")
                        } else if ctx.worktree_disabled_running.get() {
                            String::from("Cannot switch worktree while a turn is running")
                        } else {
                            format!("Worktree: {}", badge.get().label)
                        }
                    }
                    class=trigger_cls
                    on:click=move |_| {
                        if ctx.worktree_switch_disabled.get_untracked() {
                            return;
                        }
                        let will_open = !ctx.worktree_menu_open.get_untracked();
                        if will_open {
                            ctx.on_before_open_worktree_menu.run(());
                        }
                        ctx.worktree_menu_open.set(will_open);
                    }
                >
                    {move || {
                        if ctx.updating_worktree.get() {
                            view! { <Spinner class="!w-3.5 !h-3.5 flex-none" /> }.into_any()
                        } else {
                            view! { <IconGitBranch class="!w-3.5 !h-3.5 text-text-muted flex-none" /> }.into_any()
                        }
                    }}
                    <span class="font-mono truncate">{move || badge.get().label}</span>
                    <Show when=move || badge.get().is_primary>
                        <span class="max-lg:hidden flex-none px-1 py-px rounded-[4px] bg-hover text-[10px] font-medium text-text-muted">
                            "Primary"
                        </span>
                    </Show>
                    <IconChevronDown class="!w-3 !h-3 text-text-muted flex-none" />
                </button>

                <Show when=move || ctx.worktree_menu_open.get()>
                    <SessionWorktreePopover ctx=ctx badge=badge />
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn SessionWorktreePopover(
    ctx: CodingSessionControlsCtx,
    badge: Memo<WorktreeBadgeDisplay>,
) -> impl IntoView {
    let branch_draft = RwSignal::new(String::new());
    let close_menu = Callback::new(move |()| ctx.worktree_menu_open.set(false));
    attach_window_escape(close_menu);

    let submit_new_worktree = move || {
        if ctx.worktree_switch_disabled.get_untracked() {
            return;
        }
        let raw = branch_draft.get_untracked();
        let trimmed = raw.trim();
        let branch = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        branch_draft.set(String::new());
        ctx.worktree_menu_open.set(false);
        ctx.on_create_worktree.run(branch);
    };

    view! {
        <div
            class=format!(
                "{POP_SHEET} absolute top-[calc(100%+6px)] md:right-0 max-md:top-[calc(100%+4px)] max-md:left-3 max-md:right-3 w-[min(320px,calc(100vw-24px))] max-md:w-auto p-2 flex flex-col gap-1.5 z-[65]"
            )
            role="dialog"
            aria-label="Worktree selector"
        >
            <Show when=move || ctx.is_local_project.get() && ctx.active_conversation.with(Option::is_none)>
                <button
                    type="button"
                    class="w-full min-h-[34px] max-md:min-h-11 pointer-coarse:min-h-11 px-2 py-1 rounded-[8px] flex items-center gap-2 text-left hover:bg-hover transition-colors cursor-pointer"
                    on:click=move |_| {
                        ctx.worktree_menu_open.set(false);
                        ctx.on_select_in_tree.run(());
                    }
                >
                    <IconGitBranch class="!w-3.5 !h-3.5 text-text-faint flex-none" />
                    <span class="flex-1 min-w-0 text-[12.5px] font-medium text-text-strong truncate">
                        "Local checkout (in-tree)"
                    </span>
                    <Show when=move || badge.with(|b| b.is_in_tree)>
                        <IconCheck class="!w-3.5 !h-3.5 text-brand-text flex-none" />
                    </Show>
                </button>
                <div class="h-px mx-1 bg-border"></div>
            </Show>

            <div class="px-2 pt-1 pb-0.5 text-[11px] font-semibold text-text-faint">
                "Worktrees"
            </div>
            <div class="flex flex-col gap-0.5 max-h-[210px] overflow-y-auto overscroll-contain [scrollbar-width:thin]">
                <Show
                    when=move || !ctx.worktrees.with(Vec::is_empty)
                    fallback=|| view! {
                        <p class="px-2 py-2 text-[12px] text-text-faint">"No worktrees yet"</p>
                    }
                >
                    <For
                        each=move || ctx.worktrees.get()
                        key=|wt| wt.id.clone()
                        let:wt
                    >
                        {
                            let wt_id = wt.id.clone();
                            let wt_id_check = wt.id.clone();
                            let branch = worktree_branch_label(&wt).to_owned();
                            let is_primary = wt.is_primary;
                            let is_dirty = wt.dirty;
                            view! {
                                <button
                                    type="button"
                                    class="w-full min-h-[34px] px-2 py-1 rounded-[8px] flex items-center gap-2 text-left hover:bg-hover transition-colors cursor-pointer"
                                    on:click=move |_| {
                                        ctx.worktree_menu_open.set(false);
                                        ctx.on_select_existing_worktree.run(wt_id.clone());
                                    }
                                >
                                    <IconGitBranch class="!w-3.5 !h-3.5 text-text-faint flex-none" />
                                    <span class="flex-1 min-w-0 font-mono text-[12.5px] font-medium text-text-strong truncate">
                                        {branch}
                                    </span>
                                    {is_primary.then(|| view! {
                                        <span class="flex-none px-1.5 py-px rounded-[5px] bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-[10px] font-medium text-text-muted">
                                            "Primary"
                                        </span>
                                    })}
                                    {is_dirty.then(|| view! {
                                        <span
                                            class="w-1.5 h-1.5 rounded-full bg-warn flex-none"
                                            title="Uncommitted changes"
                                            aria-label="Dirty"
                                        ></span>
                                    })}
                                    <Show when=move || badge.with(|b| b.selected_id.as_deref() == Some(wt_id_check.as_str()))>
                                        <IconCheck class="!w-3.5 !h-3.5 text-brand-text flex-none" />
                                    </Show>
                                </button>
                            }
                        }
                    </For>
                </Show>
            </div>

            <div class="h-px mx-1 bg-border"></div>

            <form
                class="px-1 pb-0.5 flex flex-col gap-1.5"
                on:submit=move |event| {
                    event.prevent_default();
                    submit_new_worktree();
                }
            >
                <div class="text-[11px] font-semibold text-text-faint px-1">
                    "New worktree"
                </div>
                <div class="flex items-center gap-1.5">
                    <input
                        type="text"
                        class=format!("{FIELD} flex-1 min-w-0 h-8 px-2.5 rounded-[7px] border-0 font-mono !text-[12px]")
                        placeholder="Branch (blank = auto)"
                        aria-label="New worktree branch name"
                        autocomplete="off"
                        spellcheck="false"
                        prop:value=move || branch_draft.get()
                        on:input=move |event| branch_draft.set(event_target_value(&event))
                    />
                    <button
                        type="submit"
                        class="h-8 px-2.5 rounded-[7px] bg-surface-hi hover:bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1 text-[12px] font-medium flex-none cursor-pointer transition-colors"
                    >
                        <IconPlus class="!w-3.5 !h-3.5" />
                        <span>"Create"</span>
                    </button>
                </div>
            </form>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{ManagerConversationDto, ProjectWorktreeRecord};

    use super::{WorktreeChoice, resolve_worktree_badge};

    fn sample_worktree(
        id: &str,
        branch: &str,
        is_primary: bool,
        updated_at: i64,
    ) -> ProjectWorktreeRecord {
        ProjectWorktreeRecord {
            id: id.to_owned(),
            project_id: String::from("proj-1"),
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            current_branch: Some(branch.to_owned()),
            dirty: false,
            exists: true,
            path: format!("/srv/wt/{id}"),
            is_primary,
            task_id: None,
            moved_aside_path: None,
            created_at: 1,
            updated_at,
        }
    }

    #[test]
    fn worktree_choice_resolves_fields_for_managed_and_local_projects() {
        let primary = sample_worktree("wt-1", "main", true, 100);
        let feature = sample_worktree("wt-2", "feat/chat", false, 200);
        let list = [primary, feature];

        assert_eq!(
            WorktreeChoice::Default.to_create_worktree_fields_for_project(false, false, &list),
            (None, None, false, false)
        );
        assert_eq!(
            WorktreeChoice::Default.to_create_worktree_fields_for_project(true, false, &list),
            (Some(String::from("wt-2")), None, false, false)
        );
        assert_eq!(
            WorktreeChoice::Default.to_create_worktree_fields_for_project(true, true, &list),
            (None, None, false, false)
        );
        assert_eq!(
            WorktreeChoice::InTree.to_create_worktree_fields_for_project(true, true, &list),
            (None, None, false, true)
        );
        assert_eq!(
            WorktreeChoice::Default.to_create_worktree_fields_for_project(true, false, &[]),
            (None, None, false, false)
        );
        assert_eq!(
            WorktreeChoice::Existing(String::from("wt-1"))
                .to_create_worktree_fields_for_project(true, true, &list),
            (Some(String::from("wt-1")), None, false, false)
        );
        assert_eq!(
            WorktreeChoice::CreateNew {
                branch: Some(String::from("feat/new"))
            }
            .to_create_worktree_fields_for_project(true, true, &list),
            (None, Some(String::from("feat/new")), true, false)
        );
    }

    #[test]
    fn worktree_badge_uses_active_conversation_or_new_chat_choice() {
        let primary = sample_worktree("wt-1", "main", true, 100);
        let feature = sample_worktree("wt-2", "feat/chat", false, 200);
        let list = [primary, feature];

        let default_badge = resolve_worktree_badge(None, &WorktreeChoice::Default, &list, false);
        assert_eq!(default_badge.label, "feat/chat");
        assert!(!default_badge.is_primary);
        assert_eq!(default_badge.selected_id.as_deref(), Some("wt-2"));

        let local_git_default_badge =
            resolve_worktree_badge(None, &WorktreeChoice::Default, &list, true);
        assert_eq!(local_git_default_badge.label, "New worktree");
        assert!(!local_git_default_badge.is_primary);
        assert_eq!(local_git_default_badge.selected_id, None);
        assert!(!local_git_default_badge.is_in_tree);

        let local_in_tree_pending =
            resolve_worktree_badge(None, &WorktreeChoice::InTree, &list, true);
        assert_eq!(local_in_tree_pending.label, "Local checkout");
        assert!(local_in_tree_pending.is_in_tree);

        let existing_badge = resolve_worktree_badge(
            None,
            &WorktreeChoice::Existing(String::from("wt-1")),
            &list,
            false,
        );
        assert_eq!(existing_badge.label, "main");
        assert!(existing_badge.is_primary);

        let conv = ManagerConversationDto {
            id: 5,
            project_id: Some(String::from("proj-1")),
            scratch: None,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 1,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: None,
            is_running: false,
            worktree_id: Some(String::from("wt-1")),
            worktree_branch: Some(String::from("main")),
            checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
        };
        let active_badge = resolve_worktree_badge(
            Some(&conv),
            &WorktreeChoice::CreateNew { branch: None },
            &list,
            false,
        );
        assert_eq!(active_badge.label, "main");
        assert!(active_badge.is_primary);
        assert_eq!(active_badge.selected_id.as_deref(), Some("wt-1"));

        let mut local_unbound_conv = conv.clone();
        local_unbound_conv.worktree_id = None;
        local_unbound_conv.worktree_branch = None;
        let local_unbound_badge = resolve_worktree_badge(
            Some(&local_unbound_conv),
            &WorktreeChoice::Default,
            &list,
            true,
        );
        assert_eq!(local_unbound_badge.label, "New worktree");
        assert!(!local_unbound_badge.is_in_tree);

        let mut local_in_tree_conv = conv;
        local_in_tree_conv.worktree_id = None;
        local_in_tree_conv.worktree_branch = None;
        local_in_tree_conv.checkout_mode = beamshift_contracts::ConversationCheckoutMode::InTree;
        let local_in_tree_badge = resolve_worktree_badge(
            Some(&local_in_tree_conv),
            &WorktreeChoice::Default,
            &list,
            true,
        );
        assert_eq!(local_in_tree_badge.label, "Local checkout");
        assert!(local_in_tree_badge.is_in_tree);
        assert_eq!(local_in_tree_badge.selected_id, None);
    }
}
