// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsValue;

use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::setup_modal_drawer_focus_and_keys;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::IconAlertCircle;
use crate::live_clock::use_live_clock;
use crate::manager::ScrollToLatestButton;
use crate::manager::spine::SpineUiState;
use crate::manager::thread_scroll::{
    ThreadViewport, observe_thread_resize, scroll_element_to_bottom,
};
use crate::manager::tool_view::ExpandKey;
use crate::styles::{GLASS_SHEET, RimTone};
use crate::url_state::{normalize_expanded_keys, sync_hash_set_with_url};

use super::code_review_model::{CodeReviewGroupSummary, sibling_review_group_for_subagent};
use super::drawer_sections::{
    DrawerChildSubagents, DrawerFailureBanner, DrawerHeader, DrawerSubmittedResult,
    DrawerTranscriptSection, subagent_failure_message,
};
use super::drawer_state::{
    DetailSignals, DrawerLoaderState, DrawerViewState, SubagentDrawerCtx, derive_drawer_view_state,
    setup_drawer_effects,
};
use super::invocation_section::DrawerInvocationSection;
use super::resolve_subagent_harness_name;
use super::review_switcher::{
    DrawerReviewLensSwitcher, DrawerReviewVerdictBar, REVIEW_LENS_PANEL_ID, tab_element_id,
};

fn is_mobile_fullscreen_viewport() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(max-width: 767px)").ok().flatten())
        .is_some_and(|query| query.matches())
}

#[component]
fn DrawerErrorBanner(error: ReadSignal<Option<String>>) -> impl IntoView {
    view! {
        <Show when=move || error.with(Option::is_some)>
            <div
                class="bs-rim-left px-3.5 py-2.5 text-[12.5px] leading-[1.5] text-danger-text flex items-start gap-2"
                data-tone=RimTone::Failed.as_data_tone()
                role="alert"
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <IconAlertCircle class="!w-4 !h-4 flex-none mt-0.5" />
                <span class="min-w-0 [overflow-wrap:anywhere]">
                    {move || error.get().unwrap_or_default()}
                </span>
            </div>
        </Show>
    }
}

#[component]
fn DrawerScrollableBody(
    ctx: SubagentDrawerCtx,
    state: DrawerViewState,
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    now_ms: ReadSignal<i64>,
    loading: ReadSignal<bool>,
    spine_ui: SpineUiState,
) -> impl IntoView {
    let scroll_ref = NodeRef::<html::Div>::new();
    let is_far_from_bottom = RwSignal::new(false);

    let scroll_to_bottom = move || {
        if let Some(el) = scroll_ref.try_get_untracked().flatten() {
            scroll_element_to_bottom(el.as_ref());
            is_far_from_bottom.set(false);
        }
    };

    let loaded_id = Memo::new(move |_| {
        let inspected = ctx.inspected_id.get()?;
        ctx.detail.with(|detail| {
            detail
                .as_ref()
                .is_some_and(|item| item.subagent.id == inspected)
                .then_some(inspected)
        })
    });
    let settle_on_open = Effect::new(move |_| {
        if loaded_id.get().is_some() {
            request_animation_frame(scroll_to_bottom);
        }
    });
    on_cleanup(move || {
        settle_on_open.stop();
    });

    let sync_jump_button = move || {
        if let Some(el) = scroll_ref.try_get_untracked().flatten() {
            let is_far = ThreadViewport::measure(el.as_ref()).needs_jump_button();
            if is_far_from_bottom.try_get_untracked() == Some(!is_far) {
                is_far_from_bottom.set(is_far);
            }
        }
    };
    observe_thread_resize(scroll_ref, sync_jump_button);

    let active_tab_id = move || {
        review_group
            .with(Option::is_some)
            .then(|| ctx.inspected_id.get().map(tab_element_id))
            .flatten()
    };

    view! {
        <div
            class="relative flex-1 min-h-0"
            id=move || review_group.with(Option::is_some).then_some(REVIEW_LENS_PANEL_ID)
            role=move || review_group.with(Option::is_some).then_some("tabpanel")
            aria-labelledby=active_tab_id
        >
            <div
                node_ref=scroll_ref
                class="absolute inset-0 flex flex-col overflow-y-auto overflow-x-hidden overscroll-contain [overflow-anchor:none]"
                on:scroll=move |_| sync_jump_button()
            >
                <div class="min-w-0 w-full min-h-full flex-none flex flex-col gap-3.5 px-4 max-md:px-3 py-3.5 max-md:pb-[calc(env(safe-area-inset-bottom,0px)+20px)]">
                    <DrawerReviewVerdictBar
                        subagent=state.summary_subagent
                        review_group=review_group
                        now_ms=now_ms
                    />
                    <DrawerInvocationSection
                        detail=ctx.detail
                        expanded=spine_ui.expanded
                        on_open_task=ctx.on_open_task
                    />
                    <DrawerChildSubagents
                        children=state.child_subagents
                        stopping_ids=ctx.stopping_ids
                        inspected_id=ctx.inspected_id
                        on_stop=ctx.on_stop
                    />
                    <DrawerTranscriptSection
                        role=ctx.role
                        loading=loading
                        detail=ctx.detail
                        blocks=state.blocks
                        streaming_tails=state.streaming_tails
                        active_working=state.active_working
                        run_status=state.empty_run_status
                        project_id=ctx.project_id
                        project_root=ctx.project_root
                        worktree_id=ctx.worktree_id
                        conversation_id=state.empty_conv_id
                        spine_ui=spine_ui
                        callbacks=state.read_only_callbacks
                    />
                    <DrawerSubmittedResult
                        detail=ctx.detail
                        project_id=ctx.project_id
                        project_root=ctx.project_root
                        worktree_id=ctx.worktree_id
                    />
                </div>
            </div>

            <ScrollToLatestButton
                visible=is_far_from_bottom.into()
                on_click=Callback::new(move |()| scroll_to_bottom())
            />
        </div>
    }
}

