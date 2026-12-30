// SPDX-License-Identifier: AGPL-3.0-only

use std::f64::consts::{FRAC_PI_2, PI};

use leptos::html;
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{CanvasRenderingContext2d, CssStyleDeclaration, HtmlCanvasElement};

use crate::float_convert::float_to_u32;
use crate::theme::{ThemeMode, resolve_css_color};
use crate::tiles::TileColor;

const CANVAS_SIZE_PX: f64 = 32.0;
const TILE_INSET_PX: f64 = 3.0;
const TILE_SIZE_PX: f64 = 26.0;
const TILE_RADIUS_PX: f64 = 7.0;
const BORDER_INSET_PX: f64 = 3.5;
const BORDER_SIZE_PX: f64 = 25.0;
const BORDER_RADIUS_PX: f64 = 6.5;
const BORDER_ALPHA: f64 = 0.16;
const BORDER_ALPHA_EMPHASIZED: f64 = 0.30;
const INITIAL_X: f64 = 16.0;
const INITIAL_Y: f64 = 16.5;
const DIGIT_X: f64 = 29.5;
const DIGIT_Y: f64 = 9.5;
const CUTOUT_STROKE_WIDTH: f64 = 4.4;

#[component]
pub fn HotbarTileCanvas(
    project_id: Signal<String>,
    initial: Signal<String>,
    digit: Signal<String>,
    active: Signal<bool>,
    hovered: ReadSignal<bool>,
    theme: ReadSignal<ThemeMode>,
    repaint_tick: ReadSignal<u64>,
) -> impl IntoView {
    let canvas_ref = NodeRef::<html::Canvas>::new();
    let pending_raf = StoredValue::new_local(Option::<AnimationFrameRequestHandle>::None);

    let paint_effect = Effect::new(move |_| {
        let current_id = project_id.get();
        let current_initial = initial.get();
        let current_digit = digit.get();
        let is_emphasized = active.get() || hovered.get();
        theme.track();
        repaint_tick.track();
        if canvas_ref.get().is_none() {
            return;
        }
        schedule_paint(pending_raf, move || {
            let Some(canvas) = canvas_ref.try_get_untracked().flatten() else {
                return;
            };
            if let Err(err) = draw_cutout_tile(
                &canvas,
                &current_id,
                &current_initial,
                &current_digit,
                is_emphasized,
            ) {
                leptos::logging::warn!("hotbar tile canvas draw failed: {err:?}");
            }
        });
    });

    on_cleanup(move || {
        paint_effect.stop();
        cancel_paint(pending_raf);
    });

    view! {
        <canvas
            node_ref=canvas_ref
            width="32"
            height="32"
            class="block w-8 h-8 pointer-events-none"
            aria-hidden="true"
        ></canvas>
    }
}

fn schedule_paint(
    slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>,
    draw: impl FnOnce() + 'static,
) {
    cancel_paint(slot);
    match request_animation_frame_with_handle(move || {
        if slot.try_update_value(|pending| *pending = None).is_none() {
            return;
        }
        draw();
    }) {
        Ok(handle) => slot.set_value(Some(handle)),
        Err(err) => leptos::logging::warn!("hotbar tile animation frame failed: {err:?}"),
    }
}

fn cancel_paint(slot: StoredValue<Option<AnimationFrameRequestHandle>, LocalStorage>) {
    if let Some(handle) = slot.try_update_value(Option::take).flatten() {
        handle.cancel();
    }
}

struct TileThemeTokens {
    tile_color: String,
    on_tile_color: String,
    digit_color: String,
    initial_font: String,
    digit_font: String,
}

fn resolve_tile_tokens(
    canvas: &HtmlCanvasElement,
    project_id: &str,
    emphasized: bool,
) -> Option<TileThemeTokens> {
    let style = resolve_root_style()?;
    let element: &web_sys::Element = canvas.as_ref();
    let tile_var = TileColor::for_project(project_id).css_var();
    let tile_color = resolve_css_color(element, tile_var)?;
    let on_tile_color = resolve_css_color(element, "--on-tile")?;
    let digit_var = if emphasized {
        "--text-strong"
    } else {
        "--text"
    };
    let digit_color = resolve_css_color(element, digit_var)?;
    let font_sans = read_css_var(&style, "--font-sans")?;
    let font_mono = read_css_var(&style, "--font-mono")?;
    Some(TileThemeTokens {
        tile_color,
        on_tile_color,
        digit_color,
        initial_font: format!("700 12px {font_sans}"),
        digit_font: format!("700 10.5px {font_mono}"),
    })
}

