// SPDX-License-Identifier: AGPL-3.0-only

mod state;

use beamshift_contracts::{GitPromptKind, GitPromptRespondActionWire};
use leptos::ev::SubmitEvent;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, KeyboardEvent};

use crate::board_draft_modal::focus_element;
use crate::drawer_shell::trap_tab_in_element;
use crate::icons::{IconClose, IconEye, IconEyeOff, IconKeyRound, IconShieldAlert};
use crate::styles::{BTN, BTN_PRIMARY, FIELD, ICON_BTN};

pub use state::{GitPromptCtx, setup_git_prompts_loader};
use state::{
    PromptFormState, can_submit_prompt, is_passphrase_prompt, operation_summary, prompt_heading,
    prompt_submit_label,
};

struct CaptureEscapeGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for CaptureEscapeGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"git prompt escape listener removal failed".into(), &err);
        }
    }
}

fn attach_dialog_keydown_listener(
    ctx: GitPromptCtx,
    dialog_ref: NodeRef<html::Form>,
) -> Option<CaptureEscapeGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if !ctx.prompts.with_untracked(|list| !list.is_empty()) {
            return;
        }
        let key = event.key();
        if key == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            ctx.cancel_active();
        } else if key == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            if let Some(form) = dialog_ref.try_get_untracked().flatten() {
                let container: &Element = form.as_ref();
                trap_tab_in_element(container, event.shift_key());
            }
        }
    });
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(CaptureEscapeGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"git prompt keydown listener attach failed".into(), &err);
            None
        }
    }
}

fn should_expand_host_key_message(
    host: Option<&str>,
    fingerprint: Option<&str>,
    raw_prompt: &str,
) -> bool {
    if host.is_none() || fingerprint.is_none() {
        return true;
    }
    let lower = raw_prompt.to_ascii_lowercase();
    lower.contains("different type")
        || lower.contains("warning")
        || lower.contains("offending")
        || lower.contains("already known")
}

#[component]
fn HostKeyDetails(
    host: Option<String>,
    key_type: Option<String>,
    fingerprint: Option<String>,
    raw_prompt: String,
) -> impl IntoView {
    let expand_message =
        should_expand_host_key_message(host.as_deref(), fingerprint.as_deref(), &raw_prompt);
    view! {
        <div class="flex flex-col gap-3">
            {(host.is_some() || key_type.is_some() || fingerprint.is_some()).then(|| view! {
                <div class="rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
                    {host.map(|value| view! {
                        <div class="px-3.5 py-2.5 grid grid-cols-[104px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline">
                            <span class="text-text-muted font-medium">"Host"</span>
                            <span class="font-mono text-text-strong select-all break-all">{value}</span>
                        </div>
                    })}
                    {key_type.map(|value| view! {
                        <div class="px-3.5 py-2.5 grid grid-cols-[104px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline bg-[color-mix(in_oklch,var(--surface)_45%,var(--well))]">
                            <span class="text-text-muted font-medium">"Key type"</span>
                            <span class="font-mono text-text-strong">{value}</span>
                        </div>
                    })}
                    {fingerprint.map(|value| view! {
                        <div class="px-3.5 py-2.5 grid grid-cols-[104px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline border-t border-divider">
                            <span class="text-text-muted font-medium">"Fingerprint"</span>
                            <span class="font-mono font-medium text-text-strong select-all break-all">{value}</span>
                        </div>
                    })}
                </div>
            })}
            <details
                class="rounded-[10px] bg-surface shadow-[inset_0_0_0_1px_var(--border)]"
                open=expand_message
            >
                <summary class="px-3 py-2 max-md:min-h-11 max-md:flex max-md:items-center pointer-coarse:min-h-11 pointer-coarse:flex pointer-coarse:items-center text-[12px] font-medium text-text-muted cursor-pointer select-none hover:text-text-strong">
                    "SSH message"
                </summary>
                <pre class="px-3 pb-2.5 pt-0.5 font-mono text-[11.5px] leading-[1.45] text-text-muted whitespace-pre-wrap break-words select-text">
                    {raw_prompt}
                </pre>
            </details>
        </div>
    }
}

