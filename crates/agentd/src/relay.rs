// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentErrorCode, AgentdToHost, HarnessTurnEvent,
    LiveSessionSnapshot, LiveTurnSnapshot, SessionKey, TurnOrigin,
};
use beamshift_contracts::{HarnessId, SlashCommandDescriptor};
use beamshift_harness::{DriverError, DriverTurnEvent};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

struct TurnReplayBuffer {
    turn_id: String,
    origin: TurnOrigin,
    next_seq: u64,
    completed: bool,
    awaiting_resume: bool,
    forwarded_through_seq: u64,
    events: VecDeque<(u64, HarnessTurnEvent)>,
}

impl TurnReplayBuffer {
    fn new(turn_id: String, origin: TurnOrigin, awaiting_resume: bool) -> Self {
        Self {
            turn_id,
            origin,
            next_seq: 1,
            completed: false,
            awaiting_resume,
            forwarded_through_seq: 0,
            events: VecDeque::new(),
        }
    }

    fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    fn first_available_seq(&self) -> u64 {
        self.events.front().map_or(0, |(seq, _)| *seq)
    }

    fn snapshot(&self) -> LiveTurnSnapshot {
        LiveTurnSnapshot {
            turn_id: self.turn_id.clone(),
            origin: self.origin,
            completed: self.completed,
            first_available_seq: self.first_available_seq(),
            last_seq: self.last_seq(),
            buffered_count: self.events.len(),
        }
    }

    fn detach(&mut self) {
        self.awaiting_resume = true;
        self.forwarded_through_seq = 0;
    }

    fn ack(&mut self, through_seq: u64) -> bool {
        while let Some((seq, _)) = self.events.front() {
            if *seq <= through_seq {
                drop(self.events.pop_front());
            } else {
                break;
            }
        }
        self.completed && self.events.is_empty() && through_seq >= self.last_seq()
    }
}

struct LiveSessionRecord {
    instance_id: u64,
    worker_generation: u64,
    session_id: String,
    harness: HarnessId,
    commands: Vec<SlashCommandDescriptor>,
    active_turn: Option<TurnReplayBuffer>,
    completed_unacked: VecDeque<TurnReplayBuffer>,
    pending_requested_turns: HashSet<String>,
}

impl LiveSessionRecord {
    fn detach(&mut self) {
        if let Some(turn) = self.active_turn.as_mut() {
            turn.detach();
        }
        for turn in &mut self.completed_unacked {
            turn.detach();
        }
    }

    fn find_turn(&self, turn_id: &str) -> Option<&TurnReplayBuffer> {
        if let Some(turn) = self.active_turn.as_ref()
            && turn.turn_id == turn_id
        {
            return Some(turn);
        }
        self.completed_unacked
            .iter()
            .find(|turn| turn.turn_id == turn_id)
    }

    fn find_turn_mut(&mut self, turn_id: &str) -> Option<&mut TurnReplayBuffer> {
        if let Some(turn) = self.active_turn.as_mut()
            && turn.turn_id == turn_id
        {
            return Some(turn);
        }
        self.completed_unacked
            .iter_mut()
            .find(|turn| turn.turn_id == turn_id)
    }

    fn archive_active_turn(&mut self) {
        if let Some(previous) = self.active_turn.take() {
            self.completed_unacked.push_back(previous);
        }
    }
}

struct PendingSteerAck {
    ack_id: u64,
    request_id: String,
    session_key: SessionKey,
    turn_id: String,
    reply_rx: oneshot::Receiver<Result<Option<u64>, DriverError>>,
}

struct RelayState {
    outbound: Option<mpsc::UnboundedSender<AgentdToHost>>,
    sessions: BTreeMap<SessionKey, LiveSessionRecord>,
    pending_commands: BTreeMap<(SessionKey, u64), Option<Vec<SlashCommandDescriptor>>>,
    pending_steer_acks: Vec<PendingSteerAck>,
}

impl RelayState {
    fn detach(&mut self) {
        self.outbound = None;
        for record in self.sessions.values_mut() {
            record.detach();
        }
    }

    fn send_now(&mut self, message: AgentdToHost) -> bool {
        let Some(outbound) = self.outbound.as_ref() else {
            return false;
        };
        if outbound.send(message).is_err() {
            warn!("host outbound channel closed while emitting agentd message");
            self.detach();
            return false;
        }
        true
    }

