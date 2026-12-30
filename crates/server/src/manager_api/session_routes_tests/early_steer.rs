// SPDX-License-Identifier: AGPL-3.0-only

use axum::body::Body;
use beamshift_agent_protocol::{
    AgentErrorCode, AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey,
};
use beamshift_contracts::SendManagerMessageResponse;
use beamshift_core::ledger::{BlockId, ConversationId, ConversationKind, LedgerStore, Role};
use beamshift_core::project::ProjectId;
use beamshift_ledger::agency::queued_state;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};

use super::*;
use crate::attachment_name::AttachmentFileName;
use crate::manager_attachments::StagedAttachmentSurface;
use crate::manager_runner::{ActiveSteerState, resolve_vm_launch_mode};
use crate::manager_vm::test_support::insert_warm_vm;
use crate::staged_attachment_store::StagedAttachmentOwner;

struct StartingTurn {
    fx: SessionRouteFixture,
    runner_loop: JoinHandle<()>,
    project_id: ProjectId,
    conv_id: ConversationId,
    ws: FakeAgentdWs,
    bus_rx: mpsc::Receiver<PushEnvelope<beamshift_core::change::ChangeSignal>>,
    run_request_id: String,
    turn_id: String,
}

impl StartingTurn {
    async fn open(name: &str) -> Result<Self, SessionRouteTestError> {
        let mut fx = SessionRouteFixture::new(name).await?;
        let (closed_tx, idle_rx) = mpsc::unbounded_channel();
        drop(closed_tx);
        let wake_rx = std::mem::replace(&mut fx.wake_rx, idle_rx);
        fx.manager_runner.unlatch();
        let runner_loop = fx.manager_runner.spawn_loop(wake_rx, None);

        let (project, _) = fx.create_managed_project(&Uuid::new_v4().to_string(), "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let launch_mode = resolve_vm_launch_mode(
            &fx.store,
            Some(&fx.dir.path),
            Some(&project),
            conv.id,
            ConversationKind::Manager,
            None,
        )
        .map_err(|err| io::Error::other(err.to_string()))?;
        insert_warm_vm(&fx.manager_vms, conv.id, &project.id, &launch_mode)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        let (mut bus_rx, attached) = fx.bus.attach(None);
        assert!(matches!(attached, AttachOutcome::Replayed { .. }));
        let pi = HarnessId::parse("pi")?;
        let ws = connect_fake_agentd_peer_with_snapshot(&fx, conv.id, "pi", None).await?;
        wait_for_condition(
            &mut bus_rx,
            || {
                fx.manager_runner
                    .live_session_commands(conv.id, &pi)
                    .is_some()
            },
            "bus closed before the idle peer session registered",
        )
        .await?;

        let mut turn = Self {
            fx,
            runner_loop,
            project_id: project.id,
            conv_id: conv.id,
            ws,
            bus_rx,
            run_request_id: String::new(),
            turn_id: String::new(),
        };
        let started = turn.send("initial question", "queue", &[]).await?;
        assert!(!started.queued);
        let initial_prompt = turn.await_run_turn().await?;
        assert!(initial_prompt.starts_with("initial question"));
        assert!(initial_prompt.contains("# Beamshift Engineering Guidance"));
        assert_eq!(turn.steer_state(), ActiveSteerState::Starting);
        Ok(turn)
    }

    fn steer_state(&self) -> ActiveSteerState {
        self.fx.manager_runner.active_steer_state(self.conv_id)
    }

    async fn send(
        &self,
        content: &str,
        delivery_mode: &str,
        attachment_ids: &[String],
    ) -> Result<SendManagerMessageResponse, SessionRouteTestError> {
        let path = format!(
            "/api/projects/{}/manager/messages",
            self.project_id.as_str()
        );
        let body = serde_json::json!({
            "conversation_id": self.conv_id.as_i64(),
            "content": content,
            "delivery_mode": delivery_mode,
            "attachment_ids": attachment_ids,
        })
        .to_string();
        let (status, response) = self.fx.request("POST", &path, Some(&body)).await?;
        assert_eq!(status, StatusCode::CREATED, "unexpected body: {response}");
        Ok(serde_json::from_str(&response)?)
    }

    async fn stage_attachment(&self, content: &'static str) -> Result<String, io::Error> {
        ManagerAttachmentStore::open_under_data_dir(&self.fx.dir.path)
            .map_err(|err| io::Error::other(err.to_string()))?
            .store_for_owner(
                StagedAttachmentSurface::Manager,
                StagedAttachmentOwner::from_project_id(Some(&self.project_id)),
                &AttachmentFileName::sanitized_from_client_name("notes.txt"),
                Body::from(content),
            )
            .await
            .map(|staged| staged.id)
            .map_err(|err| io::Error::other(err.to_string()))
    }

    async fn await_run_turn(&mut self) -> Result<String, SessionRouteTestError> {
        loop {
            match next_host_command(&mut self.ws, "ws closed before run_turn").await? {
                HostToAgentd::StartSession {
                    request_id,
                    session_key,
                    spec,
                } => {
                    let ready = AgentdToHost::SessionReady {
                        request_id,
                        session_key,
                        session_id: String::from("sess-early-steer"),
                        harness: spec.harness,
                        commands: Vec::new(),
                    };
                    send_agentd_messages(&mut self.ws, &[ready]).await?;
                }
                HostToAgentd::RunTurn {
                    request_id,
                    turn_id,
                    prompt,
                    ..
                } => {
                    self.run_request_id = request_id;
                    self.turn_id = turn_id;
                    return Ok(prompt);
                }
                HostToAgentd::SteerTurn { .. } => {
                    return Err(io::Error::other("steered before the turn was accepted").into());
                }
                _ => {}
            }
        }
    }

