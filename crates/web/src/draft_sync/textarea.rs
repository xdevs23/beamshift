// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::{Div, Textarea};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{HtmlElement, HtmlTextAreaElement, KeyboardEvent, ResizeObserver};

use super::runs::{DraftSyncTone, compute_draft_sync_runs, should_render_body_mirror};

const DRAFT_SYNC_ACTIVE_CLASS: &str = "!text-transparent [-webkit-text-fill-color:transparent] caret-text-strong placeholder:text-text-muted placeholder:[-webkit-text-fill-color:var(--text-muted)] selection:bg-[color-mix(in_oklch,var(--info)_34%,transparent)] selection:text-transparent selection:[-webkit-text-fill-color:transparent]";

const DRAFT_SYNC_MIRROR_CLASS: &str = "absolute top-0 left-0 z-[1] !m-0 pointer-events-none select-none overflow-hidden !bg-transparent !border-transparent !shadow-none !outline-none !resize-none whitespace-pre-wrap [overflow-wrap:break-word] [word-break:break-word] text-text-strong";

pub fn sync_mirror_geometry(textarea: &HtmlTextAreaElement, mirror: &HtmlElement) {
    let textarea_html: &HtmlElement = textarea.as_ref();
    let style = mirror.style();
    let client_w = textarea.client_width();
    let client_h = textarea.client_height();
    if client_w > 0
        && let Err(err) = style.set_property("width", &format!("{client_w}px"))
    {
        web_sys::console::warn_2(&"draft mirror width failed".into(), &err);
    }
    if client_h > 0
        && let Err(err) = style.set_property("height", &format!("{client_h}px"))
    {
        web_sys::console::warn_2(&"draft mirror height failed".into(), &err);
    }
    if let Err(err) = style.set_property("left", &format!("{}px", textarea_html.offset_left())) {
        web_sys::console::warn_2(&"draft mirror left failed".into(), &err);
    }
    if let Err(err) = style.set_property("top", &format!("{}px", textarea_html.offset_top())) {
        web_sys::console::warn_2(&"draft mirror top failed".into(), &err);
    }
    mirror.set_scroll_top(textarea.scroll_top());
    mirror.set_scroll_left(textarea.scroll_left());
}

#[must_use]
pub fn draft_sync_textarea_class(base_class: &str, mirror_active: bool) -> String {
    if mirror_active {
        format!("{base_class} {DRAFT_SYNC_ACTIVE_CLASS}")
    } else {
        base_class.to_owned()
    }
}

struct TextareaResizeWatcher {
    observer: ResizeObserver,
    callback: Option<Closure<dyn FnMut()>>,
}

impl Drop for TextareaResizeWatcher {
    fn drop(&mut self) {
        self.observer.disconnect();
        drop(self.callback.take());
    }
}

#[component]
pub fn DraftSyncMirror(
    textarea_ref: NodeRef<Textarea>,
    synced_text: Signal<String>,
    local_text: Signal<String>,
    is_composing: Signal<bool>,
    mirror_class: String,
    #[prop(default = None)] sync_tick: Option<ReadSignal<u64>>,
) -> impl IntoView {
    let mirror_ref = NodeRef::<Div>::new();
    let runs = Memo::new(move |_| {
        let synced = synced_text.get();
        let local = local_text.get();
        compute_draft_sync_runs(&synced, &local)
    });
    let active = Memo::new(move |_| {
        should_render_body_mirror(is_composing.get(), &synced_text.get(), &local_text.get())
    });

    let resize_watcher = StoredValue::new_local(Option::<TextareaResizeWatcher>::None);
    let attach_resize_observer = Effect::new(move |_| {
        let Some(ta) = textarea_ref.get() else {
            resize_watcher.set_value(None);
            return;
        };
        let cb = Closure::<dyn FnMut()>::new(move || {
            if let (Some(textarea), Some(mirror)) = (
                textarea_ref.try_get_untracked().flatten(),
                mirror_ref.try_get_untracked().flatten(),
            ) {
                sync_mirror_geometry(&textarea, mirror.as_ref());
            }
        });
        match ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(ta.as_ref());
                resize_watcher.set_value(Some(TextareaResizeWatcher {
                    observer,
                    callback: Some(cb),
                }));
            }
            Err(err) => {
                web_sys::console::warn_2(&"draft mirror ResizeObserver failed".into(), &err);
                resize_watcher.set_value(None);
            }
        }
    });

    let sync_effect = Effect::new(move |_| {
        let is_active = active.get();
        local_text.track();
        if let Some(tick) = sync_tick {
            tick.track();
        }
        if !is_active {
            return;
        }
        if let (Some(ta), Some(m)) = (
            textarea_ref.try_get().flatten(),
            mirror_ref.try_get().flatten(),
        ) {
            sync_mirror_geometry(&ta, m.as_ref());
        }
    });
    on_cleanup(move || {
        attach_resize_observer.stop();
        sync_effect.stop();
        if !resize_watcher.is_disposed() {
            resize_watcher.set_value(None);
        }
    });

    let mirror_class_stored = StoredValue::new(mirror_class);
    view! {
        <Show when=move || active.get()>
            <div
                node_ref=mirror_ref
                aria-hidden="true"
                class=move || mirror_class_stored.with_value(|cls| format!("{DRAFT_SYNC_MIRROR_CLASS} {cls}"))
            >
                {move || {
                    let current_runs = runs.get();
                    let trailing_newline = local_text.with(|text| text.ends_with('\n'));
                    view! {
                        <>
                            {current_runs
                                .into_iter()
                                .map(|run| {
                                    let run_cls = match run.tone {
                                        DraftSyncTone::Synced => "text-text-strong",
                                        DraftSyncTone::Unsynced => "text-[var(--draft-unsynced-text)]",
                                    };
                                    view! { <span class=run_cls>{run.text}</span> }
                                })
                                .collect_view()}
                            {trailing_newline.then_some("\u{200B}")}
                        </>
                    }
                }}
            </div>
        </Show>
    }
}