    fn emit_steer_outcome(
        &mut self,
        request_id: String,
        session_key: SessionKey,
        turn_id: String,
        outcome: Result<Option<u64>, DriverError>,
    ) {
        match outcome {
            Ok(flushed_event_seq) => {
                let msg = AgentdToHost::TurnSteered {
                    request_id,
                    session_key,
                    turn_id,
                    flushed_event_seq,
                };
                if !self.send_now(msg) {
                    debug!("dropped turn_steered while host disconnected");
                }
            }
            Err(err) => {
                let msg = AgentdToHost::CommandError {
                    request_id,
                    code: err.error_code(),
                    message: err.to_string(),
                };
                if !self.send_now(msg) {
                    debug!("dropped steer command error while host disconnected");
                }
            }
        }
    }

    fn flush_ready_steer_acks_for_turn(&mut self, session_key: &SessionKey, turn_id: &str) {
        let mut index = 0;
        while index < self.pending_steer_acks.len() {
            let matches_turn = self.pending_steer_acks[index].session_key == *session_key
                && self.pending_steer_acks[index].turn_id == turn_id;
            if !matches_turn {
                index += 1;
                continue;
            }
            match self.pending_steer_acks[index].reply_rx.try_recv() {
                Ok(outcome) => {
                    let ack = self.pending_steer_acks.remove(index);
                    self.emit_steer_outcome(ack.request_id, ack.session_key, ack.turn_id, outcome);
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    let ack = self.pending_steer_acks.remove(index);
                    self.emit_steer_outcome(
                        ack.request_id,
                        ack.session_key,
                        ack.turn_id,
                        Err(DriverError::SessionClosed),
                    );
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    index += 1;
                }
            }
        }
    }

    fn poll_steer_ack(&mut self, ack_id: u64, cx: &mut Context<'_>) -> Poll<()> {
        let Some(pos) = self
            .pending_steer_acks
            .iter()
            .position(|ack| ack.ack_id == ack_id)
        else {
            return Poll::Ready(());
        };
        match Pin::new(&mut self.pending_steer_acks[pos].reply_rx).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(received) => {
                let ack = self.pending_steer_acks.remove(pos);
                let outcome = received.unwrap_or(Err(DriverError::SessionClosed));
                self.emit_steer_outcome(ack.request_id, ack.session_key, ack.turn_id, outcome);
                Poll::Ready(())
            }
        }
    }

    fn remove_steer_ack(&mut self, ack_id: u64) {
        if let Some(pos) = self
            .pending_steer_acks
            .iter()
            .position(|ack| ack.ack_id == ack_id)
        {
            drop(self.pending_steer_acks.remove(pos));
        }
    }

    fn snapshot_sessions(&self) -> Vec<LiveSessionSnapshot> {
        self.sessions
            .iter()
            .map(|(session_key, record)| LiveSessionSnapshot {
                session_key: session_key.clone(),
                session_id: record.session_id.clone(),
                harness: record.harness.clone(),
                commands: record.commands.clone(),
                active_turn: record.active_turn.as_ref().map(TurnReplayBuffer::snapshot),
                completed_unacked_turns: record
                    .completed_unacked
                    .iter()
                    .map(TurnReplayBuffer::snapshot)
                    .collect(),
            })
            .collect()
    }
}

pub(crate) struct StartedSessionRegistration {
    pub(crate) request_id: String,
    pub(crate) session_key: SessionKey,
    pub(crate) instance_id: u64,
    pub(crate) worker_generation: u64,
    pub(crate) session_id: String,
    pub(crate) harness: HarnessId,
    pub(crate) commands: Vec<SlashCommandDescriptor>,
}

pub(crate) struct OutboundRelay {
    next_instance_id: AtomicU64,
    next_steer_ack_id: AtomicU64,
    state: StdMutex<RelayState>,
}

impl OutboundRelay {
    pub(crate) fn new() -> Self {
        Self {
            next_instance_id: AtomicU64::new(1),
            next_steer_ack_id: AtomicU64::new(1),
            state: StdMutex::new(RelayState {
                outbound: None,
                sessions: BTreeMap::new(),
                pending_commands: BTreeMap::new(),
                pending_steer_acks: Vec::new(),
            }),
        }
    }

