// SPDX-License-Identifier: AGPL-3.0-only

use std::f64::consts::TAU;

use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use super::color::{color_with_alpha, resolve_css_var};
use super::geometry::{PAD_BOTTOM, PAD_TOP, build_points, compute_monotone_cubic_segments};
use crate::float_convert::float_to_u32;

#[derive(Clone, Copy)]
struct StrokeSpec {
    halo_width: f64,
    halo_alpha: f64,
    line_width: f64,
    line_alpha: f64,
}

#[derive(Clone, Copy)]
struct DotSpec {
    halo_radius: f64,
    core_radius: f64,
}

const PRIMARY_STROKE: StrokeSpec = StrokeSpec {
    halo_width: 3.4,
    halo_alpha: 0.20,
    line_width: 1.55,
    line_alpha: 1.0,
};

const SECONDARY_STROKE: StrokeSpec = StrokeSpec {
    halo_width: 3.0,
    halo_alpha: 0.16,
    line_width: 1.35,
    line_alpha: 0.92,
};

const PRIMARY_HOVER_DOT: DotSpec = DotSpec {
    halo_radius: 5.5,
    core_radius: 2.8,
};

const SECONDARY_HOVER_DOT: DotSpec = DotSpec {
    halo_radius: 5.0,
    core_radius: 2.5,
};

const PRIMARY_IDLE_DOT: DotSpec = DotSpec {
    halo_radius: 4.6,
    core_radius: 2.3,
};

const SECONDARY_IDLE_DOT: DotSpec = DotSpec {
    halo_radius: 4.2,
    core_radius: 2.1,
};

pub(super) enum ResolvedData {
    Single {
        values: Vec<f64>,
        max_value: f64,
        stroke_var: &'static str,
    },
    Dual {
        primary: Vec<f64>,
        secondary: Vec<f64>,
        primary_var: &'static str,
        secondary_var: &'static str,
    },
}

struct SeriesLayer<'a> {
    values: &'a [f64],
    max_value: f64,
    color_var: &'a str,
    fill_alpha: f64,
    stroke: StrokeSpec,
    hover_dot: DotSpec,
    idle_dot: Option<DotSpec>,
}

struct PreparedLayer<'a> {
    points: Vec<(f64, f64)>,
    color: String,
    spec: &'a SeriesLayer<'a>,
}

pub(super) fn draw_resolved(
    canvas: &HtmlCanvasElement,
    resolved: &ResolvedData,
    capacity: u32,
    snapped_index: Option<usize>,
) {
    match resolved {
        ResolvedData::Single {
            values,
            max_value,
            stroke_var,
        } => {
            let layers = [SeriesLayer {
                values,
                max_value: *max_value,
                color_var: stroke_var,
                fill_alpha: 0.24,
                stroke: PRIMARY_STROKE,
                hover_dot: PRIMARY_HOVER_DOT,
                idle_dot: Some(PRIMARY_IDLE_DOT),
            }];
            draw_layers(canvas, capacity, snapped_index, &layers);
        }
        ResolvedData::Dual {
            primary,
            secondary,
            primary_var,
            secondary_var,
        } => {
            let single_point = primary.len().min(secondary.len()) == 1;
            let layers = [
                SeriesLayer {
                    values: secondary,
                    max_value: 100.0,
                    color_var: secondary_var,
                    fill_alpha: 0.14,
                    stroke: SECONDARY_STROKE,
                    hover_dot: SECONDARY_HOVER_DOT,
                    idle_dot: single_point.then_some(SECONDARY_IDLE_DOT),
                },
                SeriesLayer {
                    values: primary,
                    max_value: 100.0,
                    color_var: primary_var,
                    fill_alpha: 0.19,
                    stroke: PRIMARY_STROKE,
                    hover_dot: PRIMARY_HOVER_DOT,
                    idle_dot: single_point.then_some(PRIMARY_IDLE_DOT),
                },
            ];
            draw_layers(canvas, capacity, snapped_index, &layers);
        }
    }
}