fn init_drawer_spine_ui(ctx: SubagentDrawerCtx) -> SpineUiState {
    let spine_ui = SpineUiState::new();
    let initial_expanded: HashSet<ExpandKey> = ctx.url_state.with_untracked(|state| {
        if state.overlays.subagent_id.is_some() {
            state
                .overlays
                .subagent_expanded_keys
                .iter()
                .cloned()
                .collect()
        } else {
            HashSet::new()
        }
    });
    if !initial_expanded.is_empty() {
        spine_ui.expanded.set(initial_expanded);
    }
    sync_hash_set_with_url(
        spine_ui.expanded,
        ctx.url_state,
        ctx.set_url_state,
        |state| state.overlays.subagent_expanded_keys.clone(),
        |state, next| {
            if state.overlays.subagent_id.is_some() {
                state.overlays.subagent_expanded_keys = next;
            } else {
                state.overlays.subagent_expanded_keys.clear();
            }
        },
        normalize_expanded_keys,
    );
    spine_ui
}

pub fn open_subagent_inspector(
    inspected_id: RwSignal<Option<i64>>,
    mobile_history_pushed: RwSignal<bool>,
    subagent_id: i64,
) {
    if is_mobile_fullscreen_viewport()
        && inspected_id.get_untracked().is_none()
        && !mobile_history_pushed.get_untracked()
        && let Some(window) = web_sys::window()
        && let Ok(history) = window.history()
        && history
            .push_state_with_url(&JsValue::NULL, "", None)
            .is_ok()
    {
        mobile_history_pushed.set(true);
    }
    inspected_id.set(Some(subagent_id));
}

fn setup_mobile_drawer_history(
    is_open: Memo<bool>,
    mobile_history_pushed: RwSignal<bool>,
    ctx: SubagentDrawerCtx,
) -> Callback<()> {
    let track_mobile_history = Effect::new(move |prev_open: Option<bool>| {
        let open = is_open.get();
        if !open && prev_open.unwrap_or(false) {
            mobile_history_pushed.set(false);
        }
        open
    });
    on_cleanup(move || track_mobile_history.stop());

    Callback::new(move |()| {
        if mobile_history_pushed.get_untracked() {
            mobile_history_pushed.set(false);
            let had_url_subagent = ctx
                .url_state
                .with_untracked(|state| state.overlays.subagent_id.is_some());
            if had_url_subagent
                && let Some(window) = web_sys::window()
                && let Ok(history) = window.history()
                && history.back().is_ok()
            {
                return;
            }
        }
        ctx.inspected_id.set(None);
    })
}