#[component]
fn PromptInputSection(
    ctx: GitPromptCtx,
    prompt_text: String,
    is_secret: bool,
    input_ref: NodeRef<html::Input>,
) -> impl IntoView {
    let reveal = Memo::new(move |_| ctx.form.with(|state| state.reveal_secret));
    let input_type = move || {
        if !is_secret || reveal.get() {
            "text"
        } else {
            "password"
        }
    };
    let placeholder = if is_secret {
        if is_passphrase_prompt(&prompt_text) {
            "Enter passphrase"
        } else {
            "Enter credential"
        }
    } else {
        "Enter value"
    };

    view! {
        <div class="flex flex-col gap-2.5">
            <p class="text-[13px] text-text leading-[1.45] whitespace-pre-wrap break-words">
                {prompt_text}
            </p>
            <div class="relative flex items-center">
                <input
                    node_ref=input_ref
                    type=input_type
                    class=move || {
                        let pad_right = if is_secret {
                            "pr-11 max-md:pr-12 pointer-coarse:pr-12"
                        } else {
                            "pr-3"
                        };
                        format!(
                            "{FIELD} w-full min-h-10 max-md:min-h-11 max-md:text-[16px] rounded-[9px] pl-3 {pad_right}"
                        )
                    }
                    placeholder=placeholder
                    autocomplete=if is_secret { "off" } else { "username" }
                    spellcheck="false"
                    prop:value=move || ctx.form.with(|state| state.input.clone())
                    disabled=move || ctx.submitting.get().is_some()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        ctx.form.update(|state| {
                            state.input = value;
                            state.error = None;
                        });
                    }
                />
                {is_secret.then(|| view! {
                    <button
                        type="button"
                        class="absolute right-1 w-8 h-8 max-md:w-11 max-md:h-11 pointer-coarse:w-11 pointer-coarse:h-11 grid place-items-center rounded-[7px] text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label=move || {
                            if reveal.get() {
                                "Hide secret"
                            } else {
                                "Show secret"
                            }
                        }
                        aria-pressed=move || if reveal.get() { "true" } else { "false" }
                        on:click=move |_| ctx.form.update(PromptFormState::toggle_secret_visibility)
                    >
                        {move || if reveal.get() {
                            view! { <IconEyeOff /> }.into_any()
                        } else {
                            view! { <IconEye /> }.into_any()
                        }}
                    </button>
                })}
            </div>
        </div>
    }
}

#[component]
fn GitPromptHeader(
    ctx: GitPromptCtx,
    is_security_confirm: bool,
    heading: &'static str,
    summary: String,
    total: usize,
) -> impl IntoView {
    view! {
        <div class="px-[22px] max-md:px-4 pt-5 max-md:pt-[max(14px,env(safe-area-inset-top))] pb-3.5 flex items-start gap-3 max-md:items-center max-md:border-b max-md:border-divider">
            <button
                type="button"
                class="hidden max-md:grid w-11 h-11 -ml-1.5 place-items-center rounded-[10px] flex-none text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                aria-label="Cancel Git prompt"
                disabled=move || ctx.submitting.get().is_some()
                on:click=move |_| ctx.cancel_active()
            >
                <IconClose />
            </button>
            <div
                class=if is_security_confirm {
                    "w-9 h-9 rounded-[10px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                } else {
                    "w-9 h-9 rounded-[10px] bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] grid place-items-center flex-none"
                }
                aria-hidden="true"
            >
                {if is_security_confirm {
                    view! { <IconShieldAlert /> }.into_any()
                } else {
                    view! { <IconKeyRound /> }.into_any()
                }}
            </div>
            <div class="flex-1 min-w-0">
                <div class="flex items-center gap-2">
                    <h2
                        id="git-prompt-title"
                        class="font-display text-[17px] font-bold text-text-strong leading-[1.25] truncate"
                    >
                        {heading}
                    </h2>
                    {(total > 1).then(|| view! {
                        <span class="font-mono tabular-nums text-[11.5px] text-text-muted flex-none">
                            {format!("1 / {total}")}
                        </span>
                    })}
                </div>
                <p class="mt-0.5 text-[12.5px] text-text-muted truncate">{summary}</p>
            </div>
            <button
                type="button"
                class=format!("{ICON_BTN} max-md:hidden flex-none -mt-0.5 -mr-1.5")
                aria-label="Cancel Git prompt"
                disabled=move || ctx.submitting.get().is_some()
                on:click=move |_| ctx.cancel_active()
            >
                <IconClose />
            </button>
        </div>
    }
}

#[component]
fn GitPromptBody(
    ctx: GitPromptCtx,
    kind: GitPromptKind,
    prompt_text: String,
    input_ref: NodeRef<html::Input>,
) -> impl IntoView {
    view! {
        <div class="px-[22px] max-md:px-4 pb-[18px] max-md:pt-4 max-md:flex-1 max-md:overflow-y-auto flex flex-col gap-3">
            {match kind {
                GitPromptKind::HostKeyConfirm {
                    host,
                    key_type,
                    fingerprint,
                } => view! {
                    <HostKeyDetails
                        host=host
                        key_type=key_type
                        fingerprint=fingerprint
                        raw_prompt=prompt_text
                    />
                }.into_any(),
                GitPromptKind::Confirm => view! {
                    <pre class="p-3.5 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[12.5px] leading-[1.5] text-text-strong whitespace-pre-wrap break-words">
                        {prompt_text}
                    </pre>
                }.into_any(),
                GitPromptKind::Notice => view! {
                    <div class="p-3.5 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-2">
                        <p class="font-mono text-[12.5px] leading-[1.5] text-text-strong whitespace-pre-wrap break-words">
                            {prompt_text}
                        </p>
                        <span class="bs-shimmer-live text-[12px] font-medium">
                            "Waiting for confirmation…"
                        </span>
                    </div>
                }.into_any(),
                GitPromptKind::Secret | GitPromptKind::Unknown => view! {
                    <PromptInputSection
                        ctx=ctx
                        prompt_text=prompt_text
                        is_secret=true
                        input_ref=input_ref
                    />
                }.into_any(),
                GitPromptKind::Text => view! {
                    <PromptInputSection
                        ctx=ctx
                        prompt_text=prompt_text
                        is_secret=false
                        input_ref=input_ref
                    />
                }.into_any(),
            }}
            {move || ctx.form.with(|state| state.error.clone()).map(|err_msg| view! {
                <div
                    class="px-3 py-2 rounded-[9px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-[1.4]"
                    role="alert"
                >
                    {err_msg}
                </div>
            })}
        </div>
    }
}