fn prepare_canvas(canvas: &HtmlCanvasElement) -> Option<(CanvasRenderingContext2d, f64, f64)> {
    let css_w = canvas.get_bounding_client_rect().width();
    let css_h = f64::from(canvas.client_height());
    if !css_w.is_finite() || !css_h.is_finite() || css_w < 1.0 || css_h < 1.0 {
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

fn draw_layers(
    canvas: &HtmlCanvasElement,
    capacity: u32,
    snapped_index: Option<usize>,
    layers: &[SeriesLayer<'_>],
) {
    let Some((ctx, width, height)) = prepare_canvas(canvas) else {
        return;
    };
    let baseline_y = (height - PAD_BOTTOM).max(PAD_TOP + 1.0);
    let element: &web_sys::Element = canvas.as_ref();
    let baseline_color = resolve_css_var(element, "--divider");
    draw_baseline(&ctx, width, baseline_y, &baseline_color);

    let prepared: Vec<PreparedLayer<'_>> = layers
        .iter()
        .map(|spec| PreparedLayer {
            points: build_points(spec.values, capacity, spec.max_value, width, baseline_y),
            color: resolve_css_var(element, spec.color_var),
            spec,
        })
        .collect();

    for layer in &prepared {
        if layer.points.len() >= 2 {
            draw_gradient_area(
                &ctx,
                &layer.points,
                height,
                baseline_y,
                &layer.color,
                layer.spec.fill_alpha,
            );
        }
    }
    for layer in &prepared {
        if layer.points.len() >= 2 {
            draw_halod_curve(&ctx, &layer.points, &layer.color, layer.spec.stroke);
        }
    }

    if let Some(hover_idx) = snapped_index {
        if let Some(crosshair_x) = prepared
            .iter()
            .find_map(|layer| layer.points.get(hover_idx).map(|&(x, _)| x))
        {
            let crosshair_color = resolve_css_var(element, "--text-muted");
            draw_crosshair(&ctx, crosshair_x, width, baseline_y, &crosshair_color);
        }
        for layer in &prepared {
            if let Some(&(pt_x, pt_y)) = layer.points.get(hover_idx) {
                draw_sample_dot(&ctx, pt_x, pt_y, &layer.color, layer.spec.hover_dot);
            }
        }
    } else {
        for layer in &prepared {
            if let Some(dot) = layer.spec.idle_dot
                && let Some(&(last_x, last_y)) = layer.points.last()
            {
                draw_sample_dot(&ctx, last_x, last_y, &layer.color, dot);
            }
        }
    }
}

fn draw_baseline(ctx: &CanvasRenderingContext2d, width: f64, baseline_y: f64, color: &str) {
    let aligned = baseline_y.floor() + 0.5;
    ctx.save();
    ctx.set_stroke_style_str(color);
    ctx.set_line_width(1.0);
    ctx.begin_path();
    ctx.move_to(0.0, aligned);
    ctx.line_to(width, aligned);
    ctx.stroke();
    ctx.restore();
}

fn draw_crosshair(
    ctx: &CanvasRenderingContext2d,
    x: f64,
    width: f64,
    baseline_y: f64,
    color: &str,
) {
    let aligned_x = (x.floor() + 0.5).clamp(0.5, (width - 0.5).max(0.5));
    ctx.save();
    ctx.set_stroke_style_str(color);
    ctx.set_global_alpha(0.38);
    ctx.set_line_width(1.0);
    ctx.begin_path();
    ctx.move_to(aligned_x, 2.0);
    ctx.line_to(aligned_x, baseline_y);
    ctx.stroke();
    ctx.restore();
}

fn draw_sample_dot(ctx: &CanvasRenderingContext2d, x: f64, y: f64, color: &str, dot: DotSpec) {
    ctx.save();
    ctx.set_fill_style_str(color);
    ctx.set_global_alpha(0.24);
    ctx.begin_path();
    if ctx.arc(x, y, dot.halo_radius, 0.0, TAU).is_ok() {
        ctx.fill();
    }
    ctx.set_global_alpha(1.0);
    ctx.begin_path();
    if ctx.arc(x, y, dot.core_radius, 0.0, TAU).is_ok() {
        ctx.fill();
    }
    ctx.restore();
}

fn draw_gradient_area(
    ctx: &CanvasRenderingContext2d,
    points: &[(f64, f64)],
    height: f64,
    baseline_y: f64,
    color: &str,
    top_alpha: f64,
) {
    let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
        return;
    };
    if points.len() < 2 {
        return;
    }
    let gradient = ctx.create_linear_gradient(0.0, PAD_TOP, 0.0, height);
    let stops = [
        (0.0, color_with_alpha(color, top_alpha)),
        (0.65, color_with_alpha(color, top_alpha * 0.35)),
        (1.0, color_with_alpha(color, 0.01)),
    ];
    for (offset, stop_color) in &stops {
        if gradient.add_color_stop(*offset, stop_color).is_err() {
            return;
        }
    }
    ctx.save();
    ctx.set_fill_style_canvas_gradient(&gradient);
    trace_monotone_cubic_curve(ctx, points);
    ctx.line_to(last.0, baseline_y);
    ctx.line_to(first.0, baseline_y);
    ctx.close_path();
    ctx.fill();
    ctx.restore();
}

fn draw_halod_curve(
    ctx: &CanvasRenderingContext2d,
    points: &[(f64, f64)],
    color: &str,
    spec: StrokeSpec,
) {
    if points.len() < 2 {
        return;
    }
    ctx.save();
    ctx.set_stroke_style_str(color);
    ctx.set_line_join("round");
    ctx.set_line_cap("round");

    ctx.set_global_alpha(spec.halo_alpha);
    ctx.set_line_width(spec.halo_width);
    trace_monotone_cubic_curve(ctx, points);
    ctx.stroke();

    ctx.set_global_alpha(spec.line_alpha);
    ctx.set_line_width(spec.line_width);
    trace_monotone_cubic_curve(ctx, points);
    ctx.stroke();
    ctx.restore();
}

fn trace_monotone_cubic_curve(ctx: &CanvasRenderingContext2d, points: &[(f64, f64)]) {
    let Some(&first) = points.first() else {
        return;
    };
    if points.len() < 2 {
        return;
    }
    ctx.begin_path();
    ctx.move_to(first.0, first.1);
    for seg in compute_monotone_cubic_segments(points) {
        ctx.bezier_curve_to(
            seg.cp1.0, seg.cp1.1, seg.cp2.0, seg.cp2.1, seg.end.0, seg.end.1,
        );
    }
}
