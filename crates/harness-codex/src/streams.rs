// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_agent_protocol::HarnessTurnEvent;
use beamshift_harness::{DriverTurnEvent, TurnEventSink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReasoningMode {
    Summary,
    Raw,
}

struct OpenTextStream {
    stream_id: String,
    buffer: String,
}

struct ThinkingStreamState {
    stream_id: String,
    buffer: String,
    mode: ReasoningMode,
    last_part_index: Option<i64>,
}

struct FlushedThinkingPrefix {
    text: String,
    mode: ReasoningMode,
}

#[derive(Default)]
pub(crate) struct OpenStreams {
    steer_epoch: u64,
    text: BTreeMap<String, OpenTextStream>,
    flushed_text_prefixes: BTreeMap<String, String>,
    thinking: BTreeMap<String, ThinkingStreamState>,
    flushed_thinking_prefixes: BTreeMap<String, FlushedThinkingPrefix>,
}

impl OpenStreams {
    fn make_stream_id(&self, item_id: &str) -> String {
        if self.steer_epoch == 0 {
            item_id.to_owned()
        } else {
            format!("{item_id}-s{}", self.steer_epoch)
        }
    }

    pub(crate) fn push_text_delta(
        &mut self,
        turn_id: &str,
        item_id: &str,
        delta: String,
        events: &dyn TurnEventSink,
    ) {
        if item_id.trim().is_empty() {
            return;
        }
        if !self.text.contains_key(item_id) {
            let stream_id = self.make_stream_id(item_id);
            let replaced = self.text.insert(
                item_id.to_owned(),
                OpenTextStream {
                    stream_id: stream_id.clone(),
                    buffer: String::new(),
                },
            );
            debug_assert!(replaced.is_none());
            emit_turn_event(events, turn_id, HarnessTurnEvent::TextStart { stream_id });
        }
        if delta.is_empty() {
            return;
        }
        let stream_id = if let Some(open) = self.text.get_mut(item_id) {
            open.buffer.push_str(&delta);
            open.stream_id.clone()
        } else {
            return;
        };
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::TextDelta { stream_id, delta },
        );
    }

    pub(crate) fn complete_text(
        &mut self,
        turn_id: &str,
        id: &str,
        text: String,
        events: &dyn TurnEventSink,
    ) {
        if id.trim().is_empty() {
            return;
        }
        let prior = self.text.remove(id);
        let flushed_prefix = self.flushed_text_prefixes.remove(id);
        let (stream_id, final_content) = if let Some(prefix) = flushed_prefix {
            let stripped = text.strip_prefix(&prefix);
            if let Some(open) = prior {
                let content = match stripped {
                    Some(rem) if !rem.is_empty() => rem.to_owned(),
                    _ => open.buffer,
                };
                (open.stream_id, content)
            } else if let Some(rem) = stripped
                && !rem.is_empty()
            {
                let stream_id = self.make_stream_id(id);
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::TextStart {
                        stream_id: stream_id.clone(),
                    },
                );
                (stream_id, rem.to_owned())
            } else {
                return;
            }
        } else if let Some(open) = prior {
            let content = if text.is_empty() { open.buffer } else { text };
            (open.stream_id, content)
        } else {
            if text.is_empty() {
                return;
            }
            let stream_id = self.make_stream_id(id);
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::TextStart {
                    stream_id: stream_id.clone(),
                },
            );
            (stream_id, text)
        };
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::TextEnd {
                stream_id,
                content: final_content,
            },
        );
    }

    pub(crate) fn push_thinking_delta(
        &mut self,
        turn_id: &str,
        item_id: &str,
        mode: ReasoningMode,
        part_index: i64,
        delta: String,
        events: &dyn TurnEventSink,
    ) {
        if item_id.trim().is_empty() {
            return;
        }
        if let Some(existing) = self.thinking.get(item_id)
            && existing.mode != mode
        {
            return;
        }
        if let Some(flushed) = self.flushed_thinking_prefixes.get(item_id)
            && flushed.mode != mode
        {
            return;
        }
        if !self.thinking.contains_key(item_id) {
            let stream_id = self.make_stream_id(item_id);
            let replaced = self.thinking.insert(
                item_id.to_owned(),
                ThinkingStreamState {
                    stream_id: stream_id.clone(),
                    buffer: String::new(),
                    mode,
                    last_part_index: None,
                },
            );
            debug_assert!(replaced.is_none());
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingStart { stream_id },
            );
        }
        if let Some(state) = self.thinking.get_mut(item_id) {
            let needs_separator = state.last_part_index.is_some_and(|prev| prev != part_index)
                && !state.buffer.is_empty()
                && !delta.is_empty();
            if needs_separator {
                state.buffer.push_str("\n\n");
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::ThinkingDelta {
                        stream_id: state.stream_id.clone(),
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
                        stream_id: state.stream_id.clone(),
                        delta,
                    },
                );
            }
        }
    }

    pub(crate) fn complete_thinking(
        &mut self,
        turn_id: &str,
        id: &str,
        summary: &[String],
        content: &[String],
        events: &dyn TurnEventSink,
    ) {
        if id.trim().is_empty() {
            return;
        }
        let prior = self.thinking.remove(id);
        let flushed_prefix = self.flushed_thinking_prefixes.remove(id);
        let summary_text = join_non_empty(summary);
        let raw_text = join_non_empty(content);
        let (stream_id, final_content) = if let Some(prefix) = flushed_prefix {
            let full_candidate = match prefix.mode {
                ReasoningMode::Raw => {
                    if raw_text.is_empty() {
                        summary_text
                    } else {
                        raw_text
                    }
                }
                ReasoningMode::Summary => {
                    if summary_text.is_empty() {
                        raw_text
                    } else {
                        summary_text
                    }
                }
            };
            let stripped = strip_flushed_thinking_prefix(&full_candidate, &prefix.text);
            if let Some(state) = prior {
                let text = match stripped {
                    Some(rem) if !rem.trim().is_empty() => rem.to_owned(),
                    _ => state.buffer,
                };
                (state.stream_id, text)
            } else if let Some(rem) = stripped
                && !rem.trim().is_empty()
            {
                let stream_id = self.make_stream_id(id);
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::ThinkingStart {
                        stream_id: stream_id.clone(),
                    },
                );
                (stream_id, rem.to_owned())
            } else {
                return;
            }
        } else if let Some(state) = prior {
            let text = match state.mode {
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
            };
            (state.stream_id, text)
        } else {
            let preferred_text = if summary_text.is_empty() {
                raw_text
            } else {
                summary_text
            };
            if preferred_text.is_empty() {
                return;
            }
            let stream_id = self.make_stream_id(id);
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingStart {
                    stream_id: stream_id.clone(),
                },
            );
            (stream_id, preferred_text)
        };
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::ThinkingEnd {
                stream_id,
                content: final_content,
            },
        );
    }

    pub(crate) fn flush_for_steer(&mut self, turn_id: &str, events: &dyn TurnEventSink) {
        let thinking_ids: Vec<String> = self
            .thinking
            .iter()
            .filter(|&(_, state)| !state.buffer.trim().is_empty())
            .map(|(item_id, _)| item_id.clone())
            .collect();
        for item_id in thinking_ids {
            if let Some(state) = self.thinking.remove(&item_id) {
                let entry = self
                    .flushed_thinking_prefixes
                    .entry(item_id)
                    .or_insert_with(|| FlushedThinkingPrefix {
                        text: String::new(),
                        mode: state.mode,
                    });
                entry.text.push_str(&state.buffer);
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::ThinkingEnd {
                        stream_id: state.stream_id,
                        content: state.buffer,
                    },
                );
            }
        }
        let text_ids: Vec<String> = self
            .text
            .iter()
            .filter(|&(_, open)| !open.buffer.is_empty())
            .map(|(item_id, _)| item_id.clone())
            .collect();
        for item_id in text_ids {
            if let Some(open) = self.text.remove(&item_id) {
                self.flushed_text_prefixes
                    .entry(item_id)
                    .or_default()
                    .push_str(&open.buffer);
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::TextEnd {
                        stream_id: open.stream_id,
                        content: open.buffer,
                    },
                );
            }
        }
        self.steer_epoch = self.steer_epoch.saturating_add(1);
    }

    pub(crate) fn close_all(&mut self, turn_id: &str, events: &dyn TurnEventSink) {
        let open_thinking = std::mem::take(&mut self.thinking);
        for (_, state) in open_thinking {
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: state.stream_id,
                    content: state.buffer,
                },
            );
        }
        let open_text = std::mem::take(&mut self.text);
        for (_, open) in open_text {
            emit_turn_event(
                events,
                turn_id,
                HarnessTurnEvent::TextEnd {
                    stream_id: open.stream_id,
                    content: open.buffer,
                },
            );
        }
        self.flushed_thinking_prefixes.clear();
        self.flushed_text_prefixes.clear();
    }
}

fn strip_flushed_thinking_prefix<'a>(full: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = full.strip_prefix(prefix)?;
    Some(rest.strip_prefix("\n\n").unwrap_or(rest))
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
