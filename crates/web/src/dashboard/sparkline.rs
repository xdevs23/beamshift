// SPDX-License-Identifier: AGPL-3.0-only

use std::f64::consts::TAU;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{CanvasRenderingContext2d, Event, HtmlCanvasElement, MediaQueryList, ResizeObserver};

use crate::float_convert::float_to_u32;
use crate::theme::ThemeMode;

const PAD_TOP: f64 = 6.0;
const PAD_BOTTOM: f64 = 4.0;
const DARK_SCHEME_QUERY: &str = "(prefers-color-scheme: dark)";

#[component]
pub(super) fn SingleSparkline(
    values: Signal<Vec<f64>>,
    max_value: f64,
    stroke_var: &'static str,
    theme: ReadSignal<ThemeMode>,
    aria_label: &'static str,
) -> impl IntoView {
    let canvas_ref = NodeRef::<html::Canvas>::new();
    let repaint_tick = RwSignal::new(0_u64);

    install_resize_observer(canvas_ref, repaint_tick);
    install_color_scheme_observer(repaint_tick);

    let paint_effect = Effect::new(move |_| {
        let data = values.get();
        theme.track();
        repaint_tick.track();
        request_animation_frame(move || {
            let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
                return;
            };
            draw_single_spark(&canvas, &data, max_value, stroke_var);
        });
    });
    on_cleanup(move || paint_effect.stop());

    view! {
        <div class="w-full h-[54px] rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden relative">
            <canvas
                node_ref=canvas_ref
                class="block w-full h-full"
                role="img"
                aria-label=aria_label
            ></canvas>
        </div>
    }
}

#[component]
pub(super) fn DualSparkline(
    series_pair: Signal<(Vec<f64>, Vec<f64>)>,
    color_a: &'static str,
    color_b: &'static str,
    theme: ReadSignal<ThemeMode>,
    aria_label: &'static str,
) -> impl IntoView {
    let canvas_ref = NodeRef::<html::Canvas>::new();
    let repaint_tick = RwSignal::new(0_u64);

    install_resize_observer(canvas_ref, repaint_tick);
    install_color_scheme_observer(repaint_tick);

    let paint_effect = Effect::new(move |_| {
        let (vals_a, vals_b) = series_pair.get();
        theme.track();
        repaint_tick.track();
        request_animation_frame(move || {
            let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
                return;
            };
            draw_dual_spark(&canvas, &vals_a, &vals_b, color_a, color_b);
        });
    });
    on_cleanup(move || paint_effect.stop());

    view! {
        <div class="w-full h-[54px] rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden relative">
            <canvas
                node_ref=canvas_ref
                class="block w-full h-full"
                role="img"
                aria-label=aria_label
            ></canvas>
        </div>
    }
}

pub(super) fn normalize_u64_pair(a: &[u64], b: &[u64], floor: u64) -> (Vec<f64>, Vec<f64>) {
    let raw_peak = a
        .iter()
        .chain(b.iter())
        .copied()
        .fold(floor, u64::max)
        .max(1);
    let headroom = raw_peak.saturating_add(raw_peak / 8).max(1);
    let scale = |values: &[u64]| -> Vec<f64> {
        values
            .iter()
            .map(|&val| {
                let scaled = u128::from(val).saturating_mul(10_000) / u128::from(headroom);
                let clamped = u32::try_from(scaled).unwrap_or(10_000);
                f64::from(clamped) / 100.0
            })
            .collect()
    };
    (scale(a), scale(b))
}

