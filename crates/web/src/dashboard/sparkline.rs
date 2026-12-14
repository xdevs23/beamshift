// SPDX-License-Identifier: AGPL-3.0-only

mod canvas;
mod color;
mod geometry;

use leptos::html;
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Event, KeyboardEvent, MediaQueryList, PointerEvent, ResizeObserver};

use self::canvas::{ResolvedData, draw_resolved};
pub(super) use self::geometry::normalize_u64_pair;
use self::geometry::{SnappedSample, snap_hover_sample, snap_sample_index};
use crate::theme::ThemeMode;

const DARK_SCHEME_QUERY: &str = "(prefers-color-scheme: dark)";
pub(super) const SPARKLINE_WELL_CLS: &str = "w-full h-[54px] rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden relative";

#[derive(Clone, Copy, PartialEq)]
enum ScrubTarget {
    PointerX(f64),
    SampleIndex(usize),
}

#[derive(Clone)]
enum SparklineData {
    Single {
        values: Signal<Vec<f64>>,
        max_value: f64,
        stroke_var: &'static str,
    },
    Dual {
        series_pair: Signal<(Vec<f64>, Vec<f64>)>,
        primary_var: &'static str,
        secondary_var: &'static str,
    },
}

#[component]
pub(super) fn SingleSparkline(
    values: Signal<Vec<f64>>,
    history_capacity: ReadSignal<u32>,
    max_value: f64,
    stroke_var: &'static str,
    theme: ReadSignal<ThemeMode>,
    aria_label: &'static str,
    tooltip_for: Callback<usize, Option<String>>,
) -> impl IntoView {
    view! {
        <SparklinePlot
            data=SparklineData::Single {
                values,
                max_value,
                stroke_var,
            }
            history_capacity=history_capacity
            theme=theme
            aria_label=aria_label
            tooltip_for=tooltip_for
        />
    }
}

#[component]
pub(super) fn DualSparkline(
    series_pair: Signal<(Vec<f64>, Vec<f64>)>,
    history_capacity: ReadSignal<u32>,
    color_a: &'static str,
    color_b: &'static str,
    theme: ReadSignal<ThemeMode>,
    aria_label: &'static str,
    tooltip_for: Callback<usize, Option<String>>,
) -> impl IntoView {
    view! {
        <SparklinePlot
            data=SparklineData::Dual {
                series_pair,
                primary_var: color_a,
                secondary_var: color_b,
            }
            history_capacity=history_capacity
            theme=theme
            aria_label=aria_label
            tooltip_for=tooltip_for
        />
    }
}