    pub(crate) fn allocate_instance_id(&self) -> u64 {
        self.next_instance_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn begin_session_start(&self, session_key: &SessionKey, instance_id: u64) {
        let mut state = lock_unpoison(&self.state);
        if state
            .pending_commands
            .insert((session_key.clone(), instance_id), None)
            .is_some()
        {
            debug!(
                %session_key,
                instance_id,
                "replaced pending startup command slot for session"
            );
        }
    }

    pub(crate) fn clear_pending_commands(&self, session_key: &SessionKey, instance_id: u64) {
        let mut state = lock_unpoison(&self.state);
        drop(
            state
                .pending_commands
                .remove(&(session_key.clone(), instance_id)),
        );
    }

    pub(crate) fn attach_connection(&self, outbound_tx: mpsc::UnboundedSender<AgentdToHost>) {
        let mut state = lock_unpoison(&self.state);
        state.outbound = Some(outbound_tx);
        let hello = AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: AgentCapability::ALL
                .into_iter()
                .map(|capability| capability.as_str().to_owned())
                .collect(),
        };
        if !state.send_now(hello) {
            return;
        }
        let snapshot = AgentdToHost::ActiveSessionsSnapshot {
            sessions: state.snapshot_sessions(),
        };
        if !state.send_now(snapshot) {
            debug!("host outbound channel closed before snapshot flushed");
        }
    }

    pub(crate) fn detach_connection(&self, outbound_tx: &mpsc::UnboundedSender<AgentdToHost>) {
        let mut state = lock_unpoison(&self.state);
        if state
            .outbound
            .as_ref()
            .is_some_and(|current| current.same_channel(outbound_tx))
        {
            state.detach();
        }
    }

    pub(crate) fn emit(&self, message: AgentdToHost) {
        let mut state = lock_unpoison(&self.state);
        if !state.send_now(message) {
            debug!("dropped non-buffered agentd message while host disconnected");
        }
    }

    pub(crate) fn emit_command_error(
        &self,
        request_id: String,
        code: AgentErrorCode,
        message: String,
    ) {
        self.emit(AgentdToHost::CommandError {
            request_id,
            code,
            message,
        });
    }

    pub(crate) fn register_session_and_emit_ready(&self, registration: StartedSessionRegistration) {
        let StartedSessionRegistration {
            request_id,
            session_key,
            instance_id,
            worker_generation,
            session_id,
            harness,
            commands,
        } = registration;
        let mut state = lock_unpoison(&self.state);
        let commands = state
            .pending_commands
            .remove(&(session_key.clone(), instance_id))
            .flatten()
            .unwrap_or(commands);
        let record = LiveSessionRecord {
            instance_id,
            worker_generation,
            session_id: session_id.clone(),
            harness: harness.clone(),
            commands: commands.clone(),
            active_turn: None,
            completed_unacked: VecDeque::new(),
            pending_requested_turns: HashSet::new(),
        };
        if state.sessions.insert(session_key.clone(), record).is_some() {
            debug!(%session_key, instance_id, "replaced live session metadata in relay");
        }
        let ready = AgentdToHost::SessionReady {
            request_id,
            session_key,
            session_id,
            harness,
            commands,
        };
        if !state.send_now(ready) {
            debug!("host disconnected before session_ready could be sent");
        }
    }

    pub(crate) fn remove_session(&self, session_key: &SessionKey, instance_id: u64) {
        let mut state = lock_unpoison(&self.state);
        if state
            .sessions
            .get(session_key)
            .is_some_and(|record| record.instance_id == instance_id)
        {
            drop(state.sessions.remove(session_key));
        }
    }

    pub(crate) fn remove_session_for_worker(
        &self,
        session_key: &SessionKey,
        worker_generation: u64,
    ) {
        let mut state = lock_unpoison(&self.state);
        if state
            .sessions
            .get(session_key)
            .is_some_and(|record| record.worker_generation == worker_generation)
        {
            drop(state.sessions.remove(session_key));
        }
    }

    pub(crate) fn begin_requested_turn(
        self: &Arc<Self>,
        session_key: &SessionKey,
        instance_id: u64,
        turn_id: &str,
    ) -> RequestedTurnGuard {
        let mut state = lock_unpoison(&self.state);
        if let Some(record) = state
            .sessions
            .get_mut(session_key)
            .filter(|rec| rec.instance_id == instance_id)
            && !record.pending_requested_turns.insert(turn_id.to_owned())
        {
            debug!(
                %session_key,
                instance_id,
                %turn_id,
                "requested turn id was already pending in relay"
            );
        }
        RequestedTurnGuard {
            relay: Arc::clone(self),
            session_key: session_key.clone(),
            instance_id,
            turn_id: turn_id.to_owned(),
        }
    }

    fn clear_requested_turn(&self, session_key: &SessionKey, instance_id: u64, turn_id: &str) {
        let mut state = lock_unpoison(&self.state);
        if let Some(record) = state
            .sessions
            .get_mut(session_key)
            .filter(|rec| rec.instance_id == instance_id)
            && !record.pending_requested_turns.remove(turn_id)
        {
            debug!(
                %session_key,
                instance_id,
                %turn_id,
                "requested turn id already cleared from relay"
            );
        }
    }

