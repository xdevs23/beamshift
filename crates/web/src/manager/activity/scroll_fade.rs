// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, ResizeObserver};

const SCROLL_END_TOLERANCE_PX: i32 = 4;
const SCROLL_OVERFLOW_THRESHOLD_PX: i32 = 2;

pub fn sync_scroll_fade(well: &Element, scroller: &Element) {
    let scroll_h = scroller.scroll_height();
    let client_h = scroller.client_height();
    let remaining = scroll_h - scroller.scroll_top() - client_h;
    let has_more =
        scroll_h > client_h + SCROLL_OVERFLOW_THRESHOLD_PX && remaining > SCROLL_END_TOLERANCE_PX;
    let value = if has_more { "true" } else { "false" };
    if let Err(err) = well.set_attribute("data-scroll-fade", value) {
        web_sys::console::warn_2(&"activity scroll fade sync failed".into(), &err);
    }
}

pub fn sync_scroll_fade_refs(well_ref: NodeRef<html::Div>, scroller_ref: NodeRef<html::Div>) {
    if let (Some(well), Some(scroller)) = (
        well_ref.try_get_untracked().flatten(),
        scroller_ref.try_get_untracked().flatten(),
    ) {
        let well_el: &Element = well.as_ref();
        let scroller_el: &Element = scroller.as_ref();
        sync_scroll_fade(well_el, scroller_el);
    }
}

pub fn install_scroll_fade_observer(
    well_ref: NodeRef<html::Div>,
    scroller_ref: NodeRef<html::Div>,
    track_content: impl Fn() + Copy + 'static,
) {
    let observer_slot =
        StoredValue::new_local(Option::<(ResizeObserver, Closure<dyn FnMut()>)>::None);

    let attach_observer = Effect::new(move |_| {
        let Some(scroller) = scroller_ref.get() else {
            return;
        };
        if observer_slot.with_value(Option::is_some) {
            return;
        }
        let callback = Closure::<dyn FnMut()>::new(move || {
            sync_scroll_fade_refs(well_ref, scroller_ref);
        });
        match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                let scroller_el: &Element = scroller.as_ref();
                observer.observe(scroller_el);
                if let Some(child) = scroller_el.first_element_child() {
                    observer.observe(&child);
                }
                observer_slot.set_value(Some((observer, callback)));
                sync_scroll_fade_refs(well_ref, scroller_ref);
            }
            Err(err) => {
                web_sys::console::warn_2(&"activity scroll fade observer failed".into(), &err);
            }
        }
    });

    let sync_on_content = Effect::new(move |_| {
        track_content();
        request_animation_frame(move || {
            sync_scroll_fade_refs(well_ref, scroller_ref);
        });
    });

    on_cleanup(move || {
        attach_observer.stop();
        sync_on_content.stop();
        observer_slot.update_value(|slot| {
            if let Some((observer, callback)) = slot.take() {
                observer.disconnect();
                drop(callback);
            }
        });
    });
}
