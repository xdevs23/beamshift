// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateWorktreeRequest, HarnessId, PathConflictActionWire, ProjectWorktreeRecord,
    RunningVmSummary, TabStateWire, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::icons::{
    IconChevronRight, IconClock, IconGitBranch, IconLock, IconPlus, IconTerminal, IconTrash,
};
use crate::project_display::{
    find_tab_worktree, find_worktree_for_path, format_worktree_count, host_shell_label,
    is_non_shell_entrypoint, worktree_branch_label,
};
use crate::sessions::{format_relative_age, use_minute_clock};
use crate::shell::OpenTabAction;
use crate::spinner::Spinner;
use crate::styles::{
    BTN, FIELD, POP_SHEET, SEGMENT_GROUP, SEGMENT_OPTION, STAGE_CARD, STAGE_ICON_BOX,
};
use crate::worktree_dialogs::{
    DeleteBusyAction, WorktreeConflictPrompt, WorktreeConflictResolution, WorktreeConflictState,
    WorktreeDeleteConfirmAction, WorktreeDeletePrompt, WorktreeDeletePromptState,
    WorktreeDeleteTarget,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum LauncherTab {
    #[default]
    NewWorktree,
    Existing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LauncherTabState {
    tab: LauncherTab,
    user_picked_tab: bool,
}

const LOCAL_CHECKOUT_LABEL: &str = "Local checkout";

const PRIMARY_BADGE: &str = "flex-none px-1.5 py-px rounded-[5px] bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-[10.5px] font-medium text-text-muted whitespace-nowrap";

#[derive(Debug, Clone, PartialEq, Eq)]
enum LauncherTarget {
    LocalCheckout,
    Worktree(String),
}

impl LauncherTarget {
    fn is_worktree(&self, worktree_id: &str) -> bool {
        matches!(self, Self::Worktree(id) if id == worktree_id)
    }

    fn into_worktree_id(self) -> Option<String> {
        match self {
            Self::LocalCheckout => None,
            Self::Worktree(id) => Some(id),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LauncherTargets<'a> {
    is_local_project: bool,
    worktrees: &'a [ProjectWorktreeRecord],
    loading: bool,
    has_error: bool,
}

impl LauncherTargets<'_> {
    const fn is_empty(self) -> bool {
        !self.is_local_project && self.worktrees.is_empty()
    }

    fn count(self) -> usize {
        self.worktrees.len() + usize::from(self.is_local_project)
    }

    fn find_worktree(&self, worktree_id: &str) -> Option<&ProjectWorktreeRecord> {
        self.worktrees.iter().find(|wt| wt.id == worktree_id)
    }

    fn contains(self, target: &LauncherTarget) -> bool {
        match target {
            LauncherTarget::LocalCheckout => self.is_local_project,
            LauncherTarget::Worktree(id) => self.find_worktree(id).is_some(),
        }
    }

    fn default_target(self) -> Option<LauncherTarget> {
        if self.is_local_project {
            return Some(LauncherTarget::LocalCheckout);
        }
        self.worktrees
            .first()
            .map(|wt| LauncherTarget::Worktree(wt.id.clone()))
    }

    fn target_label(self, target: &LauncherTarget) -> Option<String> {
        match target {
            LauncherTarget::LocalCheckout => Some(LOCAL_CHECKOUT_LABEL.to_owned()),
            LauncherTarget::Worktree(id) => self
                .find_worktree(id)
                .map(|wt| worktree_branch_label(wt).to_owned()),
        }
    }
}

fn launcher_summary_label(targets: LauncherTargets<'_>) -> String {
    let count = targets.worktrees.len();
    match (targets.is_local_project, count) {
        (true, 0) => LOCAL_CHECKOUT_LABEL.to_owned(),
        (true, _) => format!("{LOCAL_CHECKOUT_LABEL} · {}", format_worktree_count(count)),
        (false, 0) if targets.has_error => String::from("Worktrees unavailable"),
        (false, 0) if targets.loading => String::from("Loading worktrees…"),
        (false, _) => format_worktree_count(count),
    }
}

fn existing_tab_label(targets: LauncherTargets<'_>) -> String {
    if targets.worktrees.is_empty() && (targets.has_error || targets.loading) {
        String::from("Existing")
    } else {
        format!("Existing ({})", targets.count())
    }
}

const fn initial_launcher_tab(targets: LauncherTargets<'_>) -> LauncherTab {
    if targets.is_empty() {
        LauncherTab::NewWorktree
    } else {
        LauncherTab::Existing
    }
}

const fn reconcile_launcher_tab(
    current: LauncherTabState,
    project_switched: bool,
    targets: LauncherTargets<'_>,
) -> LauncherTabState {
    if project_switched {
        return LauncherTabState {
            tab: initial_launcher_tab(targets),
            user_picked_tab: false,
        };
    }
    if targets.is_empty() {
        if !targets.loading && !targets.has_error && matches!(current.tab, LauncherTab::Existing) {
            return LauncherTabState {
                tab: LauncherTab::NewWorktree,
                user_picked_tab: false,
            };
        }
        return current;
    }
    if !current.user_picked_tab {
        return LauncherTabState {
            tab: LauncherTab::Existing,
            user_picked_tab: false,
        };
    }
    current
}

fn reconcile_launcher_target(
    current: Option<LauncherTarget>,
    project_switched: bool,
    targets: LauncherTargets<'_>,
) -> Option<LauncherTarget> {
    current
        .filter(|target| {
            let list_may_be_stale = (targets.loading || targets.has_error)
                && matches!(target, LauncherTarget::Worktree(_));
            !project_switched && (list_may_be_stale || targets.contains(target))
        })
        .or_else(|| targets.default_target())
}

const fn launcher_row_class(is_selected: bool) -> &'static str {
    if is_selected {
        "flex items-center gap-1 rounded-[9px] p-0.5 bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors"
    } else {
        "flex items-center gap-1 rounded-[9px] p-0.5 hover:bg-hover transition-colors"
    }
}

const fn can_delete_worktree(worktree: &ProjectWorktreeRecord, is_open: bool) -> bool {
    !worktree.is_primary && !is_open
}

#[derive(Clone, Copy)]
pub struct WorktreeLauncherCtx {
    pub project_id: Memo<Option<String>>,
    pub project_name: Memo<String>,
    pub is_local_project: Memo<bool>,
    pub worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub worktrees_loading: Memo<bool>,
    pub worktrees_error: Memo<Option<String>>,
    pub tabs: Memo<Vec<TabSummary>>,
    pub detached_vms: Memo<Vec<RunningVmSummary>>,
    pub vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    pub vm_loading: ReadSignal<bool>,
    pub open_tab: Callback<OpenTabAction>,
    pub on_worktrees_changed: Callback<()>,
    pub show_toast: Callback<(String, bool)>,
}

impl WorktreeLauncherCtx {
    fn with_targets<T>(self, read: impl FnOnce(LauncherTargets<'_>) -> T) -> T {
        let is_local_project = self.is_local_project.get();
        let loading = self.worktrees_loading.get();
        let has_error = self.worktrees_error.with(Option::is_some);
        self.worktrees.with(|worktrees| {
            read(LauncherTargets {
                is_local_project,
                worktrees,
                loading,
                has_error,
            })
        })
    }
}

#[component]
pub fn WorktreeLauncherPopover(ctx: WorktreeLauncherCtx, placement: &'static str) -> impl IntoView {
    view! {
        <section
            class=format!("{POP_SHEET} {placement} p-2 flex flex-col gap-1.5 overflow-hidden")
            aria-label="Open terminal worktree"
            on:click=move |event| event.stop_propagation()
        >
            <div class="flex items-center justify-between gap-2 px-1.5 pt-0.5 min-w-0">
                <span class="font-display text-[13.5px] font-semibold text-text-strong whitespace-nowrap">
                    "New terminal"
                </span>
                <span class="inline-flex items-center gap-1 font-mono text-[11px] text-text-faint min-w-0">
                    <IconGitBranch class="!w-3 !h-3 flex-none" />
                    <span class="truncate">{move || ctx.project_name.get()}</span>
                </span>
            </div>
            <WorktreeLauncherBody ctx=ctx />
        </section>
    }
}

#[component]
pub fn WorktreeLauncherCard(ctx: WorktreeLauncherCtx) -> impl IntoView {
    let summary_label = move || ctx.with_targets(launcher_summary_label);

    view! {
        <div
            class=format!("{STAGE_CARD} !w-[min(420px,100%)] !p-5 max-md:!p-4 !text-left !items-stretch gap-3")
            on:click=move |event| event.stop_propagation()
        >
            <div class="flex flex-col items-center text-center gap-1.5">
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconTerminal />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">
                    "No open terminals"
                </h1>
                <div class="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md bg-well shadow-[inset_0_0_0_1px_var(--border)] text-xs text-text-muted">
                    <IconGitBranch class="!w-3 !h-3 flex-none" />
                    <span class="tabular-nums">{summary_label}</span>
                </div>
            </div>
            <WorktreeLauncherBody ctx=ctx />
        </div>
    }
}

#[component]
fn WorktreeLauncherBody(ctx: WorktreeLauncherCtx) -> impl IntoView {
    let can_write_worktrees =
        can_project_memo(ctx.project_id, AccessCtx::can_project_worktrees_write);
    let tab = RwSignal::new(if can_write_worktrees.get_untracked() {
        untrack(|| ctx.with_targets(initial_launcher_tab))
    } else {
        LauncherTab::Existing
    });
    let user_picked_tab = RwSignal::new(false);
    let last_project_id = RwSignal::new(ctx.project_id.get_untracked());
    let branch_draft = RwSignal::new(String::new());
    let selected_target = RwSignal::new(Option::<LauncherTarget>::None);
    let delete_prompt = RwSignal::new(Option::<WorktreeDeletePromptState>::None);
    let creating_wt = RwSignal::new(false);
    let deleting_wt_id = RwSignal::new(Option::<String>::None);
    let now_secs = use_minute_clock();

    let sync_selection = Effect::new(move |_| {
        let project_id = ctx.project_id.get();
        let project_switched = project_id != last_project_id.get_untracked();
        if project_switched {
            last_project_id.set(project_id);
        }
        let current_state = LauncherTabState {
            tab: tab.get_untracked(),
            user_picked_tab: user_picked_tab.get_untracked(),
        };
        let next_state = if can_write_worktrees.get() {
            ctx.with_targets(|targets| {
                reconcile_launcher_tab(current_state, project_switched, targets)
            })
        } else {
            LauncherTabState {
                tab: LauncherTab::Existing,
                user_picked_tab: false,
            }
        };
        if next_state.tab != current_state.tab {
            tab.set(next_state.tab);
        }
        if next_state.user_picked_tab != current_state.user_picked_tab {
            user_picked_tab.set(next_state.user_picked_tab);
        }
        let current_target = selected_target.get_untracked();
        let next_target = ctx.with_targets(|targets| {
            reconcile_launcher_target(current_target.clone(), project_switched, targets)
        });
        if next_target != current_target {
            selected_target.set(next_target);
        }
        if let Some(prompt_wt_id) =
            delete_prompt.with_untracked(|slot| slot.as_ref().map(|s| s.target.worktree_id.clone()))
            && !ctx.with_targets(|targets| {
                targets
                    .find_worktree(&prompt_wt_id)
                    .is_some_and(|wt| !wt.is_primary)
            })
        {
            delete_prompt.set(None);
        }
    });
    on_cleanup(move || sync_selection.stop());

    let on_created = Callback::new(move |(project_id, wt_id): (String, String)| {
        if tab.is_disposed() {
            return;
        }
        if ctx.project_id.get_untracked().as_deref() != Some(project_id.as_str()) {
            return;
        }
        branch_draft.set(String::new());
        selected_target.set(Some(LauncherTarget::Worktree(wt_id)));
        user_picked_tab.set(true);
        tab.set(LauncherTab::Existing);
    });

    let existing_label = move || ctx.with_targets(existing_tab_label);

    view! {
        <div class="flex flex-col gap-1.5 min-h-0 flex-1">
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Worktree mode">
                <button
                    type="button"
                    role="radio"
                    aria-checked=move || if tab.get() == LauncherTab::Existing { "true" } else { "false" }
                    disabled=move || creating_wt.get()
                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2 disabled:opacity-45 disabled:cursor-default")
                    on:click=move |_| {
                        delete_prompt.set(None);
                        user_picked_tab.set(true);
                        tab.set(LauncherTab::Existing);
                    }
                >
                    <IconClock class="!w-3.5 !h-3.5 flex-none" />
                    <span class="truncate tabular-nums">{existing_label}</span>
                </button>
                <Show when=move || can_write_worktrees.get()>
                    <button
                        type="button"
                        role="radio"
                        aria-checked=move || if tab.get() == LauncherTab::NewWorktree { "true" } else { "false" }
                        disabled=move || creating_wt.get()
                        class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-2 disabled:opacity-45 disabled:cursor-default")
                        on:click=move |_| {
                            delete_prompt.set(None);
                            user_picked_tab.set(true);
                            tab.set(LauncherTab::NewWorktree);
                        }
                    >
                        <IconPlus class="!w-3.5 !h-3.5 flex-none" />
                        <span class="truncate">"New worktree"</span>
                    </button>
                </Show>
            </div>

            {move || match (tab.get(), can_write_worktrees.get()) {
                (LauncherTab::NewWorktree, true) => view! {
                    <NewWorktreePane
                        ctx=ctx
                        branch_draft=branch_draft
                        creating_wt=creating_wt
                        on_created=on_created
                    />
                }
                .into_any(),
                _ => view! {
                    <ExistingWorktreesPane
                        ctx=ctx
                        selected_target=selected_target
                        delete_prompt=delete_prompt
                        deleting_wt_id=deleting_wt_id
                        now_secs=now_secs
                    />
                }
                .into_any(),
            }}
        </div>
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingWorktreeLaunch {
    CreateOnly,
    LaunchVm {
        project_id: String,
        entrypoint: Option<String>,
        harness: Option<HarnessId>,
        label: String,
    },
    LocalShell {
        project_id: String,
        label: String,
    },
}

#[component]
fn NewWorktreePane(
    ctx: WorktreeLauncherCtx,
    branch_draft: RwSignal<String>,
    creating_wt: RwSignal<bool>,
    on_created: Callback<(String, String)>,
) -> impl IntoView {
    let conflict = RwSignal::new(Option::<WorktreeConflictState>::None);
    let pending_launch = RwSignal::new(PendingWorktreeLaunch::CreateOnly);

    let submit_create = Callback::new(
        move |(branch, on_conflict, force, launch): (
            Option<String>,
            Option<PathConflictActionWire>,
            bool,
            PendingWorktreeLaunch,
        )| {
            if creating_wt.get_untracked() {
                return;
            }
            let Some(project_id) = ctx.project_id.get_untracked() else {
                return;
            };
            creating_wt.set(true);
            let branch_for_retry = branch.clone();
            let launch_for_retry = launch.clone();
            spawn_local(async move {
                let result = api::create_project_worktree(
                    &project_id,
                    &CreateWorktreeRequest {
                        name: None,
                        branch,
                        repo_paths: Vec::new(),
                        on_conflict,
                        force,
                    },
                )
                .await;
                let ui_alive = !creating_wt.is_disposed();
                if ui_alive {
                    creating_wt.set(false);
                }
                match result {
                    Ok(created) => {
                        if ui_alive {
                            conflict.set(None);
                            pending_launch.set(PendingWorktreeLaunch::CreateOnly);
                        }
                        let label = worktree_branch_label(&created).to_owned();
                        let moved_aside = created.moved_aside_path.clone();
                        ctx.on_worktrees_changed.run(());
                        match launch {
                            PendingWorktreeLaunch::CreateOnly => {
                                if ui_alive {
                                    on_created.run((project_id, created.id));
                                }
                                let toast = match (on_conflict, moved_aside) {
                                    (Some(PathConflictActionWire::MoveAside), Some(backup)) => {
                                        format!(
                                            "Created worktree {label}. Previous folder moved to {backup}"
                                        )
                                    }
                                    (Some(PathConflictActionWire::Reuse), _) => {
                                        format!("Reused worktree {label}")
                                    }
                                    (Some(PathConflictActionWire::Convert), _) => {
                                        format!("Converted folder into worktree {label}")
                                    }
                                    (Some(PathConflictActionWire::Delete), _) => {
                                        format!("Replaced worktree {label}")
                                    }
                                    _ => format!("Created worktree {label}"),
                                };
                                ctx.show_toast.run((toast, false));
                            }
                            PendingWorktreeLaunch::LaunchVm {
                                project_id: launch_pid,
                                entrypoint,
                                harness,
                                label: launch_label,
                            } => {
                                if ui_alive
                                    && ctx.project_id.try_get_untracked().flatten().as_deref()
                                        == Some(launch_pid.as_str())
                                {
                                    branch_draft.set(String::new());
                                }
                                if let Some(backup) = moved_aside {
                                    ctx.show_toast
                                        .run((format!("Previous folder moved to {backup}"), false));
                                }
                                ctx.open_tab.run(OpenTabAction::Launch {
                                    project_id: launch_pid,
                                    entrypoint,
                                    harness,
                                    label: launch_label,
                                    worktree_id: Some(created.id),
                                    branch: None,
                                    create_worktree: false,
                                });
                            }
                            PendingWorktreeLaunch::LocalShell {
                                project_id: launch_pid,
                                label: shell_label,
                            } => {
                                if ui_alive
                                    && ctx.project_id.try_get_untracked().flatten().as_deref()
                                        == Some(launch_pid.as_str())
                                {
                                    branch_draft.set(String::new());
                                }
                                if let Some(backup) = moved_aside {
                                    ctx.show_toast
                                        .run((format!("Previous folder moved to {backup}"), false));
                                }
                                ctx.open_tab.run(OpenTabAction::Local {
                                    project_id: launch_pid,
                                    label: shell_label,
                                    worktree_id: Some(created.id),
                                    branch: None,
                                    create_worktree: false,
                                });
                            }
                        }
                    }
                    Err(err) => {
                        if let Some(details) = err.path_conflict_details().cloned()
                            && ui_alive
                        {
                            pending_launch.set(launch_for_retry);
                            conflict.set(Some(WorktreeConflictState {
                                branch: branch_for_retry,
                                details,
                            }));
                        } else {
                            ctx.show_toast.run((err.to_string(), true));
                        }
                    }
                }
            });
        },
    );

    let create_only = move || {
        let raw_branch = branch_draft.get_untracked();
        let trimmed = raw_branch.trim();
        let branch = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        conflict.set(None);
        submit_create.run((branch, None, false, PendingWorktreeLaunch::CreateOnly));
    };

    let resolve_conflict = Callback::new(move |resolution: WorktreeConflictResolution| {
        let branch = conflict.with_untracked(|slot| slot.as_ref().and_then(|c| c.branch.clone()));
        let launch = pending_launch.get_untracked();
        submit_create.run((branch, Some(resolution.action), resolution.force, launch));
    });

    let draft_branch_arg = move || {
        let raw = branch_draft.get_untracked();
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let can_vm_use = can_project_memo(ctx.project_id, AccessCtx::can_project_vm_use);
    let can_local_shell = can_project_memo(ctx.project_id, AccessCtx::can_project_shell_local);
    let consent = use_context::<HarnessConsentCtx>();

    view! {
        <div class="flex flex-col gap-1.5 min-h-0">
            <form
                class="px-1 pt-1 pb-0.5 flex flex-col gap-[5px]"
                on:submit=move |event| {
                    event.prevent_default();
                    create_only();
                }
            >
                <div class="flex items-baseline justify-between gap-2">
                    <label for="wt-new-branch-input" class="text-[12px] font-medium text-text-muted">
                        "Branch name"
                    </label>
                    <span class="text-[11px] text-text-faint">"existing, new, or auto"</span>
                </div>
                <div class="relative flex items-center gap-1.5 min-w-0">
                    <div class="relative flex-1 min-w-0 flex items-center">
                        <IconGitBranch class="!w-3.5 !h-3.5 absolute left-2.5 text-text-faint" />
                        <input
                            id="wt-new-branch-input"
                            type="text"
                            class=format!("{FIELD} w-full h-9 max-md:h-11 pl-8 pr-2.5 rounded-[7px] border-0 font-mono [font-variant-ligatures:none] !text-[12.5px] max-md:!text-base")
                            placeholder="Existing or new branch (blank = auto)"
                            aria-label="New worktree branch name"
                            autocomplete="off"
                            spellcheck="false"
                            disabled=move || creating_wt.get()
                            prop:value=move || branch_draft.get()
                            on:input=move |event| {
                                branch_draft.set(event_target_value(&event));
                                conflict.set(None);
                            }
                        />
                    </div>
                    <button
                        type="submit"
                        class="w-9 h-9 max-md:w-11 max-md:h-11 flex-none grid place-items-center rounded-[7px] bg-surface-hi hover:enabled:bg-active text-text-muted hover:enabled:text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                        title="Create worktree without launching"
                        aria-label="Create worktree"
                        disabled=move || creating_wt.get()
                    >
                        {move || if creating_wt.get() {
                            view! { <Spinner class="!w-3.5 !h-3.5" /> }.into_any()
                        } else {
                            view! { <IconPlus class="!w-3.5 !h-3.5" /> }.into_any()
                        }}
                    </button>
                </div>
            </form>

            <WorktreeConflictPrompt
                conflict=conflict
                busy=creating_wt
                on_resolve=resolve_conflict
            />

            <div class="h-px mx-1.5 bg-border flex-none"></div>

            <div class="flex flex-col gap-0.5 min-h-0 overflow-y-auto overscroll-contain [scrollbar-width:thin]">
                {move || {
                    let allow_vm = can_vm_use.get();
                    let allow_local = can_local_shell.get();
                    let catalog = ctx.vm_catalog.get();
                    let shell_label = host_shell_label(catalog.as_ref());
                    let shell_flag = format!("{shell_label} on host");
                    let vm_section = if allow_vm {
                        match catalog {
                        Some(catalog) => catalog
                            .entrypoints
                            .into_iter()
                            .map(|ep| {
                                let harness = ep.harness.clone();
                                let is_nonfree = harness
                                    .as_ref()
                                    .is_some_and(|id| consent.is_some_and(|c| c.is_nonfree(id)));
                                let locked_harness = harness.as_ref().and_then(|id| {
                                    consent
                                        .filter(|c| c.is_harness_locked(id))
                                        .map(|_| id.clone())
                                });
                                let label = ep.label.clone();
                                let ep_opt = is_non_shell_entrypoint(&ep.id).then_some(ep.id);
                                if let (Some(consent_ctx), Some(locked)) =
                                    (consent, locked_harness)
                                {
                                    let vendor = consent_ctx.vendor(&locked);
                                    view! {
                                        <button
                                            type="button"
                                            class="w-full min-h-[42px] max-md:min-h-11 px-2.5 py-1.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] hover:enabled:bg-hover hover:enabled:shadow-[inset_0_0_0_1px_var(--warn-ring)] flex items-center gap-2.5 text-left transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                            disabled=move || creating_wt.get()
                                            on:click=move |_| {
                                                if creating_wt.get_untracked() {
                                                    return;
                                                }
                                                let Some(pid) = ctx.project_id.get_untracked() else {
                                                    return;
                                                };
                                                let branch = draft_branch_arg();
                                                let ep_opt = ep_opt.clone();
                                                let harness = harness.clone();
                                                let label = label.clone();
                                                consent_ctx.request_unlock(
                                                    locked.clone(),
                                                    Some(Callback::new(move |()| {
                                                        conflict.set(None);
                                                        submit_create.run((
                                                            branch.clone(),
                                                            None,
                                                            false,
                                                            PendingWorktreeLaunch::LaunchVm {
                                                                project_id: pid.clone(),
                                                                entrypoint: ep_opt.clone(),
                                                                harness: harness.clone(),
                                                                label: label.clone(),
                                                            },
                                                        ));
                                                    })),
                                                );
                                            }
                                        >
                                            <span
                                                class="w-6 h-6 rounded-[6px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                                                aria-hidden="true"
                                            >
                                                <IconLock class="!w-3 !h-3" />
                                            </span>
                                            <span class="flex-1 min-w-0 flex flex-col">
                                                <span class="inline-flex items-center gap-1.5 min-w-0">
                                                    <span class="text-[13px] font-medium text-text truncate">{ep.label}</span>
                                                    <NonFreeChip />
                                                </span>
                                                {vendor.map(|name| view! {
                                                    <span class="text-[11px] text-text-muted truncate">{name}</span>
                                                })}
                                            </span>
                                            <span class="flex-none inline-flex items-center gap-0.5 text-[12px] font-medium text-warn whitespace-nowrap">
                                                <span>"Unlock"</span>
                                                <IconChevronRight class="!w-3 !h-3" />
                                            </span>
                                        </button>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <button
                                            type="button"
                                            class="w-full min-h-[38px] max-md:min-h-11 px-2.5 rounded-[9px] flex items-center gap-2.5 text-left hover:enabled:bg-hover transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                            disabled=move || creating_wt.get()
                                            on:click=move |_| {
                                                if creating_wt.get_untracked() {
                                                    return;
                                                }
                                                let Some(pid) = ctx.project_id.get_untracked() else {
                                                    return;
                                                };
                                                let branch = draft_branch_arg();
                                                conflict.set(None);
                                                submit_create.run((
                                                    branch,
                                                    None,
                                                    false,
                                                    PendingWorktreeLaunch::LaunchVm {
                                                        project_id: pid,
                                                        entrypoint: ep_opt.clone(),
                                                        harness: harness.clone(),
                                                        label: label.clone(),
                                                    },
                                                ));
                                            }
                                        >
                                            <span class="flex-1 min-w-0 inline-flex items-center gap-1.5">
                                                <span class="text-[13.5px] font-medium text-text-strong truncate">
                                                    {ep.label}
                                                </span>
                                                {is_nonfree.then(|| view! { <NonFreeChip /> })}
                                            </span>
                                            <span class="flex-none font-mono text-[11.5px] text-text-muted whitespace-nowrap">
                                                {ep.flag}
                                            </span>
                                        </button>
                                    }
                                    .into_any()
                                }
                            })
                            .collect_view()
                            .into_any(),
                        None if ctx.vm_loading.get() => view! {
                            <p class="py-1.5 px-2.5 text-xs text-text-faint">"Checking server VMs…"</p>
                        }
                        .into_any(),
                        None => view! {
                            <p class="py-1.5 px-2.5 text-xs text-text-faint">"No VM information available."</p>
                        }
                        .into_any(),
                        }
                    } else {
                        ().into_any()
                    };
                    view! {
                        <>
                            {vm_section}
                            {allow_local.then(|| view! {
                                <button
                                    type="button"
                                    class="w-full min-h-[38px] max-md:min-h-11 px-2.5 rounded-[9px] flex items-center gap-2.5 text-left hover:enabled:bg-hover transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                    disabled=move || creating_wt.get()
                                    on:click=move |_| {
                                        if creating_wt.get_untracked() {
                                            return;
                                        }
                                        let Some(pid) = ctx.project_id.get_untracked() else {
                                            return;
                                        };
                                        let branch = draft_branch_arg();
                                        conflict.set(None);
                                        submit_create.run((
                                            branch,
                                            None,
                                            false,
                                            PendingWorktreeLaunch::LocalShell {
                                                project_id: pid,
                                                label: shell_label.clone(),
                                            },
                                        ));
                                    }
                                >
                                    <span class="flex-1 min-w-0 text-[13.5px] font-medium text-text-strong truncate">
                                        "Local shell"
                                    </span>
                                    <span class="flex-none font-mono text-[11.5px] text-text-muted whitespace-nowrap">
                                        {shell_flag}
                                    </span>
                                </button>
                            })}
                        </>
                    }
                }}
            </div>
        </div>
    }
}

#[component]
fn ExistingWorktreesPane(
    ctx: WorktreeLauncherCtx,
    selected_target: RwSignal<Option<LauncherTarget>>,
    delete_prompt: RwSignal<Option<WorktreeDeletePromptState>>,
    deleting_wt_id: RwSignal<Option<String>>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let delete_busy_action = RwSignal::new(Option::<DeleteBusyAction>::None);
    let delete_worktree = Callback::new(move |action: WorktreeDeleteConfirmAction| {
        if deleting_wt_id.get_untracked().is_some() {
            return;
        }
        let Some(project_id) = ctx.project_id.get_untracked() else {
            return;
        };
        let wt_id = action.worktree_id.clone();
        let branch_label = action.branch_label.clone();
        let busy_kind = match (action.delete_files, action.force) {
            (false, _) => DeleteBusyAction::Keep,
            (true, false) => DeleteBusyAction::Delete,
            (true, true) => DeleteBusyAction::ForceDelete,
        };
        deleting_wt_id.set(Some(wt_id.clone()));
        delete_busy_action.set(Some(busy_kind));
        spawn_local(async move {
            let result = api::delete_project_worktree(
                &project_id,
                &wt_id,
                action.delete_files,
                action.force,
            )
            .await;
            let ui_alive = !deleting_wt_id.is_disposed();
            if ui_alive {
                deleting_wt_id.set(None);
                delete_busy_action.set(None);
            }
            match result {
                Ok(()) => {
                    if ui_alive {
                        delete_prompt.set(None);
                    }
                    ctx.on_worktrees_changed.run(());
                    let message = if action.delete_files {
                        format!("Deleted worktree {branch_label} and its files")
                    } else {
                        format!("Removed worktree {branch_label}. Files kept on disk.")
                    };
                    ctx.show_toast.run((message, false));
                }
                Err(err) => {
                    let is_dirty_conflict = action.delete_files
                        && !action.force
                        && (err.is_server_code(409, "worktree_dirty")
                            || err.is_server_code(409, "worktree_missing_on_disk"));
                    if is_dirty_conflict && ui_alive {
                        delete_prompt.update(|slot| {
                            if let Some(current) = slot.as_mut() {
                                current.dirty_conflict = Some(err.to_string());
                            }
                        });
                    } else {
                        if ui_alive {
                            delete_prompt.set(None);
                        }
                        ctx.show_toast.run((err.to_string(), true));
                    }
                }
            }
        });
    });

    let busy_action_memo = Memo::new(move |_| delete_busy_action.get());

    let worktree_ids = Memo::new(move |_| {
        ctx.worktrees
            .with(|list| list.iter().map(|wt| wt.id.clone()).collect::<Vec<String>>())
    });

    let has_selected = Memo::new(move |_| {
        selected_target.with(|selected| {
            selected
                .as_ref()
                .is_some_and(|target| ctx.with_targets(|targets| targets.contains(target)))
        })
    });
    let empty_note = move || {
        ctx.with_targets(|targets| {
            if !targets.worktrees.is_empty() || targets.has_error {
                None
            } else if targets.loading {
                Some("Loading worktrees…")
            } else if targets.is_local_project {
                None
            } else {
                Some("No persisted worktrees yet")
            }
        })
    };

    view! {
        <div class="flex flex-col gap-1.5 min-h-0">
            <div class="flex flex-col gap-0.5 max-h-[212px] overflow-y-auto overscroll-contain [scrollbar-width:thin]">
                <Show when=move || ctx.is_local_project.get()>
                    <LocalCheckoutRow
                        selected_target=selected_target
                        delete_prompt=delete_prompt
                    />
                </Show>

                <Show when=move || ctx.worktrees_error.with(Option::is_some)>
                    <div
                        class="flex items-center justify-between gap-2 px-2.5 py-2 rounded-lg bg-danger-bg text-danger-text text-xs"
                        role="alert"
                    >
                        <span class="min-w-0 truncate">
                            {move || ctx.worktrees_error.get().unwrap_or_default()}
                        </span>
                        <button
                            type="button"
                            class=format!("{BTN} !min-h-7 !px-2 !text-xs flex-none")
                            disabled=move || ctx.worktrees_loading.get()
                            on:click=move |_| ctx.on_worktrees_changed.run(())
                        >
                            {move || if ctx.worktrees_loading.get() { "Retrying…" } else { "Retry" }}
                        </button>
                    </div>
                </Show>

                {move || empty_note().map(|note| view! {
                    <p class="px-2 py-3 text-[12.5px] text-text-faint">{note}</p>
                })}

                <For
                    each=move || worktree_ids.get()
                    key=|wt_id| wt_id.clone()
                    let:wt_id
                >
                    <ExistingWorktreeRow
                        ctx=ctx
                        wt_id=wt_id
                        now_secs=now_secs
                        selected_target=selected_target
                        delete_prompt=delete_prompt
                    />
                </For>
            </div>

            <WorktreeDeletePrompt
                state=delete_prompt
                busy_action=busy_action_memo
                on_confirm=delete_worktree
            />

            <Show when=move || has_selected.get()>
                <div class="h-px mx-1.5 bg-border flex-none"></div>
                <ExistingWorktreeLaunchActions
                    ctx=ctx
                    selected_target=selected_target
                    deleting_wt_id=deleting_wt_id
                />
            </Show>
        </div>
    }
}

#[component]
fn LocalCheckoutRow(
    selected_target: RwSignal<Option<LauncherTarget>>,
    delete_prompt: RwSignal<Option<WorktreeDeletePromptState>>,
) -> impl IntoView {
    let is_selected = Memo::new(move |_| {
        selected_target.with(|selected| selected.as_ref() == Some(&LauncherTarget::LocalCheckout))
    });

    view! {
        <div class=move || launcher_row_class(is_selected.get())>
            <button
                type="button"
                class="flex-1 min-w-0 min-h-11 px-2 py-[5px] rounded-[7px] flex items-center gap-1.5 text-left cursor-pointer"
                aria-pressed=move || if is_selected.get() { "true" } else { "false" }
                on:click=move |_| {
                    delete_prompt.set(None);
                    selected_target.set(Some(LauncherTarget::LocalCheckout));
                }
            >
                <IconGitBranch class="!w-3 !h-3 flex-none text-text-faint" />
                <span class="font-mono text-[12.5px] font-medium text-text-strong truncate">
                    {LOCAL_CHECKOUT_LABEL}
                </span>
                <span class=PRIMARY_BADGE>"Primary"</span>
            </button>
        </div>
    }
}

#[component]
fn ExistingWorktreeRow(
    ctx: WorktreeLauncherCtx,
    wt_id: String,
    now_secs: ReadSignal<u64>,
    selected_target: RwSignal<Option<LauncherTarget>>,
    delete_prompt: RwSignal<Option<WorktreeDeletePromptState>>,
) -> impl IntoView {
    let wt_id_lookup = wt_id.clone();
    let wt_id_select = wt_id.clone();
    let wt_id_selected = wt_id.clone();
    let wt_id_request = wt_id;

    let worktree = Memo::new(move |_| {
        ctx.worktrees
            .with(|list| list.iter().find(|wt| wt.id == wt_id_lookup).cloned())
    });
    let branch_label = Memo::new(move |_| {
        worktree.with(|wt| {
            wt.as_ref().map_or_else(String::new, |record| {
                worktree_branch_label(record).to_owned()
            })
        })
    });
    let wt_path = Memo::new(move |_| {
        worktree.with(|wt| {
            wt.as_ref()
                .map_or_else(String::new, |record| record.path.clone())
        })
    });
    let is_dirty = Memo::new(move |_| worktree.with(|wt| wt.as_ref().is_some_and(|r| r.dirty)));
    let is_primary =
        Memo::new(move |_| worktree.with(|wt| wt.as_ref().is_some_and(|r| r.is_primary)));
    let updated_at =
        Memo::new(move |_| worktree.with(|wt| wt.as_ref().map_or(0, |r| r.updated_at)));
    let relative_age = Memo::new(move |_| format_relative_age(updated_at.get(), now_secs.get()));
    let is_open = Memo::new(move |_| {
        worktree.with(|wt| {
            let Some(record) = wt.as_ref() else {
                return false;
            };
            ctx.tabs.with(|tabs| {
                ctx.detached_vms.with(|detached| {
                    ctx.vm_catalog.with(|catalog| {
                        let running_vms = catalog
                            .as_ref()
                            .map_or(&[][..], |info| info.running.as_slice());
                        worktree_has_live_session(record, tabs, detached, running_vms)
                    })
                })
            })
        })
    });
    let can_write_worktrees =
        can_project_memo(ctx.project_id, AccessCtx::can_project_worktrees_write);
    let can_delete = Memo::new(move |_| {
        if !can_write_worktrees.get() {
            return false;
        }
        let open = is_open.get();
        worktree.with(|wt| {
            wt.as_ref()
                .is_some_and(|record| can_delete_worktree(record, open))
        })
    });
    let is_selected = Memo::new(move |_| {
        selected_target.with(|selected| {
            selected
                .as_ref()
                .is_some_and(|target| target.is_worktree(&wt_id_selected))
        })
    });

    view! {
        <div class=move || launcher_row_class(is_selected.get())>
            <button
                type="button"
                class="flex-1 min-w-0 min-h-11 px-2 py-[5px] rounded-[7px] flex flex-col justify-center gap-0.5 text-left cursor-pointer"
                aria-pressed=move || if is_selected.get() { "true" } else { "false" }
                on:click=move |_| {
                    delete_prompt.set(None);
                    selected_target.set(Some(LauncherTarget::Worktree(wt_id_select.clone())));
                }
            >
                <span class="flex items-center gap-1.5 min-w-0">
                    <IconGitBranch class="!w-3 !h-3 flex-none text-text-faint" />
                    <span class="font-mono text-[12.5px] font-medium text-text-strong truncate">
                        {move || branch_label.get()}
                    </span>
                    <Show when=move || is_primary.get()>
                        <span class=PRIMARY_BADGE>
                            "Primary"
                        </span>
                    </Show>
                </span>
                <span class="flex items-center gap-1.5 text-[11.5px] text-text-muted min-w-0">
                    <Show
                        when=move || is_dirty.get()
                        fallback=|| view! { <span class="text-text-faint">"Clean"</span> }
                    >
                        <span class="inline-flex items-center gap-1 text-warn font-medium">
                            <span class="w-1.5 h-1.5 rounded-full bg-warn flex-none" aria-hidden="true"></span>
                            <span>"dirty"</span>
                        </span>
                    </Show>
                    <span aria-hidden="true">"·"</span>
                    <span class="tabular-nums whitespace-nowrap">{move || relative_age.get()}</span>
                </span>
            </button>

            <Show
                when=move || is_open.get()
                fallback=move || {
                    let req_id = wt_id_request.clone();
                    view! {
                        <Show when=move || can_delete.get()>
                            {
                                let req_id = req_id.clone();
                                view! {
                                    <button
                                        type="button"
                                        class="w-8 h-8 max-md:w-11 max-md:h-11 mr-0.5 flex-none rounded-[7px] grid place-items-center text-text-faint hover:bg-danger-bg hover:text-danger-text transition-colors cursor-pointer"
                                        aria-label=move || format!("Remove {}", branch_label.get())
                                        title="Remove worktree"
                                        on:click=move |_| {
                                            delete_prompt.set(Some(WorktreeDeletePromptState {
                                                target: WorktreeDeleteTarget {
                                                    worktree_id: req_id.clone(),
                                                    branch_label: branch_label.get_untracked(),
                                                    path: wt_path.get_untracked(),
                                                    is_dirty: is_dirty.get_untracked(),
                                                },
                                                delete_files: false,
                                                dirty_conflict: None,
                                            }));
                                        }
                                    >
                                        <IconTrash class="!w-3.5 !h-3.5" />
                                    </button>
                                }
                            }
                        </Show>
                    }
                }
            >
                <span class="flex-none px-1.5 py-0.5 mr-1 rounded-[5px] bg-live-bg text-live text-[11px] font-semibold">
                    "Open"
                </span>
            </Show>
        </div>
    }
}

#[component]
fn ExistingWorktreeLaunchActions(
    ctx: WorktreeLauncherCtx,
    selected_target: RwSignal<Option<LauncherTarget>>,
    deleting_wt_id: RwSignal<Option<String>>,
) -> impl IntoView {
    let target_label = Memo::new(move |_| {
        selected_target.with(|selected| {
            selected
                .as_ref()
                .and_then(|target| ctx.with_targets(|targets| targets.target_label(target)))
        })
    });
    let is_deleting_selected = Memo::new(move |_| {
        deleting_wt_id.with(|deleting| {
            deleting.as_deref().is_some_and(|id| {
                selected_target.with(|selected| {
                    selected
                        .as_ref()
                        .is_some_and(|target| target.is_worktree(id))
                })
            })
        })
    });
    let can_vm_use = can_project_memo(ctx.project_id, AccessCtx::can_project_vm_use);
    let can_local_shell = can_project_memo(ctx.project_id, AccessCtx::can_project_shell_local);
    let consent = use_context::<HarnessConsentCtx>();

    view! {
        <div class="flex flex-col gap-1.5 p-0.5">
            <div class="flex items-center gap-1.5 px-1 text-[11.5px] text-text-muted min-w-0">
                <span class="flex-none">"Launch in"</span>
                <span class="font-mono font-medium text-text-strong truncate">
                    {move || target_label.get().unwrap_or_default()}
                </span>
            </div>
            {move || {
                if !can_vm_use.get() {
                    None
                } else if ctx.vm_loading.get() && ctx.vm_catalog.with(Option::is_none) {
                    Some(view! {
                        <p class="px-1 text-xs text-text-faint">"Checking server VMs…"</p>
                    })
                } else if ctx.vm_catalog.with(Option::is_none) {
                    Some(view! {
                        <p class="px-1 text-xs text-text-faint">"No VM information available."</p>
                    })
                } else {
                    None
                }
            }}
            <div class="grid grid-cols-3 gap-1">
                {move || {
                    let allow_vm = can_vm_use.get();
                    let allow_local = can_local_shell.get();
                    let catalog = ctx.vm_catalog.get();
                    let shell_label = host_shell_label(catalog.as_ref());
                    let entrypoints = if allow_vm {
                        catalog.map_or_else(Vec::new, |info| info.entrypoints)
                    } else {
                        Vec::new()
                    };
                    view! {
                        <>
                            {entrypoints
                                .into_iter()
                                .map(|ep| {
                                    let harness = ep.harness.clone();
                                    let is_nonfree = harness
                                        .as_ref()
                                        .is_some_and(|id| consent.is_some_and(|c| c.is_nonfree(id)));
                                    let locked_harness = harness.as_ref().and_then(|id| {
                                        consent
                                            .filter(|c| c.is_harness_locked(id))
                                            .map(|_| id.clone())
                                    });
                                    let button_text = ep.id.clone();
                                    let launch_label = ep.label.clone();
                                    let ep_opt = is_non_shell_entrypoint(&ep.id).then_some(ep.id);
                                    if let (Some(consent_ctx), Some(locked)) =
                                        (consent, locked_harness)
                                    {
                                        let title = format!("Allow {}", consent_ctx.display_name(&locked));
                                        view! {
                                            <button
                                                type="button"
                                                class="min-w-0 overflow-hidden min-h-[34px] max-md:min-h-11 px-1.5 rounded-lg bg-well hover:enabled:bg-hover shadow-[inset_0_0_0_1px_var(--border)] hover:enabled:shadow-[inset_0_0_0_1px_var(--warn-ring)] font-mono text-xs font-medium text-text-muted hover:enabled:text-text-strong inline-flex items-center justify-center gap-1 transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                                title=title
                                                disabled=move || is_deleting_selected.get()
                                                on:click=move |_| {
                                                    let Some(pid) = ctx.project_id.get_untracked() else {
                                                        return;
                                                    };
                                                    let Some(target) = selected_target.get_untracked() else {
                                                        return;
                                                    };
                                                    let worktree_id = target.into_worktree_id();
                                                    let ep_opt = ep_opt.clone();
                                                    let harness = harness.clone();
                                                    let launch_label = launch_label.clone();
                                                    consent_ctx.request_unlock(
                                                        locked.clone(),
                                                        Some(Callback::new(move |()| {
                                                            ctx.open_tab.run(OpenTabAction::Launch {
                                                                project_id: pid.clone(),
                                                                entrypoint: ep_opt.clone(),
                                                                harness: harness.clone(),
                                                                label: launch_label.clone(),
                                                                worktree_id: worktree_id.clone(),
                                                                branch: None,
                                                                create_worktree: false,
                                                            });
                                                        })),
                                                    );
                                                }
                                            >
                                                <IconLock class="!w-3 !h-3 text-warn flex-none" />
                                                <span class="truncate min-w-0">{button_text}</span>
                                            </button>
                                        }
                                        .into_any()
                                    } else {
                                        let title = if is_nonfree {
                                            format!("{} (Non-free)", ep.label)
                                        } else {
                                            ep.label
                                        };
                                        view! {
                                            <button
                                                type="button"
                                                class="min-w-0 overflow-hidden min-h-[34px] max-md:min-h-11 px-1.5 rounded-lg bg-surface-hi hover:enabled:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] font-mono text-xs font-medium text-text-strong grid place-items-center transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                                title=title
                                                disabled=move || is_deleting_selected.get()
                                                on:click=move |_| {
                                                    let Some(pid) = ctx.project_id.get_untracked() else {
                                                        return;
                                                    };
                                                    let Some(target) = selected_target.get_untracked() else {
                                                        return;
                                                    };
                                                    ctx.open_tab.run(OpenTabAction::Launch {
                                                        project_id: pid,
                                                        entrypoint: ep_opt.clone(),
                                                        harness: harness.clone(),
                                                        label: launch_label.clone(),
                                                        worktree_id: target.into_worktree_id(),
                                                        branch: None,
                                                        create_worktree: false,
                                                    });
                                                }
                                            >
                                                <span class="truncate max-w-full min-w-0">{button_text}</span>
                                            </button>
                                        }
                                        .into_any()
                                    }
                                })
                                .collect_view()}
                            {allow_local.then(|| view! {
                                <button
                                    type="button"
                                    class="min-w-0 overflow-hidden min-h-[34px] max-md:min-h-11 px-1.5 rounded-lg bg-surface-hi hover:enabled:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] font-mono text-xs font-medium text-text-strong grid place-items-center transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default"
                                    title=format!("Local shell ({shell_label})")
                                    disabled=move || is_deleting_selected.get()
                                    on:click=move |_| {
                                        let Some(pid) = ctx.project_id.get_untracked() else {
                                            return;
                                        };
                                        let Some(target) = selected_target.get_untracked() else {
                                            return;
                                        };
                                        ctx.open_tab.run(OpenTabAction::Local {
                                            project_id: pid,
                                            label: shell_label.clone(),
                                            worktree_id: target.into_worktree_id(),
                                            branch: None,
                                            create_worktree: false,
                                        });
                                    }
                                >
                                    <span class="truncate max-w-full min-w-0">"host"</span>
                                </button>
                            })}
                        </>
                    }
                }}
            </div>
        </div>
    }
}

fn worktree_has_live_session(
    worktree: &ProjectWorktreeRecord,
    tabs: &[TabSummary],
    detached_vms: &[RunningVmSummary],
    running_vms: &[RunningVmSummary],
) -> bool {
    let list = std::slice::from_ref(worktree);
    let has_tab = tabs.iter().any(|tab| {
        !matches!(tab.state, TabStateWire::Exited { .. })
            && find_tab_worktree(tab, running_vms, list).is_some()
    });
    if has_tab {
        return true;
    }
    detached_vms.iter().chain(running_vms.iter()).any(|vm| {
        vm.project_path
            .as_deref()
            .is_some_and(|dir| find_worktree_for_path(list, dir).is_some())
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ProjectWorktreeRecord;

    use super::{
        LauncherTab, LauncherTabState, LauncherTarget, LauncherTargets, can_delete_worktree,
        existing_tab_label, initial_launcher_tab, launcher_summary_label, reconcile_launcher_tab,
        reconcile_launcher_target,
    };

    const fn managed_targets(worktrees: &[ProjectWorktreeRecord]) -> LauncherTargets<'_> {
        LauncherTargets {
            is_local_project: false,
            worktrees,
            loading: false,
            has_error: false,
        }
    }

    const fn local_targets(worktrees: &[ProjectWorktreeRecord]) -> LauncherTargets<'_> {
        LauncherTargets {
            is_local_project: true,
            ..managed_targets(worktrees)
        }
    }

    fn sample_worktree(id: &str, is_primary: bool) -> ProjectWorktreeRecord {
        ProjectWorktreeRecord {
            id: id.to_owned(),
            project_id: String::from("proj-1"),
            name: String::from("main"),
            branch: Some(String::from("main")),
            current_branch: Some(String::from("main")),
            dirty: false,
            exists: true,
            path: format!("/tmp/wt/{id}"),
            is_primary,
            task_id: None,
            moved_aside_path: None,
            created_at: 100,
            updated_at: 100,
        }
    }

    #[test]
    fn launcher_tab_transitions_handle_load_empty_list_and_project_switch() {
        let primary = sample_worktree("wt-primary", true);
        assert_eq!(
            initial_launcher_tab(managed_targets(&[])),
            LauncherTab::NewWorktree
        );
        assert_eq!(
            initial_launcher_tab(managed_targets(&[primary.clone()])),
            LauncherTab::Existing
        );

        let initial_new = LauncherTabState {
            tab: LauncherTab::NewWorktree,
            user_picked_tab: false,
        };
        assert_eq!(
            reconcile_launcher_tab(initial_new, false, managed_targets(&[primary.clone()])),
            LauncherTabState {
                tab: LauncherTab::Existing,
                user_picked_tab: false,
            }
        );

        let user_new = LauncherTabState {
            tab: LauncherTab::NewWorktree,
            user_picked_tab: true,
        };
        assert_eq!(
            reconcile_launcher_tab(user_new, false, managed_targets(&[primary.clone()])),
            user_new
        );

        let existing_picked = LauncherTabState {
            tab: LauncherTab::Existing,
            user_picked_tab: true,
        };
        assert_eq!(
            reconcile_launcher_tab(existing_picked, false, managed_targets(&[])),
            LauncherTabState {
                tab: LauncherTab::NewWorktree,
                user_picked_tab: false,
            }
        );
        assert_eq!(
            reconcile_launcher_tab(
                existing_picked,
                false,
                LauncherTargets {
                    loading: true,
                    ..managed_targets(&[])
                }
            ),
            existing_picked
        );
        assert_eq!(
            reconcile_launcher_tab(
                existing_picked,
                false,
                LauncherTargets {
                    has_error: true,
                    ..managed_targets(&[])
                }
            ),
            existing_picked
        );

        assert_eq!(
            reconcile_launcher_tab(user_new, true, managed_targets(&[primary])),
            LauncherTabState {
                tab: LauncherTab::Existing,
                user_picked_tab: false,
            }
        );
        assert_eq!(
            reconcile_launcher_tab(existing_picked, true, managed_targets(&[])),
            LauncherTabState {
                tab: LauncherTab::NewWorktree,
                user_picked_tab: false,
            }
        );
    }

    #[test]
    fn primary_and_open_worktrees_hide_delete_action() {
        let primary = sample_worktree("wt-primary", true);
        let secondary = sample_worktree("wt-feat", false);
        assert!(!can_delete_worktree(&primary, false));
        assert!(!can_delete_worktree(&primary, true));
        assert!(can_delete_worktree(&secondary, false));
        assert!(!can_delete_worktree(&secondary, true));
    }

    #[test]
    fn local_project_without_worktrees_offers_only_the_local_checkout() {
        let targets = local_targets(&[]);
        assert_eq!(targets.count(), 1);
        assert_eq!(existing_tab_label(targets), "Existing (1)");
        assert_eq!(launcher_summary_label(targets), "Local checkout");
        assert_eq!(initial_launcher_tab(targets), LauncherTab::Existing);
        for user_picked_tab in [false, true] {
            let existing = LauncherTabState {
                tab: LauncherTab::Existing,
                user_picked_tab,
            };
            assert_eq!(reconcile_launcher_tab(existing, false, targets), existing);
        }
        assert_eq!(
            reconcile_launcher_target(None, false, targets),
            Some(LauncherTarget::LocalCheckout)
        );
    }

    #[test]
    fn local_project_with_worktrees_counts_and_defaults_to_the_local_checkout() {
        let list = [
            sample_worktree("wt-a", false),
            sample_worktree("wt-b", false),
        ];
        let targets = local_targets(&list);
        assert_eq!(existing_tab_label(targets), "Existing (3)");
        assert_eq!(
            launcher_summary_label(targets),
            "Local checkout · 2 worktrees"
        );
        assert_eq!(
            launcher_summary_label(local_targets(&list[..1])),
            "Local checkout · 1 worktree"
        );
        assert_eq!(initial_launcher_tab(targets), LauncherTab::Existing);
        assert_eq!(
            reconcile_launcher_target(None, false, targets),
            Some(LauncherTarget::LocalCheckout)
        );
        let picked = Some(LauncherTarget::Worktree(String::from("wt-b")));
        assert_eq!(
            reconcile_launcher_target(picked.clone(), false, targets),
            picked
        );
        assert_eq!(
            reconcile_launcher_target(picked, false, local_targets(&list[..1])),
            Some(LauncherTarget::LocalCheckout)
        );
    }

    #[test]
    fn local_project_never_reports_missing_worktrees_while_loading_or_failed() {
        for (loading, has_error) in [(true, false), (false, true)] {
            let targets = LauncherTargets {
                loading,
                has_error,
                ..local_targets(&[])
            };
            assert_eq!(launcher_summary_label(targets), "Local checkout");
            assert_eq!(existing_tab_label(targets), "Existing");
            assert_eq!(initial_launcher_tab(targets), LauncherTab::Existing);
        }
    }

    #[test]
    fn switching_projects_drops_targets_of_the_previous_project() {
        let list = [sample_worktree("wt-a", false)];
        assert_eq!(
            reconcile_launcher_target(
                Some(LauncherTarget::LocalCheckout),
                true,
                managed_targets(&list)
            ),
            Some(LauncherTarget::Worktree(String::from("wt-a")))
        );
        assert_eq!(
            reconcile_launcher_target(
                Some(LauncherTarget::LocalCheckout),
                true,
                managed_targets(&[])
            ),
            None
        );
        let loading_local = LauncherTargets {
            loading: true,
            ..local_targets(&[])
        };
        assert_eq!(
            reconcile_launcher_target(
                Some(LauncherTarget::Worktree(String::from("wt-a"))),
                true,
                loading_local
            ),
            Some(LauncherTarget::LocalCheckout)
        );
    }

    #[test]
    fn created_worktree_stays_selected_until_the_refreshed_list_arrives() {
        let created = Some(LauncherTarget::Worktree(String::from("wt-new")));
        for (loading, has_error) in [(true, false), (false, true)] {
            let unlisted = LauncherTargets {
                loading,
                has_error,
                ..local_targets(&[])
            };
            assert_eq!(
                reconcile_launcher_target(created.clone(), false, unlisted),
                created
            );
        }
        let refreshed = [sample_worktree("wt-new", false)];
        assert_eq!(
            reconcile_launcher_target(created.clone(), false, local_targets(&refreshed)),
            created
        );
    }

    #[test]
    fn launch_targets_only_name_a_worktree_when_one_is_selected() {
        let worktree = LauncherTarget::Worktree(String::from("wt-a"));
        assert_eq!(LauncherTarget::LocalCheckout.into_worktree_id(), None);
        assert_eq!(worktree.into_worktree_id(), Some(String::from("wt-a")));
    }
}