#[component]
pub fn SyncedTextarea(
    local_text: Signal<String>,
    synced_text: Signal<String>,
    textarea_class: String,
    mirror_class: String,
    placeholder: &'static str,
    #[prop(optional)] textarea_ref: Option<NodeRef<Textarea>>,
    #[prop(optional)] input_id: Option<String>,
    #[prop(optional)] aria_label: Option<&'static str>,
    #[prop(optional)] rows: Option<&'static str>,
    #[prop(default = Signal::stored(false))] disabled: Signal<bool>,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
    #[prop(default = Signal::stored(false))] invalid: Signal<bool>,
    #[prop(optional)] on_input: Option<Callback<String>>,
    #[prop(optional)] on_focus: Option<Callback<()>>,
    #[prop(optional)] on_blur: Option<Callback<()>>,
    #[prop(optional)] on_keydown: Option<Callback<KeyboardEvent>>,
    #[prop(optional)] on_paste: Option<Callback<web_sys::ClipboardEvent>>,
    #[prop(optional)] on_composing_change: Option<Callback<bool>>,
) -> impl IntoView {
    let textarea_ref = textarea_ref.unwrap_or_default();
    let is_composing = RwSignal::new(false);
    let (scroll_tick, set_scroll_tick) = signal(0_u64);
    let mirror_active = Memo::new(move |_| {
        should_render_body_mirror(is_composing.get(), &synced_text.get(), &local_text.get())
    });
    let textarea_class_stored = StoredValue::new(textarea_class);

    view! {
        <div class="relative w-full min-w-0">
            <textarea
                node_ref=textarea_ref
                id=input_id
                rows=rows
                aria-label=aria_label
                aria-invalid=move || if invalid.get() { "true" } else { "false" }
                placeholder=placeholder
                disabled=move || disabled.get()
                readonly=move || read_only.get()
                class=move || {
                    textarea_class_stored
                        .with_value(|base| draft_sync_textarea_class(base, mirror_active.get()))
                }
                prop:value=move || local_text.get()
                on:focus=move |_| {
                    if let Some(cb) = on_focus {
                        cb.run(());
                    }
                }
                on:blur=move |_| {
                    if let Some(cb) = on_blur {
                        cb.run(());
                    }
                }
                on:compositionstart=move |_| {
                    is_composing.set(true);
                    if let Some(cb) = on_composing_change {
                        cb.run(true);
                    }
                }
                on:compositionend=move |_| {
                    is_composing.set(false);
                    if let Some(cb) = on_composing_change {
                        cb.run(false);
                    }
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:input=move |event| {
                    if let Some(cb) = on_input {
                        cb.run(event_target_value(&event));
                    }
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:scroll=move |_| {
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:paste=move |event| {
                    if let Some(cb) = on_paste {
                        cb.run(event);
                    }
                }
                on:keydown=move |event| {
                    if let Some(cb) = on_keydown {
                        cb.run(event);
                    }
                }
            ></textarea>
            <DraftSyncMirror
                textarea_ref=textarea_ref
                synced_text=synced_text
                local_text=local_text
                is_composing=Signal::from(is_composing)
                mirror_class=mirror_class
                sync_tick=Some(scroll_tick)
            />
        </div>
    }
}
