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

const AT_BOTTOM_FOLLOW_PX: i32 = 8;
const JUMP_BUTTON_THRESHOLD_PX: i32 = 64;
const SCROLL_ROUNDING_PX: i32 = 1;
const THREAD_TURNS_SELECTOR: &str = "[data-thread-turns]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) struct ThreadViewport {
    scroll_top: i32,
    scroll_height: i32,
    client_height: i32,
}

impl ThreadViewport {
    #[must_use]
    pub(in crate::manager) fn measure(el: &Element) -> Self {
        Self {
            scroll_top: el.scroll_top(),
            scroll_height: el.scroll_height(),
            client_height: el.client_height(),
        }
    }

    const fn distance_from_bottom(self) -> i32 {
        max_scroll_top(self.scroll_height, self.client_height).saturating_sub(self.scroll_top)
    }

    fn scroll_top_without_overscroll(self) -> i32 {
        self.scroll_top
            .min(max_scroll_top(self.scroll_height, self.client_height))
    }

    #[must_use]
    pub(in crate::manager) const fn is_at_bottom(self) -> bool {
        self.distance_from_bottom() <= AT_BOTTOM_FOLLOW_PX
    }

    #[must_use]
    pub(in crate::manager) const fn needs_jump_button(self) -> bool {
        self.distance_from_bottom() > JUMP_BUTTON_THRESHOLD_PX
    }
}