    pub(crate) fn record_turn_started_and_accept(
        &self,
        request_id: String,
        session_key: &SessionKey,
        instance_id: u64,
        turn_id: String,
    ) {
        let mut state = lock_unpoison(&self.state);
        let is_disconnected = state.outbound.is_none();
        if let Some(record) = state
            .sessions
            .get_mut(session_key)
            .filter(|rec| rec.instance_id == instance_id)
        {
            if let Some(existing) = record.find_turn_mut(&turn_id) {
                existing.origin = TurnOrigin::Prompt;
            } else {
                record.archive_active_turn();
                record.active_turn = Some(TurnReplayBuffer::new(
                    turn_id.clone(),
                    TurnOrigin::Prompt,
                    is_disconnected,
                ));
            }
        }
        let accepted = AgentdToHost::TurnAccepted {
            request_id,
            session_key: session_key.clone(),
            turn_id,
        };
        if !state.send_now(accepted) {
            debug!("host disconnected before turn_accepted could be sent");
        }
    }

    pub(crate) fn current_turn_event_seq(
        &self,
        session_key: &SessionKey,
        instance_id: u64,
        turn_id: &str,
    ) -> Option<u64> {
        let state = lock_unpoison(&self.state);
        state
            .sessions
            .get(session_key)
            .filter(|rec| rec.instance_id == instance_id)
            .and_then(|record| record.find_turn(turn_id))
            .map(TurnReplayBuffer::last_seq)
            .filter(|&seq| seq > 0)
    }

    pub(crate) fn register_steer_ack(
        &self,
        request_id: String,
        session_key: SessionKey,
        turn_id: String,
        reply_rx: oneshot::Receiver<Result<Option<u64>, DriverError>>,
    ) -> u64 {
        let ack_id = self.next_steer_ack_id.fetch_add(1, Ordering::Relaxed);
        let mut state = lock_unpoison(&self.state);
        state.pending_steer_acks.push(PendingSteerAck {
            ack_id,
            request_id,
            session_key,
            turn_id,
            reply_rx,
        });
        ack_id
    }

    pub(crate) fn remove_steer_ack(&self, ack_id: u64) {
        let mut state = lock_unpoison(&self.state);
        state.remove_steer_ack(ack_id);
    }

    pub(crate) async fn await_steer_ack(&self, ack_id: u64) {
        struct SteerAckGuard<'a> {
            relay: &'a OutboundRelay,
            ack_id: u64,
        }