#[component]
fn GitPromptFooter(
    ctx: GitPromptCtx,
    kind: GitPromptKind,
    submit_label: &'static str,
    cancel_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let show_submit = !matches!(kind, GitPromptKind::Notice);
    view! {
        <div class="px-[22px] max-md:px-4 pt-3.5 pb-[18px] max-md:pb-[max(18px,env(safe-area-inset-bottom))] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 max-md:flex-col-reverse max-md:items-stretch">
            <button
                node_ref=cancel_ref
                type="button"
                class=format!("{BTN} max-md:min-h-11 max-md:w-full")
                disabled=move || ctx.submitting.get().is_some()
                on:click=move |_| ctx.cancel_active()
            >
                {move || {
                    if ctx.submitting.get() == Some(GitPromptRespondActionWire::Cancel) {
                        "Cancelling…"
                    } else {
                        "Cancel"
                    }
                }}
            </button>
            {show_submit.then(|| view! {
                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} max-md:min-h-11 max-md:w-full font-semibold")
                    disabled=move || {
                        ctx.submitting.get().is_some()
                            || !ctx.form.with(|state| can_submit_prompt(&kind, &state.input))
                    }
                >
                    {move || {
                        if ctx.submitting.get() == Some(GitPromptRespondActionWire::Submit) {
                            "Continuing…"
                        } else {
                            submit_label
                        }
                    }}
                </button>
            })}
        </div>
    }
}

#[component]
pub fn GitPromptDialog(ctx: GitPromptCtx) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Form>::new();
    let input_ref = NodeRef::<html::Input>::new();
    let cancel_ref = NodeRef::<html::Button>::new();
    let escape_holder = StoredValue::new_local(attach_dialog_keydown_listener(ctx, dialog_ref));

    let focus_dialog = Effect::new(move |_| {
        let active_kind = ctx.prompts.with(|list| {
            list.first()
                .filter(|item| !item.id.is_empty())
                .map(|item| item.kind.clone())
        });
        let Some(active_kind) = active_kind else {
            return;
        };
        let wants_input = matches!(
            active_kind,
            GitPromptKind::Secret | GitPromptKind::Text | GitPromptKind::Unknown
        );
        request_animation_frame(move || {
            if wants_input && let Some(input) = input_ref.try_get_untracked().flatten() {
                focus_element(&input);
            } else if let Some(cancel_btn) = cancel_ref.try_get_untracked().flatten() {
                focus_element(&cancel_btn);
            }
        });
    });

    on_cleanup(move || {
        focus_dialog.stop();
        escape_holder.update_value(|slot| *slot = None);
    });

    let on_submit = move |event: SubmitEvent| {
        event.prevent_default();
        ctx.submit_active();
    };

    view! {
        <Show when=move || ctx.has_prompt()>
            {move || {
                let prompt = ctx.active_prompt()?;
                let total = ctx.prompt_count();
                let is_security_confirm = matches!(
                    prompt.kind,
                    GitPromptKind::HostKeyConfirm { .. } | GitPromptKind::Confirm
                );
                let heading = prompt_heading(&prompt.kind, &prompt.prompt);
                let submit_label = prompt_submit_label(&prompt.kind);
                let summary = operation_summary(prompt.operation, prompt.target.as_deref());
                let kind_for_submit = prompt.kind.clone();

                Some(view! {
                    <div
                        class="fixed inset-0 z-[120] bg-[color-mix(in_oklch,var(--canvas)_68%,transparent)] backdrop-blur-sm flex items-center justify-center p-5 max-md:p-0"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="git-prompt-title"
                    >
                        <form
                            node_ref=dialog_ref
                            class="w-[min(480px,100%)] rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_68px_-18px_var(--shade)] overflow-hidden motion-safe:animate-rise max-md:w-full max-md:h-[100dvh] max-md:rounded-none max-md:flex max-md:flex-col"
                            on:submit=on_submit
                        >
                            <GitPromptHeader
                                ctx=ctx
                                is_security_confirm=is_security_confirm
                                heading=heading
                                summary=summary
                                total=total
                            />
                            <GitPromptBody
                                ctx=ctx
                                kind=prompt.kind
                                prompt_text=prompt.prompt
                                input_ref=input_ref
                            />
                            <GitPromptFooter
                                ctx=ctx
                                kind=kind_for_submit
                                submit_label=submit_label
                                cancel_ref=cancel_ref
                            />
                        </form>
                    </div>
                })
            }}
        </Show>
    }
}
