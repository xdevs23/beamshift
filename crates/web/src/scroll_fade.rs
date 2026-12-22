// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, MutationObserver, MutationObserverInit, ResizeObserver};

const SCROLL_END_TOLERANCE_PX: i32 = 4;
const SCROLL_OVERFLOW_THRESHOLD_PX: i32 = 2;

#[must_use]
pub(crate) const fn should_show_scroll_fade(
    scroll_height: i32,
    client_height: i32,
    scroll_top: i32,
) -> bool {
    let remaining = scroll_height
        .saturating_sub(scroll_top)
        .saturating_sub(client_height);
    scroll_height > client_height + SCROLL_OVERFLOW_THRESHOLD_PX
        && remaining > SCROLL_END_TOLERANCE_PX
}

pub fn sync_scroll_fade(well: &Element, scroller: &Element) {
    let has_more = should_show_scroll_fade(
        scroller.scroll_height(),
        scroller.client_height(),
        scroller.scroll_top(),
    );
    let value = if has_more { "true" } else { "false" };
    if let Err(err) = well.set_attribute("data-scroll-fade", value) {
        web_sys::console::warn_2(&"scroll fade sync failed".into(), &err);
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

fn observe_scroller_and_children(observer: &ResizeObserver, scroller: &Element) {
    observer.disconnect();
    observer.observe(scroller);
    let mut child = scroller.first_element_child();
    while let Some(el) = child {
        observer.observe(&el);
        child = el.next_element_sibling();
    }
}

struct ScrollFadeObservers {
    resize_observer: ResizeObserver,
    resize_callback: Closure<dyn FnMut()>,
    mutation_observer: Option<MutationObserver>,
    mutation_callback: Option<Closure<dyn FnMut()>>,
}

impl ScrollFadeObservers {
    fn reobserve_children(&self, scroller: &Element) {
        observe_scroller_and_children(&self.resize_observer, scroller);
    }

    fn disconnect(self) {
        self.resize_observer.disconnect();
        if let Some(observer) = self.mutation_observer {
            observer.disconnect();
        }
        drop(self.resize_callback);
        drop(self.mutation_callback);
    }
}

fn attach_child_mutation_observer(
    scroller_el: &Element,
    well_ref: NodeRef<html::Div>,
    scroller_ref: NodeRef<html::Div>,
    resize_observer: ResizeObserver,
) -> Option<(MutationObserver, Closure<dyn FnMut()>)> {
    let mutation_callback = Closure::<dyn FnMut()>::new(move || {
        if let Some(current_scroller) = scroller_ref.try_get_untracked().flatten() {
            observe_scroller_and_children(&resize_observer, current_scroller.as_ref());
        }
        sync_scroll_fade_refs(well_ref, scroller_ref);
    });
    match MutationObserver::new(mutation_callback.as_ref().unchecked_ref()) {
        Ok(observer) => {
            let init = MutationObserverInit::new();
            init.set_child_list(true);
            match observer.observe_with_options(scroller_el, &init) {
                Ok(()) => Some((observer, mutation_callback)),
                Err(err) => {
                    web_sys::console::warn_2(&"scroll fade mutation observer failed".into(), &err);
                    drop(mutation_callback);
                    None
                }
            }
        }
        Err(err) => {
            web_sys::console::warn_2(&"scroll fade mutation observer failed".into(), &err);
            drop(mutation_callback);
            None
        }
    }
}

pub fn install_scroll_fade_observer(
    well_ref: NodeRef<html::Div>,
    scroller_ref: NodeRef<html::Div>,
    track_content: impl Fn() + Copy + 'static,
) {
    let observer_slot = StoredValue::new_local(Option::<ScrollFadeObservers>::None);

    let attach_observer = Effect::new(move |_| {
        observer_slot.update_value(|slot| {
            if let Some(previous) = slot.take() {
                previous.disconnect();
            }
        });
        let Some(scroller) = scroller_ref.get() else {
            return;
        };
        let resize_callback = Closure::<dyn FnMut()>::new(move || {
            sync_scroll_fade_refs(well_ref, scroller_ref);
        });
        match ResizeObserver::new(resize_callback.as_ref().unchecked_ref()) {
            Ok(resize_observer) => {
                let scroller_el: &Element = scroller.as_ref();
                observe_scroller_and_children(&resize_observer, scroller_el);
                let (mutation_observer, mutation_callback) = match attach_child_mutation_observer(
                    scroller_el,
                    well_ref,
                    scroller_ref,
                    resize_observer.clone(),
                ) {
                    Some((observer, callback)) => (Some(observer), Some(callback)),
                    None => (None, None),
                };
                observer_slot.set_value(Some(ScrollFadeObservers {
                    resize_observer,
                    resize_callback,
                    mutation_observer,
                    mutation_callback,
                }));
                sync_scroll_fade_refs(well_ref, scroller_ref);
            }
            Err(err) => {
                web_sys::console::warn_2(&"scroll fade observer failed".into(), &err);
            }
        }
    });

    let sync_on_content = Effect::new(move |_| {
        track_content();
        request_animation_frame(move || {
            let observer_alive = observer_slot
                .try_with_value(|slot| {
                    if let Some(observers) = slot.as_ref()
                        && observers.mutation_observer.is_none()
                        && let Some(scroller) = scroller_ref.try_get_untracked().flatten()
                    {
                        observers.reobserve_children(scroller.as_ref());
                    }
                })
                .is_some();
            if observer_alive {
                sync_scroll_fade_refs(well_ref, scroller_ref);
            }
        });
    });

    on_cleanup(move || {
        attach_observer.stop();
        sync_on_content.stop();
        observer_slot.update_value(|slot| {
            if let Some(observers) = slot.take() {
                observers.disconnect();
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::should_show_scroll_fade;

    #[test]
    fn hides_fade_when_content_fits_or_is_scrolled_to_end() {
        assert!(!should_show_scroll_fade(200, 200, 0));
        assert!(!should_show_scroll_fade(202, 200, 0));
        assert!(!should_show_scroll_fade(400, 200, 196));
        assert!(!should_show_scroll_fade(400, 200, 200));
    }

    #[test]
    fn shows_fade_when_overflow_exceeds_end_tolerance() {
        assert!(should_show_scroll_fade(210, 200, 0));
        assert!(should_show_scroll_fade(400, 200, 0));
        assert!(should_show_scroll_fade(400, 200, 195));
    }
}