        impl Drop for SteerAckGuard<'_> {
            fn drop(&mut self) {
                self.relay.remove_steer_ack(self.ack_id);
            }
        }

        let guard = SteerAckGuard {
            relay: self,
            ack_id,
        };
        poll_fn(|cx| {
            let mut state = lock_unpoison(&guard.relay.state);
            state.poll_steer_ack(guard.ack_id, cx)
        })
        .await;
    }

    pub(crate) fn emit_turn_event(
        &self,
        session_key: &SessionKey,
        instance_id: u64,
        event: DriverTurnEvent,
    ) {
        let mut state = lock_unpoison(&self.state);
        let instance_matches = state
            .sessions
            .get(session_key)
            .is_some_and(|rec| rec.instance_id == instance_id);
        if !instance_matches {
            debug!(
                %session_key,
                instance_id,
                "ignoring turn event from stale or closed session instance"
            );
            return;
        }
        state.flush_ready_steer_acks_for_turn(session_key, &event.turn_id);
        let is_disconnected = state.outbound.is_none();
        let Some(record) = state
            .sessions
            .get_mut(session_key)
            .filter(|rec| rec.instance_id == instance_id)
        else {
            return;
        };
        if let HarnessTurnEvent::SessionUpdated { session_id } = &event.event {
            record.session_id.clone_from(session_id);
        }
        let turn_id = event.turn_id.clone();
        if record.find_turn(&turn_id).is_none() {
            let origin = if record.pending_requested_turns.contains(&turn_id) {
                TurnOrigin::Prompt
            } else {
                TurnOrigin::Continuation
            };
            record.archive_active_turn();
            record.active_turn = Some(TurnReplayBuffer::new(
                turn_id.clone(),
                origin,
                is_disconnected,
            ));
        }
        let Some(turn) = record.find_turn_mut(&turn_id) else {
            return;
        };
        let seq = turn.next_seq;
        turn.next_seq = turn.next_seq.saturating_add(1);
        if matches!(
            event.event,
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
        ) {
            turn.completed = true;
        }
        turn.events.push_back((seq, event.event.clone()));
        let should_forward = !turn.awaiting_resume;
        if should_forward {
            let outbound_msg = AgentdToHost::TurnEvent {
                session_key: session_key.clone(),
                turn_id: event.turn_id,
                event_seq: Some(seq),
                event: event.event,
            };
            if state.send_now(outbound_msg) {
                if let Some(turn) = state
                    .sessions
                    .get_mut(session_key)
                    .and_then(|record| record.find_turn_mut(&turn_id))
                {
                    turn.forwarded_through_seq = turn.forwarded_through_seq.max(seq);
                }
            } else {
                debug!(%session_key, seq, "buffered turn event while host disconnected");
            }
        }
    }

    pub(crate) fn update_commands(
        &self,
        session_key: &SessionKey,
        instance_id: u64,
        commands: Vec<SlashCommandDescriptor>,
    ) {
        let mut state = lock_unpoison(&self.state);
        let Some(record) = state
            .sessions
            .get_mut(session_key)
            .filter(|rec| rec.instance_id == instance_id)
        else {
            if let Some(pending) = state
                .pending_commands
                .get_mut(&(session_key.clone(), instance_id))
            {
                *pending = Some(commands);
                debug!(
                    %session_key,
                    instance_id,
                    "buffered command update received before session_ready"
                );
                return;
            }
            debug!(
                %session_key,
                instance_id,
                "ignoring command update from stale or closed session instance"
            );
            return;
        };
        record.commands.clone_from(&commands);
        let msg = AgentdToHost::SessionCommandsUpdated {
            session_key: session_key.clone(),
            commands,
        };
        if !state.send_now(msg) {
            debug!(%session_key, "stored session command update while host disconnected");
        }
    }

    pub(crate) fn resume_turn_stream(
        &self,
        request_id: String,
        session_key: &SessionKey,
        turn_id: &str,
        after_seq: u64,
    ) {
        let mut state = lock_unpoison(&self.state);
        let replay_plan: Option<(u64, Vec<(u64, HarnessTurnEvent)>)> = state
            .sessions
            .get(session_key)
            .and_then(|record| record.find_turn(turn_id))
            .map(|turn| {
                let effective_after = after_seq.max(turn.forwarded_through_seq);
                let events = turn
                    .events
                    .iter()
                    .filter(|(seq, _)| *seq > effective_after)
                    .cloned()
                    .collect();
                (effective_after, events)
            });

        let Some((mut last_sent_seq, replay_events)) = replay_plan else {
            let err = AgentdToHost::CommandError {
                request_id,
                code: AgentErrorCode::SessionNotActive,
                message: format!("no active turn '{turn_id}' for session '{session_key}'"),
            };
            if !state.send_now(err) {
                debug!(%session_key, %turn_id, "host disconnected before resume error sent");
            }
            return;
        };

        let accepted = AgentdToHost::TurnAccepted {
            request_id,
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
        };
        if !state.send_now(accepted) {
            return;
        }
        for (seq, event) in replay_events {
            let msg = AgentdToHost::TurnEvent {
                session_key: session_key.clone(),
                turn_id: turn_id.to_owned(),
                event_seq: Some(seq),
                event,
            };
            if !state.send_now(msg) {
                return;
            }
            last_sent_seq = last_sent_seq.max(seq);
        }
        if let Some(turn) = state
            .sessions
            .get_mut(session_key)
            .and_then(|record| record.find_turn_mut(turn_id))
        {
            turn.forwarded_through_seq = turn.forwarded_through_seq.max(last_sent_seq);
            turn.awaiting_resume = false;
        }
    }

    pub(crate) fn ack_turn_events(
        &self,
        session_key: &SessionKey,
        turn_id: &str,
        through_seq: u64,
    ) {
        let mut state = lock_unpoison(&self.state);
        let Some(record) = state.sessions.get_mut(session_key) else {
            return;
        };
        if let Some(turn) = record
            .active_turn
            .as_mut()
            .filter(|turn| turn.turn_id == turn_id)
        {
            if turn.ack(through_seq) {
                record.active_turn = None;
            }
            return;
        }
        if let Some(idx) = record
            .completed_unacked
            .iter()
            .position(|turn| turn.turn_id == turn_id)
            && let Some(turn) = record.completed_unacked.get_mut(idx)
            && turn.ack(through_seq)
        {
            drop(record.completed_unacked.remove(idx));
        }
    }
}

pub(crate) struct RequestedTurnGuard {
    relay: Arc<OutboundRelay>,
    session_key: SessionKey,
    instance_id: u64,
    turn_id: String,
}

impl Drop for RequestedTurnGuard {
    fn drop(&mut self) {
        self.relay
            .clear_requested_turn(&self.session_key, self.instance_id, &self.turn_id);
    }
}
