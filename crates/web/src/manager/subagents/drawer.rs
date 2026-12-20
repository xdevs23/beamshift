// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::icons::IconAlertCircle;
use crate::manager::spine::SpineUiState;

use super::drawer_sections::{
    DrawerChildSubagents, DrawerFailureBanner, DrawerHeader, DrawerSubmittedResult,
    DrawerTaskPrompt, DrawerTranscriptSection,
};
use super::drawer_state::{
    DetailSignals, DrawerLoaderState, SubagentDrawerCtx, derive_drawer_view_state,
    setup_drawer_effects,
};

const DRAWER_TABBABLE_SELECTOR: &str = "a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), summary, [tabindex]";

struct DrawerKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for DrawerKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"subagent drawer keydown removal failed".into(), &err);
        }
    }
}

fn capture_active_html_element() -> Option<HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
}

fn focus_html_element(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"subagent drawer focus failed".into(), &err);
    }
}

fn collect_drawer_tabbable(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(DRAWER_TABBABLE_SELECTOR) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for idx in 0..nodes.length() {
        if let Some(node) = nodes.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
            && el.tab_index() >= 0
        {
            let rect = el.get_bounding_client_rect();
            if rect.width() > 0.0 || rect.height() > 0.0 {
                result.push(el);
            }
        }
    }
    result
}

fn trap_drawer_tab(dialog_ref: NodeRef<html::Aside>, backwards: bool) {
    let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
        return;
    };
    let container: &Element = dialog.as_ref();
    let tabbable = collect_drawer_tabbable(container);
    if tabbable.is_empty() {
        let html_el: &HtmlElement = dialog.as_ref();
        focus_html_element(html_el);
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current_idx = active.as_ref().and_then(|el| {
        tabbable
            .iter()
            .position(|candidate| candidate.is_same_node(Some(el.as_ref())))
    });
    let next_idx = match (current_idx, backwards) {
        (Some(idx), false) => (idx + 1) % tabbable.len(),
        (Some(idx), true) => (idx + tabbable.len() - 1) % tabbable.len(),
        (None, false) => 0,
        (None, true) => tabbable.len() - 1,
    };
    focus_html_element(&tabbable[next_idx]);
}

fn attach_drawer_keydown(
    inspected_id: RwSignal<Option<i64>>,
    dialog_ref: NodeRef<html::Aside>,
) -> Option<DrawerKeydownGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if inspected_id.try_get_untracked().flatten().is_none() {
            return;
        }
        let key = event.key();
        if key == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            inspected_id.set(None);
        } else if key == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_drawer_tab(dialog_ref, event.shift_key());
        }
    });
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(DrawerKeydownGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"subagent drawer keydown attach failed".into(), &err);
            None
        }
    }
}

fn setup_dialog_focus_and_keys(
    inspected_id: RwSignal<Option<i64>>,
    dialog_ref: NodeRef<html::Aside>,
    close_btn_ref: NodeRef<html::Button>,
) {
    let return_focus = StoredValue::new_local(Option::<HtmlElement>::None);
    let listener = StoredValue::new_local(Option::<DrawerKeydownGuard>::None);

    let sync_open = Effect::new(move |prev_open: Option<bool>| {
        let open = inspected_id.with(Option::is_some);
        if open && !prev_open.unwrap_or(false) {
            return_focus.set_value(capture_active_html_element());
            if listener.with_value(Option::is_none) {
                listener.set_value(attach_drawer_keydown(inspected_id, dialog_ref));
            }
            request_animation_frame(move || {
                if let Some(button) = close_btn_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = button.as_ref();
                    focus_html_element(html_el);
                } else if let Some(dialog) = dialog_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = dialog.as_ref();
                    focus_html_element(html_el);
                }
            });
        } else if !open && prev_open.unwrap_or(false) {
            listener.set_value(None);
            if let Some(previous) = return_focus.try_update_value(Option::take).flatten()
                && previous.is_connected()
            {
                focus_html_element(&previous);
            }
        }
        open
    });

    on_cleanup(move || {
        sync_open.stop();
        listener.set_value(None);
        drop(return_focus.try_update_value(Option::take));
    });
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

    setup_dialog_focus_and_keys(ctx.inspected_id, dialog_ref, close_btn_ref);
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
        <Show when=move || ctx.inspected_id.get().is_some()>
            <div
                class="fixed inset-0 z-[95] bg-[color-mix(in_oklch,var(--canvas)_52%,transparent)] backdrop-blur-[2px]"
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
                    class="fixed top-3 bottom-3 right-3 max-sm:inset-x-2 max-sm:top-14 max-sm:bottom-2 max-sm:right-2 w-[min(600px,calc(100vw-24px))] max-sm:w-auto rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_68px_-18px_var(--shade)] flex flex-col overflow-hidden focus:outline-none motion-safe:animate-rise"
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
                        <Show when=move || error.with(Option::is_some)>
                            <div
                                class="px-3 py-2.5 rounded-[11px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] flex items-start gap-2"
                                role="alert"
                            >
                                <IconAlertCircle class="!w-4 !h-4 flex-none mt-0.5" />
                                <span class="min-w-0 [overflow-wrap:anywhere]">
                                    {move || error.get().unwrap_or_default()}
                                </span>
                            </div>
                        </Show>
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
