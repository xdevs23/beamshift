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
use web_sys::{Element, KeyboardEvent, MutationObserver, MutationObserverInit, ResizeObserver};

use crate::dom_events::is_editable_target;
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::manager) struct ThreadPaneSize {
    client_height: Option<i32>,
    scroll_height: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) struct ThreadPaneSizeChange {
    pub(in crate::manager) viewport_shrank: bool,
    pub(in crate::manager) content_resized: bool,
}

impl ThreadPaneSize {
    pub(in crate::manager) fn record(
        &mut self,
        client_height: i32,
        scroll_height: i32,
    ) -> ThreadPaneSizeChange {
        let previous = std::mem::replace(
            self,
            Self {
                client_height: Some(client_height),
                scroll_height: Some(scroll_height),
            },
        );
        ThreadPaneSizeChange {
            viewport_shrank: previous
                .client_height
                .is_some_and(|prev| client_height < prev),
            content_resized: previous
                .scroll_height
                .is_some_and(|prev| scroll_height != prev),
        }
    }
}

#[must_use]
pub(in crate::manager) fn scrolls_thread_with_key(event: &KeyboardEvent) -> bool {
    is_scroll_key(&event.key()) && !event.default_prevented() && !is_editable_target(event.target())
}

fn is_scroll_key(key: &str) -> bool {
    matches!(
        key,
        "PageUp" | "PageDown" | "ArrowUp" | "ArrowDown" | "Home" | "End" | " "
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::manager) struct ThreadAtSend {
    newest_block_id: i64,
    streaming_ids: Vec<String>,
    direct_scroll_seq: u64,
}

impl ThreadAtSend {
    #[must_use]
    pub(in crate::manager) fn capture(
        blocks: &[ManagerBlockDto],
        streaming_tails: &[ManagerStreamingTailDto],
        direct_scroll_seq: u64,
    ) -> Self {
        Self {
            newest_block_id: blocks.last().map_or(0, |block| block.id),
            streaming_ids: streaming_tails
                .iter()
                .map(|tail| tail.stream_id.clone())
                .collect(),
            direct_scroll_seq,
        }
    }

    #[must_use]
    pub(in crate::manager) fn await_sent_message(
        self,
        conversation_id: i64,
        direct_scroll_seq: u64,
    ) -> Option<SentMessageReveal> {
        (self.direct_scroll_seq == direct_scroll_seq).then_some(
            SentMessageReveal::AwaitingMessage {
                conversation_id,
                newest_block_id: self.newest_block_id,
                earlier_stream_ids: self.streaming_ids,
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::manager) enum SentMessageReveal {
    Idle,
    ScrollNow,
    AwaitingMessage {
        conversation_id: i64,
        newest_block_id: i64,
        earlier_stream_ids: Vec<String>,
    },
    AwaitingResponse {
        conversation_id: i64,
        message_block_id: i64,
        earlier_stream_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
                earlier_stream_ids,
            } => {
                let sent_block_id = blocks
                    .iter()
                    .find(|block| block.id > newest_block_id && is_user_authored(&block.payload))
                    .map(|block| block.id);
                match sent_block_id {
                    None => stay(Self::AwaitingMessage {
                        conversation_id,
                        newest_block_id,
                        earlier_stream_ids,
                    }),
                    Some(sent_id)
                        if has_response_after(
                            sent_id,
                            &earlier_stream_ids,
                            blocks,
                            streaming_tails,
                        ) =>
                    {
                        scroll(Self::Idle)
                    }
                    Some(message_block_id) => scroll(Self::AwaitingResponse {
                        conversation_id,
                        message_block_id,
                        earlier_stream_ids,
                    }),
                }
            }
            Self::AwaitingResponse {
                message_block_id,
                ref earlier_stream_ids,
                ..
            } => {
                if has_response_after(
                    message_block_id,
                    earlier_stream_ids,
                    blocks,
                    streaming_tails,
                ) {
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
    earlier_stream_ids: &[String],
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
) -> bool {
    streaming_tails
        .iter()
        .any(|tail| !earlier_stream_ids.contains(&tail.stream_id))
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
        } | ManagerBlockPayloadDto::SlashCommand { .. }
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
        RevealStep, SCROLL_PIN_THRESHOLD_PX, SentMessageReveal, ThreadAtSend, ThreadPaneSize,
        ThreadPaneSizeChange, is_scroll_key, is_scroll_pinned_to_bottom,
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

    fn tail(stream_id: &str) -> ManagerStreamingTailDto {
        ManagerStreamingTailDto {
            stream_id: stream_id.to_owned(),
            kind: ManagerStreamKind::Text,
            content: String::from("Hel"),
            updated_at: 1,
        }
    }

    fn awaiting_message(newest_block_id: i64, earlier_stream_ids: &[&str]) -> SentMessageReveal {
        SentMessageReveal::AwaitingMessage {
            conversation_id: 7,
            newest_block_id,
            earlier_stream_ids: earlier_stream_ids
                .iter()
                .copied()
                .map(str::to_owned)
                .collect(),
        }
    }

    fn awaiting_response(message_block_id: i64, earlier_stream_ids: &[&str]) -> SentMessageReveal {
        SentMessageReveal::AwaitingResponse {
            conversation_id: 7,
            message_block_id,
            earlier_stream_ids: earlier_stream_ids
                .iter()
                .copied()
                .map(str::to_owned)
                .collect(),
        }
    }

    fn stay(next: SentMessageReveal) -> RevealStep {
        RevealStep {
            next,
            scroll_to_bottom: false,
        }
    }

    fn scroll(next: SentMessageReveal) -> RevealStep {
        RevealStep {
            next,
            scroll_to_bottom: true,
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
        let armed = awaiting_message(2, &[]);
        assert_eq!(
            armed.clone().advance(Some(7), &earlier, &[]),
            stay(armed.clone())
        );

        let mut sent = earlier.to_vec();
        sent.push(text(3, ManagerRole::User));
        let waiting = awaiting_response(3, &[]);
        assert_eq!(armed.advance(Some(7), &sent, &[]), scroll(waiting.clone()));
        assert_eq!(
            waiting.clone().advance(Some(7), &sent, &[]),
            stay(waiting.clone())
        );
        assert_eq!(
            waiting.advance(Some(7), &sent, &[tail("s1")]),
            scroll(SentMessageReveal::Idle)
        );
        assert_eq!(
            SentMessageReveal::Idle.advance(Some(7), &sent, &[tail("s1")]),
            stay(SentMessageReveal::Idle)
        );
    }

    #[test]
    fn steered_message_is_revealed_amid_running_turn_output() {
        let armed = awaiting_message(2, &["running"]);
        let mut blocks = vec![
            text(1, ManagerRole::User),
            text(2, ManagerRole::Assistant),
            text(3, ManagerRole::Assistant),
        ];
        assert_eq!(
            armed.clone().advance(Some(7), &blocks, &[tail("running")]),
            stay(armed.clone())
        );

        blocks.push(text(4, ManagerRole::User));
        let waiting = awaiting_response(4, &["running"]);
        assert_eq!(
            armed.advance(Some(7), &blocks, &[tail("running")]),
            scroll(waiting.clone())
        );
        assert_eq!(
            waiting
                .clone()
                .advance(Some(7), &blocks, &[tail("running")]),
            stay(waiting.clone())
        );
        assert_eq!(
            waiting
                .clone()
                .advance(Some(7), &blocks, &[tail("running"), tail("reply")]),
            scroll(SentMessageReveal::Idle)
        );
        blocks.push(text(5, ManagerRole::Assistant));
        assert_eq!(
            waiting.advance(Some(7), &blocks, &[]),
            scroll(SentMessageReveal::Idle)
        );
    }

    #[test]
    fn sent_slash_command_is_revealed_like_a_sent_message() {
        let blocks = [ManagerBlockDto {
            id: 3,
            created_at: 3,
            payload: ManagerBlockPayloadDto::SlashCommand {
                name: String::from("compact"),
                args: String::new(),
                harness: String::from("pi"),
            },
        }];
        assert_eq!(
            awaiting_message(2, &[]).advance(Some(7), &blocks, &[]),
            scroll(awaiting_response(3, &[]))
        );
    }

    #[test]
    fn direct_scroll_after_send_cancels_the_late_reveal() {
        let at_send = ThreadAtSend::capture(
            &[text(1, ManagerRole::User), text(2, ManagerRole::Assistant)],
            &[tail("running")],
            4,
        );
        assert_eq!(at_send.clone().await_sent_message(7, 5), None);
        assert_eq!(
            at_send.await_sent_message(7, 4),
            Some(awaiting_message(2, &["running"]))
        );
    }

    #[test]
    fn sent_message_reveal_stops_when_another_conversation_is_active() {
        let armed = awaiting_message(0, &[]);
        let blocks = [text(9, ManagerRole::User)];
        assert_eq!(
            armed.clone().advance(Some(8), &blocks, &[]),
            stay(SentMessageReveal::Idle)
        );
        assert_eq!(armed.clone().advance(None, &[], &[]), stay(armed));
    }

    #[test]
    fn pane_size_reports_changes_only_against_the_same_thread() {
        let unchanged = ThreadPaneSizeChange {
            viewport_shrank: false,
            content_resized: false,
        };
        let mut size = ThreadPaneSize::default();
        assert_eq!(size.record(900, 5_000), unchanged);
        assert_eq!(size.record(900, 5_000), unchanged);
        assert_eq!(
            size.record(600, 5_200),
            ThreadPaneSizeChange {
                viewport_shrank: true,
                content_resized: true,
            }
        );
        assert_eq!(size.record(900, 5_200), unchanged);

        size = ThreadPaneSize::default();
        assert_eq!(size.record(500, 3_000), unchanged);
    }

    #[test]
    fn only_keys_that_move_the_viewport_count_as_scrolling() {
        for key in [
            "PageUp",
            "PageDown",
            "ArrowUp",
            "ArrowDown",
            "Home",
            "End",
            " ",
        ] {
            assert!(is_scroll_key(key), "{key}");
        }
        for key in ["Enter", "Tab", "ArrowLeft", "a", "Shift"] {
            assert!(!is_scroll_key(key), "{key}");
        }
    }
}
