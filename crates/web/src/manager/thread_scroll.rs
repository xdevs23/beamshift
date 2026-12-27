// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use beamshift_contracts::{
    ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole, ManagerStreamingTailDto,
};
use leptos::html::Div;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, MutationObserver, MutationObserverInit, ResizeObserver};

use crate::scroll_restore::max_scroll_top;

const SCROLL_PIN_THRESHOLD_PX: i32 = 48;
const THREAD_TURNS_SELECTOR: &str = "[data-thread-turns]";

#[must_use]
pub(in crate::manager) const fn is_scroll_pinned_to_bottom(
    scroll_top: i32,
    scroll_height: i32,
    client_height: i32,
) -> bool {
    max_scroll_top(scroll_height, client_height).saturating_sub(scroll_top)
        <= SCROLL_PIN_THRESHOLD_PX
}

#[must_use]
pub(in crate::manager) fn is_element_pinned_to_bottom(el: &Element) -> bool {
    is_scroll_pinned_to_bottom(el.scroll_top(), el.scroll_height(), el.client_height())
}

pub(in crate::manager) fn scroll_element_to_bottom(el: &Element) {
    el.set_scroll_top(max_scroll_top(el.scroll_height(), el.client_height()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) enum SentMessageReveal {
    Idle,
    ScrollNow,
    AwaitingMessage {
        conversation_id: i64,
        newest_block_id: i64,
    },
    AwaitingResponse {
        conversation_id: i64,
        message_block_id: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) struct RevealStep {
    pub(in crate::manager) next: SentMessageReveal,
    pub(in crate::manager) scroll_to_bottom: bool,
}

impl SentMessageReveal {
    #[must_use]
    pub(in crate::manager) fn advance(
        self,
        active_conversation_id: Option<i64>,
        blocks: &[ManagerBlockDto],
        streaming_tails: &[ManagerStreamingTailDto],
    ) -> RevealStep {
        let stay = |next| RevealStep {
            next,
            scroll_to_bottom: false,
        };
        let scroll = |next| RevealStep {
            next,
            scroll_to_bottom: true,
        };
        match self {
            Self::Idle => stay(Self::Idle),
            Self::ScrollNow => scroll(Self::Idle),
            Self::AwaitingMessage {
                conversation_id, ..
            }
            | Self::AwaitingResponse {
                conversation_id, ..
            } if active_conversation_id.is_some_and(|active| active != conversation_id) => {
                stay(Self::Idle)
            }
            Self::AwaitingMessage {
                conversation_id,
                newest_block_id,
            } => match blocks.iter().find(|block| block.id > newest_block_id) {
                None => stay(self),
                Some(sent) if has_response_after(sent.id, blocks, streaming_tails) => {
                    scroll(Self::Idle)
                }
                Some(sent) => scroll(Self::AwaitingResponse {
                    conversation_id,
                    message_block_id: sent.id,
                }),
            },
            Self::AwaitingResponse {
                message_block_id, ..
            } => {
                if has_response_after(message_block_id, blocks, streaming_tails) {
                    scroll(Self::Idle)
                } else {
                    stay(self)
                }
            }
        }
    }
}

fn has_response_after(
    message_block_id: i64,
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
) -> bool {
    !streaming_tails.is_empty()
        || blocks
            .iter()
            .any(|block| block.id > message_block_id && !is_user_authored(&block.payload))
}

const fn is_user_authored(payload: &ManagerBlockPayloadDto) -> bool {
    matches!(
        payload,
        ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            ..
        } | ManagerBlockPayloadDto::Attachment {
            role: ManagerRole::User,
            ..
        }
    )
}

struct AnchoredTurn {
    element: Element,
    offset_px: f64,
}

struct ViewportAnchor {
    scroller: Element,
    content: Element,
    turns: Vec<AnchoredTurn>,
    scroll_height: i32,
}

impl ViewportAnchor {
    fn capture(scroller: Element) -> Option<Self> {
        let content = scroller.first_element_child()?;
        let viewport_top = scroller.get_bounding_client_rect().top();
        let content_top = content.get_bounding_client_rect().top();
        let mut turns = Vec::new();
        let mut next = scroller
            .query_selector(THREAD_TURNS_SELECTOR)
            .ok()
            .flatten()
            .and_then(|list| list.first_element_child());
        while let Some(element) = next {
            next = element.next_element_sibling();
            let rect = element.get_bounding_client_rect();
            if rect.bottom() > viewport_top {
                turns.push(AnchoredTurn {
                    offset_px: rect.top() - content_top,
                    element,
                });
            }
        }
        let scroll_height = scroller.scroll_height();
        Some(Self {
            scroller,
            content,
            turns,
            scroll_height,
        })
    }

    fn take_growth_above_px(&mut self) -> f64 {
        let content_top = self.content.get_bounding_client_rect().top();
        let mut growth_above = None;
        self.turns.retain_mut(|turn| {
            if !turn.element.is_connected() {
                return false;
            }
            let offset_px = turn.element.get_bounding_client_rect().top() - content_top;
            if growth_above.is_none() {
                growth_above = Some(offset_px - turn.offset_px);
            }
            turn.offset_px = offset_px;
            true
        });
        let scroll_height = self.scroller.scroll_height();
        let total_growth = f64::from(scroll_height - self.scroll_height);
        self.scroll_height = scroll_height;
        growth_above.unwrap_or(total_growth)
    }

    fn compensate(&mut self) -> f64 {
        let growth_px = self.take_growth_above_px();
        if growth_px.abs() > 0.0 {
            self.scroller.scroll_by_with_x_and_y(0.0, growth_px);
        }
        growth_px
    }
}

pub(in crate::manager) struct PrependHold {
    compensate: Rc<dyn Fn()>,
    observer: Option<(MutationObserver, Closure<dyn FnMut()>)>,
}

impl PrependHold {
    pub(in crate::manager) fn begin(
        scroller: &Element,
        is_current: impl Fn() -> bool + 'static,
        on_growth: impl Fn(f64) + 'static,
    ) -> Option<Self> {
        let anchor = RefCell::new(ViewportAnchor::capture(scroller.clone())?);
        let compensate: Rc<dyn Fn()> = Rc::new(move || {
            if is_current() {
                on_growth(anchor.borrow_mut().compensate());
            }
        });
        let on_mutation = Rc::clone(&compensate);
        let callback = Closure::<dyn FnMut()>::new(move || on_mutation());
        let init = MutationObserverInit::new();
        init.set_child_list(true);
        init.set_subtree(true);
        let observer =
            MutationObserver::new(callback.as_ref().unchecked_ref()).and_then(|observer| {
                observer.observe_with_options(scroller, &init)?;
                Ok(observer)
            });
        let observer = match observer {
            Ok(observer) => Some((observer, callback)),
            Err(err) => {
                web_sys::console::warn_2(&"older page observer failed".into(), &err);
                None
            }
        };
        Some(Self {
            compensate,
            observer,
        })
    }

    pub(in crate::manager) fn release_after_next_frame(self, on_released: impl FnOnce() + 'static) {
        (self.compensate)();
        request_animation_frame(move || {
            (self.compensate)();
            drop(self);
            on_released();
        });
    }
}

impl Drop for PrependHold {
    fn drop(&mut self) {
        if let Some((observer, callback)) = self.observer.take() {
            observer.disconnect();
            drop(callback);
        }
    }
}

struct ThreadResizeObserver {
    observer: ResizeObserver,
    callback: Closure<dyn FnMut()>,
}

impl ThreadResizeObserver {
    fn observe(scroller: &Element, on_resize: impl Fn() + 'static) -> Option<Self> {
        let callback = Closure::<dyn FnMut()>::new(on_resize);
        match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(scroller);
                if let Some(content) = scroller.first_element_child() {
                    observer.observe(&content);
                }
                Some(Self { observer, callback })
            }
            Err(err) => {
                web_sys::console::warn_2(&"thread resize observer failed".into(), &err);
                None
            }
        }
    }

    fn disconnect(self) {
        self.observer.disconnect();
        drop(self.callback);
    }
}