#[component]
fn SparklinePlot(
    data: SparklineData,
    history_capacity: ReadSignal<u32>,
    theme: ReadSignal<ThemeMode>,
    aria_label: &'static str,
    tooltip_for: Callback<usize, Option<String>>,
) -> impl IntoView {
    let canvas_ref = NodeRef::<html::Canvas>::new();
    let repaint_tick = RwSignal::new(0_u64);
    let scrub = RwSignal::new(Option::<ScrubTarget>::None);
    let canvas_width = RwSignal::new(0.0_f64);
    let pending_raf = StoredValue::new_local(Option::<AnimationFrameRequestHandle>::None);

    install_resize_observer(canvas_ref, repaint_tick, canvas_width);
    install_color_scheme_observer(repaint_tick);

    let count_data = data.clone();
    let sample_count = Signal::derive(move || match &count_data {
        SparklineData::Single { values, .. } => values.with(Vec::len),
        SparklineData::Dual { series_pair, .. } => series_pair.with(|(a, b)| a.len().min(b.len())),
    });

    let snapped_sample: Memo<Option<SnappedSample>> = Memo::new(move |_| {
        let target = scrub.get()?;
        let width = canvas_width.get();
        let capacity = history_capacity.get();
        let count = sample_count.get();
        match target {
            ScrubTarget::PointerX(pointer_x) => {
                snap_hover_sample(pointer_x, width, count, capacity)
            }
            ScrubTarget::SampleIndex(index) => {
                let clamped = index.min(count.saturating_sub(1));
                snap_sample_index(clamped, width, count, capacity)
            }
        }
    });

    let tooltip_text = Memo::new(move |_| {
        let snapped = snapped_sample.get()?;
        tooltip_for.run(snapped.index)
    });

    let paint_effect = Effect::new(move |_| {
        let resolved = match &data {
            SparklineData::Single {
                values,
                max_value,
                stroke_var,
            } => ResolvedData::Single {
                values: values.get(),
                max_value: *max_value,
                stroke_var,
            },
            SparklineData::Dual {
                series_pair,
                primary_var,
                secondary_var,
            } => {
                let (primary, secondary) = series_pair.get();
                ResolvedData::Dual {
                    primary,
                    secondary,
                    primary_var,
                    secondary_var,
                }
            }
        };
        let capacity = history_capacity.get();
        let snapped_index = snapped_sample.get().map(|sample| sample.index);
        theme.track();
        repaint_tick.track();
        schedule_frame(pending_raf, move || {
            let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
                return;
            };
            draw_resolved(&canvas, &resolved, capacity, snapped_index);
        });
    });
    on_cleanup(move || {
        paint_effect.stop();
        cancel_pending_frame(pending_raf);
    });

    let update_pointer = move |event: PointerEvent| {
        let Some(canvas) = canvas_ref.get_untracked() else {
            return;
        };
        let rect = canvas.get_bounding_client_rect();
        let width = rect.width();
        if !width.is_finite() || width < 1.0 {
            scrub.set(None);
            return;
        }
        canvas_width.set(width);
        let pointer_x = f64::from(event.client_x()) - rect.left();
        scrub.set(Some(ScrubTarget::PointerX(pointer_x)));
    };

    let clear_scrub = move || {
        scrub.set(None);
    };

    let on_keydown = move |event: KeyboardEvent| {
        let count = sample_count.get_untracked();
        match event.key().as_str() {
            "ArrowLeft" => {
                if count == 0 {
                    return;
                }
                event.prevent_default();
                sync_canvas_width(canvas_ref, canvas_width);
                let next_index = match snapped_sample.get_untracked() {
                    Some(current) => current.index.saturating_sub(1),
                    None => count.saturating_sub(1),
                };
                scrub.set(Some(ScrubTarget::SampleIndex(next_index)));
            }
            "ArrowRight" => {
                if count == 0 {
                    return;
                }
                event.prevent_default();
                sync_canvas_width(canvas_ref, canvas_width);
                let last = count.saturating_sub(1);
                let next_index = match snapped_sample.get_untracked() {
                    Some(current) => current.index.saturating_add(1).min(last),
                    None => last,
                };
                scrub.set(Some(ScrubTarget::SampleIndex(next_index)));
            }
            "Escape" if scrub.with_untracked(Option::is_some) => {
                event.prevent_default();
                scrub.set(None);
            }
            _ => {}
        }
    };

    view! {
        <div class="relative w-full select-none">
            <div class=SPARKLINE_WELL_CLS>
                <canvas
                    node_ref=canvas_ref
                    tabindex="0"
                    class="block w-full h-full cursor-crosshair touch-pan-y rounded-lg focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]"
                    role="img"
                    aria-label=aria_label
                    on:pointerdown=update_pointer
                    on:pointermove=update_pointer
                    on:pointerleave=move |_| clear_scrub()
                    on:pointercancel=move |_| clear_scrub()
                    on:keydown=on_keydown
                    on:blur=move |_| clear_scrub()
                ></canvas>
            </div>
            <div
                aria-live="polite"
                aria-atomic="true"
                class="absolute bottom-[calc(100%+4px)] z-10 pointer-events-none px-2 py-0.5 rounded-md bg-surface-hi text-text-strong border border-border shadow-sm font-mono tabular-nums text-[11px] font-medium leading-tight whitespace-nowrap max-w-full truncate"
                class:opacity-0=move || tooltip_text.with(Option::is_none)
                style:left=move || {
                    snapped_sample
                        .get()
                        .map(|sample| format!("{:.2}%", sample.x_percent))
                }
                style:transform=move || {
                    snapped_sample
                        .get()
                        .map(|sample| format!("translateX(-{:.2}%)", sample.x_percent))
                }
            >
                {move || tooltip_text.get().unwrap_or_default()}
            </div>
        </div>
    }
}

