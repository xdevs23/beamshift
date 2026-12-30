// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, Event};

use crate::dom_events::AttachedEventListener;

const POPOVER_GAP_PX: f64 = 6.0;
const EDGE_MARGIN_PX: f64 = 8.0;
pub(super) const DEFAULT_POPOVER_MAX_HEIGHT_PX: f64 = 240.0;
pub(super) const DEFAULT_POPOVER_MAX_WIDTH_PX: f64 = 290.0;

const POPOVER_DOWN_LEFT: &str = "absolute top-[calc(100%+6px)] left-0 right-auto z-30 overflow-y-auto overscroll-contain [scrollbar-width:thin] p-1 rounded-[10px] bg-dock-popover backdrop-blur-[22px] backdrop-saturate-125 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)] flex flex-col gap-px";
const POPOVER_DOWN_RIGHT: &str = "absolute top-[calc(100%+6px)] right-0 left-auto z-30 overflow-y-auto overscroll-contain [scrollbar-width:thin] p-1 rounded-[10px] bg-dock-popover backdrop-blur-[22px] backdrop-saturate-125 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)] flex flex-col gap-px";
const POPOVER_UP_LEFT: &str = "absolute top-auto bottom-[calc(100%+6px)] left-0 right-auto z-30 overflow-y-auto overscroll-contain [scrollbar-width:thin] p-1 rounded-[10px] bg-dock-popover backdrop-blur-[22px] backdrop-saturate-125 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)] flex flex-col gap-px";
const POPOVER_UP_RIGHT: &str = "absolute top-auto bottom-[calc(100%+6px)] right-0 left-auto z-30 overflow-y-auto overscroll-contain [scrollbar-width:thin] p-1 rounded-[10px] bg-dock-popover backdrop-blur-[22px] backdrop-saturate-125 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_14px_32px_-12px_var(--shade)] flex flex-col gap-px";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopoverHorizontalAlign {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PopoverRect {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl PopoverRect {
    fn from_dom_rect(rect: &web_sys::DomRect) -> Self {
        Self {
            left: rect.left(),
            top: rect.top(),
            right: rect.right(),
            bottom: rect.bottom(),
        }
    }

    fn inner_client_rect(
        self,
        client_left: f64,
        client_top: f64,
        client_width: f64,
        client_height: f64,
    ) -> Self {
        let left = self.left + client_left.max(0.0);
        let top = self.top + client_top.max(0.0);
        let right = (left + client_width.max(0.0)).min(self.right).max(left);
        let bottom = (top + client_height.max(0.0)).min(self.bottom).max(top);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn intersect(self, other: Self) -> Self {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right).max(left);
        let bottom = self.bottom.min(other.bottom).max(top);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn is_valid(self) -> bool {
        self.left.is_finite()
            && self.top.is_finite()
            && self.right.is_finite()
            && self.bottom.is_finite()
            && self.right > self.left
            && self.bottom > self.top
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PopoverPlacementConfig {
    pub preferred_align: PopoverHorizontalAlign,
    pub min_width_px: f64,
    pub max_width_px: f64,
    pub max_height_px: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PopoverPlacement {
    upward: bool,
    align: PopoverHorizontalAlign,
    min_width_px: f64,
    max_width_px: f64,
    max_height_px: f64,
}

impl PopoverPlacement {
    fn default_for(config: PopoverPlacementConfig) -> Self {
        let max_width_px = config.max_width_px.max(0.0);
        let min_width_px = config.min_width_px.max(0.0).min(max_width_px);
        let max_height_px = config.max_height_px.max(0.0);
        Self {
            upward: false,
            align: config.preferred_align,
            min_width_px,
            max_width_px,
            max_height_px,
        }
    }

    pub(super) const fn is_upward(self) -> bool {
        self.upward
    }

    pub(super) const fn align(self) -> PopoverHorizontalAlign {
        self.align
    }

    pub(super) const fn popover_class(self) -> &'static str {
        match (self.upward, self.align) {
            (false, PopoverHorizontalAlign::Left) => POPOVER_DOWN_LEFT,
            (false, PopoverHorizontalAlign::Right) => POPOVER_DOWN_RIGHT,
            (true, PopoverHorizontalAlign::Left) => POPOVER_UP_LEFT,
            (true, PopoverHorizontalAlign::Right) => POPOVER_UP_RIGHT,
        }
    }

    pub(super) fn min_width_css(self) -> String {
        format!("{}px", self.min_width_px.floor())
    }

    pub(super) fn max_width_css(self) -> String {
        format!("{}px", self.max_width_px.floor())
    }

    pub(super) fn max_height_css(self) -> String {
        format!("{}px", self.max_height_px.floor())
    }
}

fn compute_popover_placement(
    anchor: PopoverRect,
    bounds: PopoverRect,
    config: PopoverPlacementConfig,
    content_height_px: Option<f64>,
) -> PopoverPlacement {
    if !anchor.is_valid() || !bounds.is_valid() {
        return PopoverPlacement::default_for(config);
    }

    let max_height_cap = config.max_height_px.max(0.0);
    let max_width_cap = config.max_width_px.max(0.0);
    let available_below =
        (bounds.bottom - anchor.bottom - POPOVER_GAP_PX - EDGE_MARGIN_PX).max(0.0);
    let available_above = (anchor.top - bounds.top - POPOVER_GAP_PX - EDGE_MARGIN_PX).max(0.0);
    let needed_height = content_height_px
        .filter(|h| h.is_finite() && *h > 0.0)
        .map_or(max_height_cap, |h| h.min(max_height_cap));
    let upward = available_below < needed_height && available_above > available_below;
    let vertical_space = if upward {
        available_above
    } else {
        available_below
    };
    let max_height_px = vertical_space.clamp(0.0, max_height_cap);

    let available_from_left = (bounds.right - anchor.left - EDGE_MARGIN_PX).max(0.0);
    let available_from_right = (anchor.right - bounds.left - EDGE_MARGIN_PX).max(0.0);
    let desired_width = max_width_cap.max(config.min_width_px.max(0.0));
    let align = match config.preferred_align {
        PopoverHorizontalAlign::Right => {
            if available_from_right < desired_width && available_from_left > available_from_right {
                PopoverHorizontalAlign::Left
            } else {
                PopoverHorizontalAlign::Right
            }
        }
        PopoverHorizontalAlign::Left => {
            if available_from_left < desired_width && available_from_right > available_from_left {
                PopoverHorizontalAlign::Right
            } else {
                PopoverHorizontalAlign::Left
            }
        }
    };
    let horizontal_space = match align {
        PopoverHorizontalAlign::Left => available_from_left,
        PopoverHorizontalAlign::Right => available_from_right,
    };
    let max_width_px = horizontal_space.clamp(0.0, max_width_cap);
    let min_width_px = config.min_width_px.max(0.0).min(max_width_px);

    PopoverPlacement {
        upward,
        align,
        min_width_px,
        max_width_px,
        max_height_px,
    }
}

fn client_area_rect(element: &Element) -> PopoverRect {
    let outer = PopoverRect::from_dom_rect(&element.get_bounding_client_rect());
    outer.inner_client_rect(
        f64::from(element.client_left()),
        f64::from(element.client_top()),
        f64::from(element.client_width()),
        f64::from(element.client_height()),
    )
}

fn measure_content_height(popover: &Element) -> Option<f64> {
    let scroll_h = f64::from(popover.scroll_height());
    let rect_h = popover.get_bounding_client_rect().height();
    let height = scroll_h.max(rect_h);
    (height.is_finite() && height > 0.0).then_some(height)
}

fn measure_element_placement(
    anchor: &Element,
    popover: Option<&Element>,
    config: PopoverPlacementConfig,
) -> PopoverPlacement {
    let Some(window) = web_sys::window() else {
        return PopoverPlacement::default_for(config);
    };
    let viewport_w = window
        .inner_width()
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let viewport_h = window
        .inner_height()
        .ok()
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let mut bounds = PopoverRect {
        left: 0.0,
        top: 0.0,
        right: viewport_w,
        bottom: viewport_h,
    };
    if let Ok(Some(scroll_container)) = anchor.closest("[data-scroll-inner]") {
        let scroll_rect = client_area_rect(&scroll_container);
        if scroll_rect.is_valid() {
            bounds = bounds.intersect(scroll_rect);
        }
    }
    if let Ok(Some(sheet)) = anchor.closest("[data-settings-sheet]") {
        let sheet_rect = PopoverRect::from_dom_rect(&sheet.get_bounding_client_rect());
        if sheet_rect.is_valid() {
            bounds = bounds.intersect(sheet_rect);
        }
    }
    let anchor_rect = PopoverRect::from_dom_rect(&anchor.get_bounding_client_rect());
    let content_height_px = popover.and_then(measure_content_height);
    compute_popover_placement(anchor_rect, bounds, config, content_height_px)
}

struct PopoverListenersGuard {
    listeners: Vec<AttachedEventListener>,
}

impl PopoverListenersGuard {
    fn attach(anchor: &Element, on_change: impl Fn() + 'static) -> Self {
        let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_| {
            on_change();
        }));
        let mut listeners = Vec::with_capacity(2);
        if let Some(window) = web_sys::window()
            && let Some(listener) =
                AttachedEventListener::attach(window.into(), "resize", &callback)
        {
            listeners.push(listener);
        }
        if let Ok(Some(scroll_container)) = anchor.closest("[data-scroll-inner]")
            && let Some(listener) =
                AttachedEventListener::attach(scroll_container.into(), "scroll", &callback)
        {
            listeners.push(listener);
        }
        Self { listeners }
    }
}

impl Drop for PopoverListenersGuard {
    fn drop(&mut self) {
        self.listeners.clear();
    }
}

pub(super) fn use_popover_placement(
    anchor_ref: NodeRef<html::Div>,
    popover_ref: NodeRef<html::Div>,
    config: PopoverPlacementConfig,
) -> RwSignal<PopoverPlacement> {
    let initial = anchor_ref.get_untracked().map_or_else(
        || PopoverPlacement::default_for(config),
        |anchor_el| {
            let popover_el = popover_ref.get_untracked();
            let anchor: &Element = anchor_el.as_ref();
            let popover = popover_el.as_ref().map(AsRef::<Element>::as_ref);
            measure_element_placement(anchor, popover, config)
        },
    );
    let placement = RwSignal::new(initial);
    let update_placement = move || {
        if placement.is_disposed() {
            return;
        }
        let Some(anchor_el) = anchor_ref.try_get_untracked().flatten() else {
            return;
        };
        let popover_el = popover_ref.try_get_untracked().flatten();
        let anchor: &Element = anchor_el.as_ref();
        let popover = popover_el.as_ref().map(AsRef::<Element>::as_ref);
        let next = measure_element_placement(anchor, popover, config);
        if placement.try_get_untracked() != Some(next) {
            placement.set(next);
        }
    };
    let listeners = StoredValue::new_local(Option::<PopoverListenersGuard>::None);
    let sync = Effect::new(move |_| {
        let anchor_el = anchor_ref.get();
        let popover_el = popover_ref.get();
        if let Some(el) = anchor_el {
            let anchor: &Element = el.as_ref();
            let popover = popover_el.as_ref().map(AsRef::<Element>::as_ref);
            let next = measure_element_placement(anchor, popover, config);
            if placement.try_get_untracked() != Some(next) {
                placement.set(next);
            }
            listeners.set_value(Some(PopoverListenersGuard::attach(
                anchor,
                update_placement,
            )));
            if popover_el.is_some() {
                request_animation_frame(update_placement);
            }
        } else {
            listeners.set_value(None);
        }
    });
    on_cleanup(move || {
        sync.stop();
        listeners.set_value(None);
    });
    placement
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL_CONFIG: PopoverPlacementConfig = PopoverPlacementConfig {
        preferred_align: PopoverHorizontalAlign::Right,
        min_width_px: 240.0,
        max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
        max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
    };

    #[test]
    fn opens_upward_and_aligns_left_near_mobile_bottom_edge() {
        let bounds = PopoverRect {
            left: 0.0,
            top: 150.0,
            right: 390.0,
            bottom: 786.0,
        };
        let anchor = PopoverRect {
            left: 32.0,
            top: 677.0,
            right: 252.0,
            bottom: 711.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, None);
        assert!(placement.upward);
        assert_eq!(placement.align, PopoverHorizontalAlign::Left);
        assert!((placement.max_height_px - 240.0).abs() < f64::EPSILON);
        assert!((placement.max_width_px - 290.0).abs() < f64::EPSILON);
        assert!((placement.min_width_px - 240.0).abs() < f64::EPSILON);
        let cls = placement.popover_class();
        assert!(cls.contains("top-auto"));
        assert!(cls.contains("bottom-[calc(100%+6px)]"));
        assert!(cls.contains("left-0"));
        assert!(cls.contains("right-auto"));
    }

    #[test]
    fn keeps_downward_right_aligned_with_room_on_desktop() {
        let bounds = PopoverRect {
            left: 266.0,
            top: 188.0,
            right: 1210.0,
            bottom: 824.0,
        };
        let anchor = PopoverRect {
            left: 684.0,
            top: 480.0,
            right: 904.0,
            bottom: 514.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, None);
        assert!(!placement.upward);
        assert_eq!(placement.align, PopoverHorizontalAlign::Right);
        assert!((placement.max_height_px - 240.0).abs() < f64::EPSILON);
        let cls = placement.popover_class();
        assert!(cls.contains("top-[calc(100%+6px)]"));
        assert!(cls.contains("right-0"));
        assert!(cls.contains("left-auto"));
    }

    #[test]
    fn stays_downward_when_measured_menu_fits_below() {
        let bounds = PopoverRect {
            left: 0.0,
            top: 100.0,
            right: 800.0,
            bottom: 700.0,
        };
        let anchor = PopoverRect {
            left: 300.0,
            top: 452.0,
            right: 520.0,
            bottom: 486.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, Some(100.0));
        assert!(!placement.upward);
        assert!((placement.max_height_px - 200.0).abs() < f64::EPSILON);
    }

    #[test]
    fn flips_upward_when_measured_menu_exceeds_space_below() {
        let bounds = PopoverRect {
            left: 0.0,
            top: 100.0,
            right: 800.0,
            bottom: 700.0,
        };
        let anchor = PopoverRect {
            left: 300.0,
            top: 572.0,
            right: 520.0,
            bottom: 606.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, Some(100.0));
        assert!(placement.upward);
        assert!((placement.max_height_px - 240.0).abs() < f64::EPSILON);
    }

    #[test]
    fn clamps_height_when_both_vertical_sides_are_tight() {
        let bounds = PopoverRect {
            left: 0.0,
            top: 100.0,
            right: 390.0,
            bottom: 360.0,
        };
        let anchor = PopoverRect {
            left: 20.0,
            top: 240.0,
            right: 240.0,
            bottom: 274.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, None);
        assert!(placement.upward);
        assert!((placement.max_height_px - 126.0).abs() < f64::EPSILON);
    }

    #[test]
    fn tight_spots_never_overflow_with_artificial_floors() {
        let bounds = PopoverRect {
            left: 0.0,
            top: 100.0,
            right: 110.0,
            bottom: 180.0,
        };
        let anchor = PopoverRect {
            left: 8.0,
            top: 120.0,
            right: 98.0,
            bottom: 140.0,
        };
        let placement = compute_popover_placement(anchor, bounds, MODEL_CONFIG, None);
        assert!(!placement.upward);
        assert!((placement.max_height_px - 26.0).abs() < f64::EPSILON);
        assert!((placement.max_width_px - 94.0).abs() < f64::EPSILON);
        assert!((placement.min_width_px - 94.0).abs() < f64::EPSILON);
    }

    #[test]
    fn flips_left_preferred_scope_picker_right_near_right_edge() {
        let config = PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 196.0,
            max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
            max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
        };
        let bounds = PopoverRect {
            left: 266.0,
            top: 188.0,
            right: 1210.0,
            bottom: 824.0,
        };
        let anchor = PopoverRect {
            left: 1090.0,
            top: 300.0,
            right: 1170.0,
            bottom: 322.0,
        };
        let placement = compute_popover_placement(anchor, bounds, config, None);
        assert!(!placement.upward);
        assert_eq!(placement.align, PopoverHorizontalAlign::Right);
    }

    #[test]
    fn inner_client_rect_subtracts_scrollbar_and_border_offsets() {
        let outer = PopoverRect {
            left: 266.0,
            top: 188.0,
            right: 1210.0,
            bottom: 824.0,
        };
        let inner = outer.inner_client_rect(1.0, 2.0, 929.0, 620.0);
        assert!((inner.left - 267.0).abs() < f64::EPSILON);
        assert!((inner.top - 190.0).abs() < f64::EPSILON);
        assert!((inner.right - 1196.0).abs() < f64::EPSILON);
        assert!((inner.bottom - 810.0).abs() < f64::EPSILON);
    }

    #[test]
    fn css_dimension_helpers_floor_and_clamp_min_width() {
        let placement = PopoverPlacement {
            upward: true,
            align: PopoverHorizontalAlign::Left,
            min_width_px: 204.6,
            max_width_px: 204.6,
            max_height_px: 182.8,
        };
        assert_eq!(placement.min_width_css(), "204px");
        assert_eq!(placement.max_width_css(), "204px");
        assert_eq!(placement.max_height_css(), "182px");
    }
}