pub(in crate::manager) fn scroll_element_to_bottom(el: &Element) {
    el.set_scroll_top(max_scroll_top(el.scroll_height(), el.client_height()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) struct FollowStep {
    pub(in crate::manager) is_following: bool,
    pub(in crate::manager) scroll_to_bottom: bool,
    pub(in crate::manager) content_resized: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::manager) struct BottomFollowTracker {
    last_seen: Option<ThreadViewport>,
}

impl BottomFollowTracker {
    pub(in crate::manager) const fn record_without_following(&mut self, now: ThreadViewport) {
        self.last_seen = Some(now);
    }

    pub(in crate::manager) fn observe(
        &mut self,
        now: ThreadViewport,
        was_following: bool,
        is_dragging: bool,
    ) -> FollowStep {
        let previous = self.last_seen.replace(now);
        let moved_up = previous.is_some_and(|before| {
            now.scroll_top_without_overscroll() + SCROLL_ROUNDING_PX
                < before.scroll_top_without_overscroll()
        });
        let content_resized =
            previous.is_some_and(|before| before.scroll_height != now.scroll_height);
        let viewport_resized =
            previous.is_some_and(|before| before.client_height != now.client_height);
        let keeps_following = was_following && !moved_up;
        let was_left_behind = content_resized || viewport_resized || !now.is_at_bottom();
        FollowStep {
            is_following: keeps_following || now.is_at_bottom(),
            scroll_to_bottom: keeps_following
                && !is_dragging
                && was_left_behind
                && now.distance_from_bottom() > 0,
            content_resized,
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
            let before_scroll_top = self.scroller.scroll_top();
            self.scroller.scroll_by_with_x_and_y(0.0, growth_px);
            let after_scroll_top = self.scroller.scroll_top();
            return f64::from(after_scroll_top - before_scroll_top);
        }
        0.0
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
        BottomFollowTracker, FollowStep, RevealStep, SentMessageReveal, ThreadAtSend,
        ThreadViewport, is_scroll_key,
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

    const CLIENT_HEIGHT: i32 = 1_000;

    fn viewport(scroll_height: i32, distance_from_bottom: i32) -> ThreadViewport {
        ThreadViewport {
            scroll_top: scroll_height - CLIENT_HEIGHT - distance_from_bottom,
            scroll_height,
            client_height: CLIENT_HEIGHT,
        }
    }

    fn tracker_at(now: ThreadViewport) -> BottomFollowTracker {
        let mut tracker = BottomFollowTracker::default();
        tracker.record_without_following(now);
        tracker
    }

    const FOLLOWED_GROWTH: FollowStep = FollowStep {
        is_following: true,
        scroll_to_bottom: true,
        content_resized: true,
    };

    #[test]
    fn copy_icon_distance_neither_follows_nor_shows_the_jump_button() {
        let end = viewport(5_000, 0);
        assert!(end.is_at_bottom() && !end.needs_jump_button());
        let near_copy_icon = viewport(5_000, 40);
        assert!(!near_copy_icon.is_at_bottom() && !near_copy_icon.needs_jump_button());
        let reading_history = viewport(5_000, 400);
        assert!(!reading_history.is_at_bottom() && reading_history.needs_jump_button());
        let overscrolled = viewport(5_000, -30);
        assert!(overscrolled.is_at_bottom() && !overscrolled.needs_jump_button());
        let short_thread = ThreadViewport {
            scroll_top: 0,
            scroll_height: 600,
            client_height: CLIENT_HEIGHT,
        };
        assert!(short_thread.is_at_bottom() && !short_thread.needs_jump_button());
    }

    #[test]
    fn thread_resting_at_its_end_follows_every_growth() {
        let mut tracker = tracker_at(viewport(5_000, 0));
        for (scroll_height, growth) in [(5_024, 24), (5_030, 6), (5_430, 400)] {
            assert_eq!(
                tracker.observe(viewport(scroll_height, growth), true, false),
                FOLLOWED_GROWTH
            );
            assert_eq!(
                tracker.observe(viewport(scroll_height, 0), true, false),
                FollowStep {
                    is_following: true,
                    scroll_to_bottom: false,
                    content_resized: false,
                }
            );
        }
    }

    #[test]
    fn shrinking_viewport_keeps_only_a_following_thread_at_its_end() {
        let keyboard_opened = |distance: i32| ThreadViewport {
            client_height: CLIENT_HEIGHT - 300,
            ..viewport(5_000, distance)
        };
        let at_end = tracker_at(viewport(5_000, 0)).observe(keyboard_opened(0), true, false);
        assert!(at_end.scroll_to_bottom);
        let near_copy_icon =
            tracker_at(viewport(5_000, 40)).observe(keyboard_opened(40), false, false);
        assert!(!near_copy_icon.scroll_to_bottom && !near_copy_icon.is_following);
    }

    #[test]
    fn scrolled_up_thread_is_never_moved_by_growth() {
        for distance in [9, 40, 2_000] {
            let mut tracker = tracker_at(viewport(5_000, distance));
            let step = tracker.observe(viewport(5_300, distance + 300), false, false);
            assert!(
                !step.scroll_to_bottom && !step.is_following,
                "{distance} px from the end"
            );
        }
    }

    #[test]
    fn scrolling_up_wins_over_growth_in_the_same_frame() {
        let mut tracker = tracker_at(viewport(5_000, 0));
        let step = tracker.observe(viewport(5_100, 130), true, false);
        assert_eq!(
            step,
            FollowStep {
                is_following: false,
                scroll_to_bottom: false,
                content_resized: true,
            }
        );
    }

    #[test]
    fn scroll_without_resize_near_the_end_is_not_pulled_back() {
        let mut tracker = tracker_at(viewport(5_000, 0));
        for distance in [3, 6, 40] {
            assert!(
                !tracker
                    .observe(viewport(5_000, distance), true, false)
                    .scroll_to_bottom
            );
        }
        assert!(
            !tracker
                .observe(viewport(5_000, 40), false, false)
                .is_following
        );
        assert!(
            tracker
                .observe(viewport(5_000, 5), false, false)
                .is_following
        );
    }

    #[test]
    fn growth_during_a_drag_is_followed_after_the_release() {
        let mut tracker = tracker_at(viewport(5_000, 0));
        let held = tracker.observe(viewport(5_200, 200), true, true);
        assert!(held.is_following && !held.scroll_to_bottom);
        assert!(
            tracker
                .observe(viewport(5_200, 200), true, false)
                .scroll_to_bottom
        );
    }

    #[test]
    fn overscroll_bounce_at_the_end_keeps_following_growth() {
        let mut tracker = tracker_at(viewport(5_000, -40));
        assert_eq!(
            tracker.observe(viewport(5_060, 60), true, false),
            FOLLOWED_GROWTH
        );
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