fn sync_canvas_width(canvas_ref: NodeRef<html::Canvas>, canvas_width: RwSignal<f64>) {
    if canvas_width.get_untracked() >= 1.0 {
        return;
    }
    if let Some(canvas) = canvas_ref.get_untracked() {
        let width = canvas.get_bounding_client_rect().width();
        if width.is_finite() && width >= 1.0 && !canvas_width.is_disposed() {
            canvas_width.set(width);
        }
    }
}

fn schedule_frame(
    slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>,
    draw: impl FnOnce() + 'static,
) {
    cancel_pending_frame(slot);
    match request_animation_frame_with_handle(move || {
        if slot.try_update_value(|pending| *pending = None).is_none() {
            return;
        }
        draw();
    }) {
        Ok(handle) => {
            slot.set_value(Some(handle));
        }
        Err(err) => {
            web_sys::console::warn_1(&JsValue::from_str(&format!(
                "sparkline animation frame request failed: {err:?}"
            )));
        }
    }
}

fn cancel_pending_frame(slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>) {
    if let Some(handle) = slot.try_update_value(Option::take).flatten() {
        handle.cancel();
    }
}

fn install_resize_observer(
    canvas_ref: NodeRef<html::Canvas>,
    repaint_tick: RwSignal<u64>,
    canvas_width: RwSignal<f64>,
) {
    let observer_slot =
        StoredValue::new_local(Option::<(ResizeObserver, Closure<dyn FnMut()>)>::None);
    let attach = Effect::new(move |_| {
        let Some(canvas) = canvas_ref.get() else {
            return;
        };
        if observer_slot.with_value(Option::is_some) {
            return;
        }
        let initial_width = canvas.get_bounding_client_rect().width();
        if initial_width.is_finite() && initial_width >= 1.0 && !canvas_width.is_disposed() {
            canvas_width.set(initial_width);
        }
        let observed_canvas = canvas.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            let next_width = observed_canvas.get_bounding_client_rect().width();
            if next_width.is_finite() && next_width >= 1.0 && !canvas_width.is_disposed() {
                canvas_width.set(next_width);
            }
            if !repaint_tick.is_disposed() {
                repaint_tick.update(|tick| *tick = tick.wrapping_add(1));
            }
        });
        match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                let element: &web_sys::Element = canvas.as_ref();
                observer.observe(element);
                observer_slot.set_value(Some((observer, callback)));
            }
            Err(err) => {
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "sparkline resize observer creation failed: {err:?}"
                )));
            }
        }
    });
    on_cleanup(move || {
        attach.stop();
        observer_slot.update_value(|slot| {
            if let Some((observer, _cb)) = slot.take() {
                observer.disconnect();
            }
        });
    });
}

struct ColorSchemeWatch {
    list: MediaQueryList,
    on_change: Closure<dyn FnMut(Event)>,
}

impl Drop for ColorSchemeWatch {
    fn drop(&mut self) {
        if let Err(err) = self
            .list
            .remove_event_listener_with_callback("change", self.on_change.as_ref().unchecked_ref())
        {
            web_sys::console::warn_1(&JsValue::from_str(&format!(
                "sparkline color scheme listener removal failed: {err:?}"
            )));
        }
    }
}

fn install_color_scheme_observer(repaint_tick: RwSignal<u64>) {
    let list = match web_sys::window().map(|win| win.match_media(DARK_SCHEME_QUERY)) {
        Some(Ok(Some(list))) => list,
        Some(Ok(None)) | None => return,
        Some(Err(err)) => {
            web_sys::console::warn_1(&JsValue::from_str(&format!(
                "sparkline color scheme query failed: {err:?}"
            )));
            return;
        }
    };
    let on_change = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        if !repaint_tick.is_disposed() {
            repaint_tick.update(|tick| *tick = tick.wrapping_add(1));
        }
    });
    if let Err(err) =
        list.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref())
    {
        web_sys::console::warn_1(&JsValue::from_str(&format!(
            "sparkline color scheme listener registration failed: {err:?}"
        )));
        return;
    }
    let watch = StoredValue::new_local(Some(ColorSchemeWatch { list, on_change }));
    on_cleanup(move || watch.update_value(|slot| drop(slot.take())));
}