    fn turn_event(&self, event_seq: u64, event: HarnessTurnEvent) -> AgentdToHost {
        AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: self.turn_id.clone(),
            event_seq: Some(event_seq),
            event,
        }
    }

    async fn accept_turn(&mut self) -> Result<(), io::Error> {
        let accepted = AgentdToHost::TurnAccepted {
            request_id: self.run_request_id.clone(),
            session_key: SessionKey::primary(),
            turn_id: self.turn_id.clone(),
        };
        send_agentd_messages(&mut self.ws, &[accepted]).await
    }

    fn queued_messages(&self) -> Result<Vec<(BlockId, String, usize)>, SessionRouteTestError> {
        let conversation = self
            .fx
            .store
            .get_conversation(self.conv_id)?
            .ok_or_else(|| io::Error::other("missing conversation"))?;
        let blocks = self.fx.store.list_blocks(self.conv_id)?;
        Ok(queued_state(&conversation, &blocks)
            .records()
            .iter()
            .map(|record| {
                (
                    record.block_id,
                    record.content.clone(),
                    record.attachments.len(),
                )
            })
            .collect())
    }

    async fn complete_turn(&mut self, event_seq: u64) -> Result<(), SessionRouteTestError> {
        let completed = [
            self.turn_event(
                event_seq,
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("reply"),
                    content: String::from("done"),
                },
            ),
            self.turn_event(
                event_seq + 1,
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ),
        ];
        send_agentd_messages(&mut self.ws, &completed).await?;
        await_ack_through(
            &mut self.ws,
            &self.turn_id,
            event_seq + 1,
            "ws closed before the final ack",
        )
        .await?;
        wait_for_turn_idle(&self.fx.manager_runner, &mut self.bus_rx, self.conv_id).await
    }

    async fn finish(self) {
        let runner_loop = self.runner_loop;
        finish_route_ws(self.fx, self.ws).await;
        assert!(runner_loop.await.is_ok());
    }
}

#[tokio::test]
async fn messages_steered_before_acceptance_are_queued_and_steered_on_acceptance()
-> Result<(), SessionRouteTestError> {
    let mut turn = StartingTurn::open("bs-early-steer").await?;

    let attachment_id = turn.stage_attachment("remember this").await?;
    let first = turn
        .send("focus on tests", "steer", &[attachment_id])
        .await?;
    assert!(first.queued);
    let second = turn.send("then the docs", "queue", &[]).await?;
    let kept = turn.send("later, the changelog", "queue", &[]).await?;
    let steer_second = format!(
        "/api/projects/{}/manager/conversations/{}/queue/{}/steer",
        turn.project_id.as_str(),
        turn.conv_id.as_i64(),
        second.block_id
    );
    let (status, body) = turn.fx.request("POST", &steer_second, None).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "unexpected body: {body}");
    assert_eq!(turn.steer_state(), ActiveSteerState::Starting);
    assert_eq!(
        turn.queued_messages()?,
        vec![
            (
                BlockId::new(first.block_id),
                String::from("focus on tests"),
                1
            ),
            (
                BlockId::new(second.block_id),
                String::from("then the docs"),
                0
            ),
            (
                BlockId::new(kept.block_id),
                String::from("later, the changelog"),
                0
            ),
        ]
    );

    turn.accept_turn().await?;
    let HostToAgentd::SteerTurn {
        request_id,
        turn_id,
        prompt,
        attachments,
        ..
    } = next_host_command(&mut turn.ws, "ws closed before steer_turn").await?
    else {
        return Err(io::Error::other("expected steer_turn right after acceptance").into());
    };
    assert_eq!(turn_id, turn.turn_id);
    assert_eq!(prompt, "focus on tests\n\nthen the docs");
    assert_eq!(attachments.len(), 1);
    let steered = AgentdToHost::TurnSteered {
        request_id,
        session_key: SessionKey::primary(),
        turn_id,
        flushed_event_seq: Some(0),
    };
    send_agentd_messages(&mut turn.ws, &[steered]).await?;
    let (store, conv_id) = (Arc::clone(&turn.fx.store), turn.conv_id);
    wait_for_condition(
        &mut turn.bus_rx,
        || {
            visible_text_blocks(&store, conv_id).is_ok_and(|texts| {
                texts.contains(&(Role::User, String::from("focus on tests")))
                    && texts.contains(&(Role::User, String::from("then the docs")))
            })
        },
        "bus closed before the steered messages became visible",
    )
    .await?;
    assert_eq!(
        turn.queued_messages()?,
        vec![(
            BlockId::new(kept.block_id),
            String::from("later, the changelog"),
            0
        )]
    );

    turn.finish().await;
    Ok(())
}

#[tokio::test]
async fn message_steered_into_a_turn_that_never_starts_runs_as_the_next_turn()
-> Result<(), SessionRouteTestError> {
    let mut turn = StartingTurn::open("bs-early-steer-fail").await?;
    assert!(turn.send("focus on tests", "steer", &[]).await?.queued);

    let rejected = AgentdToHost::CommandError {
        request_id: turn.run_request_id.clone(),
        code: AgentErrorCode::TurnFailed,
        message: String::from("harness crashed"),
    };
    send_agentd_messages(&mut turn.ws, &[rejected]).await?;
    assert!(turn.await_run_turn().await?.contains("focus on tests"));
    turn.accept_turn().await?;
    turn.complete_turn(1).await?;
    assert!(turn.queued_messages()?.is_empty());

    turn.finish().await;
    Ok(())
}