fn draw_cutout_tile(
    canvas: &HtmlCanvasElement,
    project_id: &str,
    initial: &str,
    digit: &str,
    emphasized: bool,
) -> Result<(), JsValue> {
    let Some(tokens) = resolve_tile_tokens(canvas, project_id, emphasized) else {
        return Ok(());
    };
    let dpr = web_sys::window()
        .map_or(1.0, |win| win.device_pixel_ratio())
        .clamp(1.0, 4.0);
    let backing = float_to_u32((CANVAS_SIZE_PX * dpr).round()).max(1);
    if canvas.width() != backing {
        canvas.set_width(backing);
    }
    if canvas.height() != backing {
        canvas.set_height(backing);
    }
    let Some(raw_ctx) = canvas.get_context("2d")? else {
        return Ok(());
    };
    let ctx: CanvasRenderingContext2d = raw_ctx.dyn_into()?;
    ctx.set_transform(dpr, 0.0, 0.0, dpr, 0.0, 0.0)?;
    ctx.clear_rect(0.0, 0.0, CANVAS_SIZE_PX, CANVAS_SIZE_PX);

    ctx.set_global_composite_operation("source-over")?;
    ctx.set_fill_style_str(&tokens.tile_color);
    trace_rounded_rect(
        &ctx,
        TILE_INSET_PX,
        TILE_INSET_PX,
        TILE_SIZE_PX,
        TILE_SIZE_PX,
        TILE_RADIUS_PX,
    )?;
    ctx.fill();

    ctx.save();
    ctx.set_global_alpha(if emphasized {
        BORDER_ALPHA_EMPHASIZED
    } else {
        BORDER_ALPHA
    });
    ctx.set_stroke_style_str(&tokens.on_tile_color);
    ctx.set_line_width(1.0);
    trace_rounded_rect(
        &ctx,
        BORDER_INSET_PX,
        BORDER_INSET_PX,
        BORDER_SIZE_PX,
        BORDER_SIZE_PX,
        BORDER_RADIUS_PX,
    )?;
    ctx.stroke();
    ctx.restore();

    ctx.set_fill_style_str(&tokens.on_tile_color);
    ctx.set_font(&tokens.initial_font);
    ctx.set_text_align("center");
    ctx.set_text_baseline("middle");
    ctx.fill_text(initial, INITIAL_X, INITIAL_Y)?;

    ctx.save();
    ctx.set_global_composite_operation("destination-out")?;
    ctx.set_font(&tokens.digit_font);
    ctx.set_text_align("right");
    ctx.set_text_baseline("alphabetic");
    ctx.set_line_width(CUTOUT_STROKE_WIDTH);
    ctx.set_line_join("round");
    ctx.set_line_cap("round");
    ctx.set_stroke_style_str(&tokens.on_tile_color);
    ctx.set_fill_style_str(&tokens.on_tile_color);
    ctx.stroke_text(digit, DIGIT_X, DIGIT_Y)?;
    ctx.fill_text(digit, DIGIT_X, DIGIT_Y)?;
    ctx.restore();

    ctx.set_global_composite_operation("source-over")?;
    ctx.set_font(&tokens.digit_font);
    ctx.set_text_align("right");
    ctx.set_text_baseline("alphabetic");
    ctx.set_fill_style_str(&tokens.digit_color);
    ctx.fill_text(digit, DIGIT_X, DIGIT_Y)?;
    Ok(())
}

fn trace_rounded_rect(
    ctx: &CanvasRenderingContext2d,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radius: f64,
) -> Result<(), JsValue> {
    let r = radius.min(width * 0.5).min(height * 0.5);
    let right = x + width;
    let bottom = y + height;
    ctx.begin_path();
    ctx.arc(right - r, y + r, r, -FRAC_PI_2, 0.0)?;
    ctx.arc(right - r, bottom - r, r, 0.0, FRAC_PI_2)?;
    ctx.arc(x + r, bottom - r, r, FRAC_PI_2, PI)?;
    ctx.arc(x + r, y + r, r, PI, PI + FRAC_PI_2)?;
    ctx.close_path();
    Ok(())
}

fn resolve_root_style() -> Option<CssStyleDeclaration> {
    let window = web_sys::window()?;
    let root = window.document()?.document_element()?;
    match window.get_computed_style(&root) {
        Ok(Some(style)) => Some(style),
        Ok(None) => {
            leptos::logging::warn!("hotbar tile canvas: root computed style unavailable");
            None
        }
        Err(err) => {
            leptos::logging::warn!("hotbar tile canvas: root computed style failed: {err:?}");
            None
        }
    }
}

fn read_css_var(style: &CssStyleDeclaration, name: &str) -> Option<String> {
    let value = style
        .get_property_value(name)
        .ok()
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty());
    if value.is_none() {
        leptos::logging::warn!("hotbar tile canvas: missing CSS variable {name}");
    }
    value
}