pub(in crate::manager) fn observe_thread_resize(
    scroll_ref: NodeRef<Div>,
    on_resize: impl Fn() + Copy + 'static,
) {
    let slot = StoredValue::new_local(Option::<ThreadResizeObserver>::None);
    let replace = move |next: Option<ThreadResizeObserver>| {
        if let Some(previous) = slot
            .try_update_value(|current| std::mem::replace(current, next))
            .flatten()
        {
            previous.disconnect();
        }
    };
    let attach = Effect::new(move |_| {
        replace(
            scroll_ref
                .get()
                .and_then(|scroller| ThreadResizeObserver::observe(scroller.as_ref(), on_resize)),
        );
    });
    on_cleanup(move || {
        attach.stop();
        replace(None);
    });
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole, ManagerStreamKind,
        ManagerStreamingTailDto,
    };

    use super::{
        RevealStep, SCROLL_PIN_THRESHOLD_PX, SentMessageReveal, is_scroll_pinned_to_bottom,
    };

    fn text(id: i64, role: ManagerRole) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Text {
                role,
                content: String::from("text"),
                queued_from: None,
            },
        }
    }

    fn tail() -> ManagerStreamingTailDto {
        ManagerStreamingTailDto {
            stream_id: String::from("s1"),
            kind: ManagerStreamKind::Text,
            content: String::from("Hel"),
            updated_at: 1,
        }
    }

    #[test]
    fn pinned_state_uses_distance_from_bottom() {
        let (scroll_height, client_height) = (5000, 1000);
        let bottom = scroll_height - client_height;
        let pinned = |top| is_scroll_pinned_to_bottom(top, scroll_height, client_height);
        assert!(pinned(bottom));
        assert!(pinned(bottom - SCROLL_PIN_THRESHOLD_PX));
        assert!(!pinned(bottom - SCROLL_PIN_THRESHOLD_PX - 1));
        assert!(!pinned(0));
        assert!(pinned(bottom + 40));
        assert!(is_scroll_pinned_to_bottom(0, 600, 1000));
    }

    #[test]
    fn sent_message_scrolls_once_for_message_and_once_for_response_start() {
        let earlier = [text(1, ManagerRole::User), text(2, ManagerRole::Assistant)];
        let armed = SentMessageReveal::AwaitingMessage {
            conversation_id: 7,
            newest_block_id: 2,
        };
        assert_eq!(
            armed.advance(Some(7), &earlier, &[]),
            RevealStep {
                next: armed,
                scroll_to_bottom: false,
            }
        );

        let mut sent = earlier.to_vec();
        sent.push(text(3, ManagerRole::User));
        let awaiting_response = SentMessageReveal::AwaitingResponse {
            conversation_id: 7,
            message_block_id: 3,
        };
        assert_eq!(
            armed.advance(Some(7), &sent, &[]),
            RevealStep {
                next: awaiting_response,
                scroll_to_bottom: true,
            }
        );
        assert_eq!(
            awaiting_response.advance(Some(7), &sent, &[]),
            RevealStep {
                next: awaiting_response,
                scroll_to_bottom: false,
            }
        );
        assert_eq!(
            awaiting_response.advance(Some(7), &sent, &[tail()]),
            RevealStep {
                next: SentMessageReveal::Idle,
                scroll_to_bottom: true,
            }
        );
        assert_eq!(
            SentMessageReveal::Idle.advance(Some(7), &sent, &[tail()]),
            RevealStep {
                next: SentMessageReveal::Idle,
                scroll_to_bottom: false,
            }
        );
    }

    #[test]
    fn sent_message_reveal_stops_when_another_conversation_is_active() {
        let armed = SentMessageReveal::AwaitingMessage {
            conversation_id: 7,
            newest_block_id: 0,
        };
        let blocks = [text(9, ManagerRole::User)];
        assert_eq!(
            armed.advance(Some(8), &blocks, &[]),
            RevealStep {
                next: SentMessageReveal::Idle,
                scroll_to_bottom: false,
            }
        );
        assert_eq!(
            armed.advance(None, &[], &[]),
            RevealStep {
                next: armed,
                scroll_to_bottom: false,
            }
        );
    }
}