fn install_resize_observer(canvas_ref: NodeRef<html::Canvas>, repaint_tick: RwSignal<u64>) {
    let observer_slot =
        StoredValue::new_local(Option::<(ResizeObserver, Closure<dyn FnMut()>)>::None);
    let attach = Effect::new(move |_| {
        let Some(canvas) = canvas_ref.get() else {
            return;
        };
        if observer_slot.with_value(Option::is_some) {
            return;
        }
        let callback = Closure::<dyn FnMut()>::new(move || {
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

fn prepare_canvas(canvas: &HtmlCanvasElement) -> Option<(CanvasRenderingContext2d, f64, f64)> {
    let css_w = canvas.get_bounding_client_rect().width();
    let css_h = f64::from(canvas.client_height());
    if css_w < 1.0 || css_h < 1.0 {
        return None;
    }
    let dpr = web_sys::window()
        .map_or(1.0, |win| win.device_pixel_ratio())
        .clamp(1.0, 3.0);
    let backing_w = float_to_u32((css_w * dpr).round()).max(1);
    let backing_h = float_to_u32((css_h * dpr).round()).max(1);
    if canvas.width() != backing_w {
        canvas.set_width(backing_w);
    }
    if canvas.height() != backing_h {
        canvas.set_height(backing_h);
    }
    let ctx = canvas
        .get_context("2d")
        .ok()
        .flatten()?
        .dyn_into::<CanvasRenderingContext2d>()
        .ok()?;
    if ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0).is_err() {
        return None;
    }
    ctx.clear_rect(0.0, 0.0, css_w, css_h);
    Some((ctx, css_w, css_h))
}

fn draw_single_spark(canvas: &HtmlCanvasElement, values: &[f64], max_value: f64, stroke_var: &str) {
    let Some((ctx, width, height)) = prepare_canvas(canvas) else {
        return;
    };
    let element: &web_sys::Element = canvas.as_ref();
    let grid_color = resolve_css_var(element, "--divider");
    let stroke_color = resolve_css_var(element, stroke_var);

    draw_horizontal_grid(
        &ctx,
        width,
        &[height / 3.0, (height * 2.0) / 3.0],
        &grid_color,
    );

    let points = build_points(values, max_value, width, height);
    draw_smooth_area(&ctx, &points, width, height, &stroke_color, 0.16);
    draw_smooth_line(&ctx, &points, &stroke_color, 1.75);

    if let Some(&(last_x, last_y)) = points.last() {
        let dot_x = (last_x - 2.5).max(2.5);
        ctx.save();
        ctx.set_fill_style_str(&stroke_color);
        ctx.begin_path();
        if ctx.arc(dot_x, last_y, 2.6, 0.0, TAU).is_ok() {
            ctx.fill();
        }
        ctx.restore();
    }
}

fn draw_dual_spark(
    canvas: &HtmlCanvasElement,
    primary_series: &[f64],
    secondary_series: &[f64],
    primary_color_var: &str,
    secondary_color_var: &str,
) {
    let Some((ctx, width, height)) = prepare_canvas(canvas) else {
        return;
    };
    let element: &web_sys::Element = canvas.as_ref();
    let grid_color = resolve_css_var(element, "--divider");
    let primary_color = resolve_css_var(element, primary_color_var);
    let secondary_color = resolve_css_var(element, secondary_color_var);

    draw_horizontal_grid(&ctx, width, &[height / 2.0], &grid_color);

    let primary_points = build_points(primary_series, 100.0, width, height);
    let secondary_points = build_points(secondary_series, 100.0, width, height);
    draw_smooth_area(&ctx, &primary_points, width, height, &primary_color, 0.14);
    draw_smooth_area(
        &ctx,
        &secondary_points,
        width,
        height,
        &secondary_color,
        0.12,
    );
    draw_smooth_line(&ctx, &primary_points, &primary_color, 1.65);
    draw_smooth_line(&ctx, &secondary_points, &secondary_color, 1.65);
}

fn draw_horizontal_grid(ctx: &CanvasRenderingContext2d, width: f64, ys: &[f64], color: &str) {
    ctx.save();
    ctx.set_stroke_style_str(color);
    ctx.set_line_width(1.0);
    for &y in ys {
        let aligned = y.floor() + 0.5;
        ctx.begin_path();
        ctx.move_to(0.0, aligned);
        ctx.line_to(width, aligned);
        ctx.stroke();
    }
    ctx.restore();
}

fn draw_smooth_area(
    ctx: &CanvasRenderingContext2d,
    points: &[(f64, f64)],
    width: f64,
    height: f64,
    color: &str,
    alpha: f64,
) {
    if points.is_empty() {
        return;
    }
    ctx.save();
    ctx.set_fill_style_str(color);
    ctx.set_global_alpha(alpha);
    trace_smooth_curve(ctx, points);
    ctx.line_to(width, height);
    ctx.line_to(0.0, height);
    ctx.close_path();
    ctx.fill();
    ctx.restore();
}

fn draw_smooth_line(
    ctx: &CanvasRenderingContext2d,
    points: &[(f64, f64)],
    color: &str,
    line_width: f64,
) {
    if points.is_empty() {
        return;
    }
    ctx.save();
    ctx.set_stroke_style_str(color);
    ctx.set_line_width(line_width);
    ctx.set_line_join("round");
    ctx.set_line_cap("round");
    trace_smooth_curve(ctx, points);
    ctx.stroke();
    ctx.restore();
}

fn trace_smooth_curve(ctx: &CanvasRenderingContext2d, points: &[(f64, f64)]) {
    ctx.begin_path();
    let first = points[0];
    ctx.move_to(first.0, first.1);
    if points.len() == 2 {
        let second = points[1];
        ctx.line_to(second.0, second.1);
        return;
    }
    for idx in 1..points.len().saturating_sub(1) {
        let curr = points[idx];
        let next = points[idx + 1];
        let mid_x = f64::midpoint(curr.0, next.0);
        let mid_y = f64::midpoint(curr.1, next.1);
        ctx.quadratic_curve_to(curr.0, curr.1, mid_x, mid_y);
    }
    if let Some(&last) = points.last() {
        ctx.line_to(last.0, last.1);
    }
}

fn build_points(values: &[f64], max_value: f64, width: f64, height: f64) -> Vec<(f64, f64)> {
    let usable_h = (height - PAD_TOP - PAD_BOTTOM).max(1.0);
    let safe_max = if max_value.is_finite() && max_value > 0.0 {
        max_value
    } else {
        1.0
    };
    let baseline_y = PAD_TOP + usable_h;

    if values.is_empty() {
        return vec![(0.0, baseline_y), (width, baseline_y)];
    }
    if values.len() == 1 {
        let ratio = clamped_ratio(values[0], safe_max);
        let y = PAD_TOP + usable_h * (1.0 - ratio);
        return vec![(0.0, y), (width, y)];
    }
    let denom = u32::try_from(values.len().saturating_sub(1)).unwrap_or(1);
    let step = width / f64::from(denom);
    values
        .iter()
        .enumerate()
        .map(|(index, &val)| {
            let x_index = u32::try_from(index).unwrap_or(u32::MAX);
            let x = (f64::from(x_index) * step).min(width);
            let ratio = clamped_ratio(val, safe_max);
            let y = PAD_TOP + usable_h * (1.0 - ratio);
            (x, y)
        })
        .collect()
}

fn clamped_ratio(value: f64, max_value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    (value / max_value).clamp(0.0, 1.0)
}

fn resolve_css_var(element: &web_sys::Element, name: &str) -> String {
    web_sys::window()
        .and_then(|win| win.get_computed_style(element).ok().flatten())
        .and_then(|style| style.get_property_value(name).ok())
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| String::from("#888888"))
}
