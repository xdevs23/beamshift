// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_agent_protocol::HarnessTurnEvent;
use beamshift_harness::{DriverTurnEvent, TurnEventSink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReasoningMode {
    Summary,
    Raw,
}

struct ThinkingStreamState {
    buffer: String,
    mode: ReasoningMode,
    last_part_index: Option<i64>,
}

#[derive(Default)]
pub(crate) struct OpenStreams {
    text: BTreeMap<String, String>,
    thinking: BTreeMap<String, ThinkingStreamState>,
}

impl OpenStreams {
    pub(crate) fn push_text_delta(
        &mut self,
        turn_id: &str,
        item_id: String,
        delta: String,
        events: &dyn TurnEventSink,
    ) {
        if item_id.trim().is_empty() {
            return;
        }
        if !self.text.contains_key(&item_id) {
            let replaced = self.text.insert(item_id.clone(), String::new());
            debug_assert!(replaced.is_none());
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::TextStart {
                    stream_id: item_id.clone(),
                },
            );
        }
        if delta.is_empty() {
            return;
        }
        if let Some(buffer) = self.text.get_mut(&item_id) {
            buffer.push_str(&delta);
        }
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::TextDelta {
                stream_id: item_id,
                delta,
            },
        );
    }

    pub(crate) fn complete_text(
        &mut self,
        turn_id: &str,
        id: String,
        text: String,
        events: &dyn TurnEventSink,
    ) {
        if id.trim().is_empty() {
            return;
        }
        let prior = self.text.remove(&id);
        let final_content = if let Some(buffered) = prior {
            if text.is_empty() { buffered } else { text }
        } else {
            if text.is_empty() {
                return;
            }
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::TextStart {
                    stream_id: id.clone(),
                },
            );
            text
        };
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::TextEnd {
                stream_id: id,
                content: final_content,
            },
        );
    }

    pub(crate) fn push_thinking_delta(
        &mut self,
        turn_id: &str,
        item_id: String,
        mode: ReasoningMode,
        part_index: i64,
        delta: String,
        events: &dyn TurnEventSink,
    ) {
        if item_id.trim().is_empty() {
            return;
        }
        if let Some(existing) = self.thinking.get(&item_id)
            && existing.mode != mode
        {
            return;
        }
        if !self.thinking.contains_key(&item_id) {
            let replaced = self.thinking.insert(
                item_id.clone(),
                ThinkingStreamState {
                    buffer: String::new(),
                    mode,
                    last_part_index: None,
                },
            );
            debug_assert!(replaced.is_none());
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingStart {
                    stream_id: item_id.clone(),
                },
            );
        }
        if let Some(state) = self.thinking.get_mut(&item_id) {
            let needs_separator = state.last_part_index.is_some_and(|prev| prev != part_index)
                && !state.buffer.is_empty()
                && !delta.is_empty();
            if needs_separator {
                state.buffer.push_str("\n\n");
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::ThinkingDelta {
                        stream_id: item_id.clone(),
                        delta: "\n\n".to_owned(),
                    },
                );
            }
            if !delta.is_empty() {
                state.last_part_index = Some(part_index);
                state.buffer.push_str(&delta);
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::ThinkingDelta {
                        stream_id: item_id,
                        delta,
                    },
                );
            }
        }
    }

    pub(crate) fn complete_thinking(
        &mut self,
        turn_id: &str,
        id: String,
        summary: &[String],
        content: &[String],
        events: &dyn TurnEventSink,
    ) {
        if id.trim().is_empty() {
            return;
        }
        let prior = self.thinking.remove(&id);
        let summary_text = join_non_empty(summary);
        let raw_text = join_non_empty(content);
        let final_content = if let Some(state) = prior {
            match state.mode {
                ReasoningMode::Raw => {
                    if !raw_text.is_empty() {
                        raw_text
                    } else if !state.buffer.is_empty() {
                        state.buffer
                    } else {
                        summary_text
                    }
                }
                ReasoningMode::Summary => {
                    if !summary_text.is_empty() {
                        summary_text
                    } else if !state.buffer.is_empty() {
                        state.buffer
                    } else {
                        raw_text
                    }
                }
            }
        } else {
            let preferred_text = if summary_text.is_empty() {
                raw_text
            } else {
                summary_text
            };
            if preferred_text.is_empty() {
                return;
            }
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingStart {
                    stream_id: id.clone(),
                },
            );
            preferred_text
        };
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::ThinkingEnd {
                stream_id: id,
                content: final_content,
            },
        );
    }

    pub(crate) fn close_all(&mut self, turn_id: &str, events: &dyn TurnEventSink) {
        let open_thinking = std::mem::take(&mut self.thinking);
        for (stream_id, state) in open_thinking {
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingEnd {
                    stream_id,
                    content: state.buffer,
                },
            );
        }
        let open_text = std::mem::take(&mut self.text);
        for (stream_id, content) in open_text {
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::TextEnd { stream_id, content },
            );
        }
    }
}

fn join_non_empty(parts: &[String]) -> String {
    parts
        .iter()
        .map(String::as_str)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub(crate) fn emit_turn_event(events: &dyn TurnEventSink, turn_id: &str, event: HarnessTurnEvent) {
    events.emit(DriverTurnEvent {
        turn_id: turn_id.to_owned(),
        event,
    });
}