#[component]
pub fn SubagentInspectDrawer(
    ctx: SubagentDrawerCtx,
    mobile_history_pushed: RwSignal<bool>,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let (loading, set_loading) = signal(false);
    let (error, set_error) = signal(Option::<String>::None);
    let loader_state = StoredValue::new(DrawerLoaderState::new());
    let spine_ui = init_drawer_spine_ui(ctx);
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();
    let signals = DetailSignals {
        detail: ctx.detail,
        set_loading,
        set_error,
        loader_state,
        spine_ui,
    };

    let is_open = Memo::new(move |_| ctx.inspected_id.with(Option::is_some));
    let on_close = setup_mobile_drawer_history(is_open, mobile_history_pushed, ctx);
    setup_modal_drawer_focus_and_keys(is_open, on_close, dialog_ref, close_btn_ref);
    setup_drawer_effects(ctx, signals);

    let state = derive_drawer_view_state(ctx);
    let review_group = Memo::new(move |_| {
        let sid = ctx.inspected_id.get()?;
        ctx.subagents.with(|list| {
            sibling_review_group_for_subagent(list, sid, &|hid| {
                resolve_subagent_harness_name(consent, hid)
            })
        })
    });
    let live_clock_needed = Memo::new(move |_| is_open.get() && review_group.with(Option::is_some));
    let now_ms = use_live_clock(live_clock_needed);

    let aria_label = move || {
        if review_group.with(Option::is_some) {
            return String::from("Code Review inspector");
        }
        state.summary_subagent.with(|item| match item {
            Some(sub) => format!("Inspect subagent {} (#{})", sub.role, sub.id),
            None => ctx.inspected_id.get().map_or_else(
                || String::from("Inspect subagent"),
                |id| format!("Inspect subagent #{id}"),
            ),
        })
    };

    view! {
        <Show when=move || is_open.get()>
            <div
                class="fixed inset-0 z-[110] bg-dock-scrim backdrop-blur-[3px] flex items-center justify-center pt-[74px] pb-6 px-6 max-md:p-0"
                on:click=move |event| {
                    event.stop_propagation();
                    on_close.run(());
                }
            >
                <aside
                    node_ref=dialog_ref
                    tabindex="-1"
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria_label
                    class=format!(
                        "{GLASS_SHEET} w-full max-w-4xl h-full max-h-full !rounded-[16px] max-md:w-full max-md:max-w-none max-md:h-[100dvh] max-md:max-h-[100dvh] max-md:!rounded-none max-md:shadow-none flex flex-col overflow-hidden focus:outline-none motion-safe:animate-rise"
                    )
                    on:click=move |event| event.stop_propagation()
                >
                    <DrawerHeader
                        subagent=state.summary_subagent
                        review_group=review_group
                        inspected_id=ctx.inspected_id
                        stopping_ids=ctx.stopping_ids
                        close_btn_ref=close_btn_ref
                        on_close=on_close
                        on_stop=ctx.on_stop
                    />
                    <DrawerReviewLensSwitcher
                        review_group=review_group
                        inspected_id=ctx.inspected_id
                    />
                    <Show when=move || {
                        error.with(Option::is_some)
                            || state.summary_subagent.with(|item| {
                                item.as_ref()
                                    .and_then(subagent_failure_message)
                                    .is_some()
                            })
                    }>
                        <div class="flex-none px-4 max-md:px-3 pt-3 flex flex-col gap-2">
                            <DrawerErrorBanner error=error />
                            <DrawerFailureBanner subagent=state.summary_subagent />
                        </div>
                    </Show>
                    <DrawerScrollableBody
                        ctx=ctx
                        state=state
                        review_group=review_group
                        now_ms=now_ms
                        loading=loading
                        spine_ui=spine_ui
                    />
                </aside>
            </div>
        </Show>
    }
}
