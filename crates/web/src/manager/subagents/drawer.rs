// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::IconAlertCircle;
use crate::manager::activity::setup_modal_drawer_focus_and_keys;
use crate::manager::spine::SpineUiState;
use crate::styles::GLASS_SHEET;

use super::drawer_sections::{
    DrawerChildSubagents, DrawerFailureBanner, DrawerHeader, DrawerSubmittedResult,
    DrawerTaskPrompt, DrawerTranscriptSection,
};
use super::drawer_state::{
    DetailSignals, DrawerLoaderState, SubagentDrawerCtx, derive_drawer_view_state,
    setup_drawer_effects,
};

#[component]
fn DrawerErrorBanner(error: ReadSignal<Option<String>>) -> impl IntoView {
    view! {
        <Show when=move || error.with(Option::is_some)>
            <div
                class="bs-rim-left px-3.5 py-2.5 text-[12.5px] leading-[1.5] text-danger-text flex items-start gap-2"
                data-tone="failed"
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
pub fn SubagentInspectDrawer(ctx: SubagentDrawerCtx) -> impl IntoView {
    let (loading, set_loading) = signal(false);
    let (error, set_error) = signal(Option::<String>::None);
    let loader_state = StoredValue::new(DrawerLoaderState::new());
    let spine_ui = SpineUiState::new();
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
    let on_close = Callback::new(move |()| ctx.inspected_id.set(None));
    setup_modal_drawer_focus_and_keys(is_open, on_close, dialog_ref, close_btn_ref);
    setup_drawer_effects(ctx, signals);

    let state = derive_drawer_view_state(ctx);
    let aria_label = move || {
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
                class="fixed inset-0 z-[95] bg-dock-scrim backdrop-blur-[3px]"
                on:click=move |event| {
                    event.stop_propagation();
                    ctx.inspected_id.set(None);
                }
            >
                <aside
                    node_ref=dialog_ref
                    tabindex="-1"
                    role="dialog"
                    aria-modal="true"
                    aria-label=aria_label
                    class=format!(
                        "{GLASS_SHEET} fixed top-3 bottom-3 right-3 max-sm:inset-x-2 max-sm:top-14 max-sm:bottom-2 max-sm:right-2 w-[min(600px,calc(100vw-24px))] max-sm:w-auto !rounded-[16px] flex flex-col overflow-hidden focus:outline-none motion-safe:animate-rise"
                    )
                    on:click=move |event| event.stop_propagation()
                >
                    <DrawerHeader
                        subagent=state.summary_subagent
                        inspected_id=ctx.inspected_id
                        stopping_ids=ctx.stopping_ids
                        close_btn_ref=close_btn_ref
                        on_stop=ctx.on_stop
                    />
                    <div class="flex-1 min-h-0 overflow-y-auto overflow-x-hidden overscroll-contain px-4 py-3.5 flex flex-col gap-3.5">
                        <DrawerErrorBanner error=error />
                        <DrawerSubmittedResult
                            detail=ctx.detail
                            project_id=ctx.project_id
                            project_root=ctx.project_root
                            worktree_id=ctx.worktree_id
                        />
                        <DrawerFailureBanner subagent=state.summary_subagent />
                        <DrawerTaskPrompt detail=ctx.detail />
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
                            background_work_label=state.empty_bg_label
                            project_id=ctx.project_id
                            project_root=ctx.project_root
                            worktree_id=ctx.worktree_id
                            conversation_id=state.empty_conv_id
                            spine_ui=spine_ui
                            callbacks=state.read_only_callbacks
                        />
                    </div>
                </aside>
            </div>
        </Show>
    }
}
