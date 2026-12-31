// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod replay_support;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent};
use beamshift_contracts::ReasoningEffortLevel;
use beamshift_harness::{HarnessModel, SessionCommand, SlashCommandRequest, TurnRequest};
use replay_support::wire::{
    CapturedApprovalPolicy, CapturedModelListParams, CapturedRequest, CapturedSandboxMode,
    CapturedSandboxPolicy, CapturedThreadCompactStartParams, CapturedThreadConfig,
    CapturedThreadForkParams, CapturedTurnInterruptParams, ExpectedTurnStart,
    assert_all_approval_decline_replies, assert_initialize_handshake, assert_thread_start_line,
    assert_turn_start_line, decode_line,
};
use replay_support::{ReplayError, ReplaySandbox, event_sink_pair};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::oneshot;

#[tokio::test]
async fn replay_model_list_paginates_filters_hidden_and_orders_default_first()
-> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("model-list", "model_list.ndjson")?;
    let (discovered, errors) = sandbox
        .layer
        .discover(std::slice::from_ref(&sandbox.codex_id))
        .await;
    assert!(errors.is_empty());
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, sandbox.codex_id);
    assert_eq!(
        discovered[0].models,
        vec![
            HarnessModel {
                id: "gpt-6.1-sol".to_owned(),
                name: "GPT-6.1-Sol".to_owned(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                    ReasoningEffortLevel::Maximum,
                ],
            },
            HarnessModel {
                id: "gpt-6-astra".to_owned(),
                name: "GPT-6-Astra".to_owned(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::Low,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                    ReasoningEffortLevel::Maximum,
                ],
            },
            HarnessModel {
                id: "gpt-5.5".to_owned(),
                name: "GPT-5.5".to_owned(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                ],
            },
        ]
    );

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 5);
    assert_initialize_handshake(&captured)?;
    assert_eq!(
        decode_line::<CapturedRequest<CapturedModelListParams>>(&captured[2])?,
        CapturedRequest {
            id: 2,
            method: "model/list".to_owned(),
            params: CapturedModelListParams { cursor: None },
        }
    );
    assert_eq!(
        decode_line::<CapturedRequest<CapturedModelListParams>>(&captured[3])?,
        CapturedRequest {
            id: 3,
            method: "model/list".to_owned(),
            params: CapturedModelListParams {
                cursor: Some("cursor-page-2".to_owned()),
            },
        }
    );
    assert!(captured[4].contains(r#""method":"skills/list""#));
    Ok(())
}

fn expected_streaming_turn_events() -> Vec<HarnessTurnEvent> {
    vec![
        HarnessTurnEvent::ThinkingStart {
            stream_id: "rs-1".to_owned(),
        },
        HarnessTurnEvent::ThinkingDelta {
            stream_id: "rs-1".to_owned(),
            delta: "Inspect workspace layout".to_owned(),
        },
        HarnessTurnEvent::ThinkingDelta {
            stream_id: "rs-1".to_owned(),
            delta: "\n\n".to_owned(),
        },
        HarnessTurnEvent::ThinkingDelta {
            stream_id: "rs-1".to_owned(),
            delta: "Check board tasks and patch file".to_owned(),
        },
        HarnessTurnEvent::ThinkingEnd {
            stream_id: "rs-1".to_owned(),
            content: "Inspect workspace layout\n\nCheck board tasks and patch file".to_owned(),
        },
        HarnessTurnEvent::ToolCallStart {
            stream_id: "cmd-1".to_owned(),
            call_id: "cmd-1".to_owned(),
            name: "run_command".to_owned(),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: "cmd-1".to_owned(),
            name: "run_command".to_owned(),
            input: r#"{"command":"git status --short","cwd":"/workspace/project"}"#.to_owned(),
        },
        HarnessTurnEvent::ToolResult {
            call_id: "cmd-1".to_owned(),
            content: "M src/lib.rs\n".to_owned(),
        },
        HarnessTurnEvent::ToolCallStart {
            stream_id: "mcp-1".to_owned(),
            call_id: "mcp-1".to_owned(),
            name: "mcp__beamshift__board_get_overview".to_owned(),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: "mcp-1".to_owned(),
            name: "mcp__beamshift__board_get_overview".to_owned(),
            input: r#"{"includeCompleted":false}"#.to_owned(),
        },
        HarnessTurnEvent::ToolResult {
            call_id: "mcp-1".to_owned(),
            content: r#"{"tasks":3}"#.to_owned(),
        },
        HarnessTurnEvent::ToolCallStart {
            stream_id: "fc-1".to_owned(),
            call_id: "fc-1".to_owned(),
            name: "edit_file".to_owned(),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: "fc-1".to_owned(),
            name: "edit_file".to_owned(),
            input: r#"{"path":"src/lib.rs","changes":[{"path":"src/lib.rs","kind":{"move_path":null,"type":"update"},"diff":"@@ -1 +1 @@\n-old\n+new\n"}]}"#.to_owned(),
        },
        HarnessTurnEvent::ToolResult {
            call_id: "fc-1".to_owned(),
            content: "src/lib.rs".to_owned(),
        },
        HarnessTurnEvent::ToolCallStart {
            stream_id: "ws-1".to_owned(),
            call_id: "ws-1".to_owned(),
            name: "web_search".to_owned(),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: "ws-1".to_owned(),
            name: "web_search".to_owned(),
            input: r#"{"query":"codex app server protocol","action":{"queries":null,"query":"codex app server protocol","type":"search"}}"#.to_owned(),
        },
        HarnessTurnEvent::ToolResult {
            call_id: "ws-1".to_owned(),
            content: r#"[{"title":"Codex Protocol","url":"https://example.invalid/codex"}]"#
                .to_owned(),
        },
        HarnessTurnEvent::TextStart {
            stream_id: "msg-1".to_owned(),
        },
        HarnessTurnEvent::TextDelta {
            stream_id: "msg-1".to_owned(),
            delta: "All checks ".to_owned(),
        },
        HarnessTurnEvent::TextDelta {
            stream_id: "msg-1".to_owned(),
            delta: "passed.".to_owned(),
        },
        HarnessTurnEvent::TextEnd {
            stream_id: "msg-1".to_owned(),
            content: "All checks passed.".to_owned(),
        },
        HarnessTurnEvent::TurnCompleted { cancelled: false },
    ]
}

#[tokio::test]
async fn replay_streaming_reasoning_tools_and_agent_message() -> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("streaming", "streaming_reasoning_and_tools.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000010");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-stream".to_owned(),
            prompt: "Inspect workspace and run checks.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let events = sandbox.collect_turn_events(&mut rx, "turn-stream").await?;
    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    assert_eq!(events, expected_streaming_turn_events());

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 5);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_turn_start_line(
        &captured[4],
        ExpectedTurnStart {
            id: 4,
            thread_id: "01941234-5678-7000-8000-000000000010",
            prompt: "Inspect workspace and run checks.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn replay_turn_interrupt_closes_open_streams_and_tool_call() -> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("interrupt", "turn_interrupt.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000020");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-int".to_owned(),
            prompt: "Run full workspace suite.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let mut events = sandbox
        .collect_events_until(&mut rx, "turn-int", |event| {
            matches!(event, HarnessTurnEvent::ToolCallEnd { call_id, .. } if call_id == "cmd-int")
        })
        .await?;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    if started
        .handle
        .commands_sender()
        .send(SessionCommand::CancelTurn {
            turn_id: "turn-int".to_owned(),
            reply: cancel_tx,
        })
        .is_err()
    {
        return Err(ReplayError::CommandChannelClosed);
    }
    cancel_rx.await??;

    events.extend(sandbox.collect_turn_events(&mut rx, "turn-int").await?);
    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    assert_eq!(
        events,
        vec![
            HarnessTurnEvent::ThinkingStart {
                stream_id: "rs-int".to_owned(),
            },
            HarnessTurnEvent::ThinkingDelta {
                stream_id: "rs-int".to_owned(),
                delta: "Running long test suite".to_owned(),
            },
            HarnessTurnEvent::ToolCallStart {
                stream_id: "cmd-int".to_owned(),
                call_id: "cmd-int".to_owned(),
                name: "run_command".to_owned(),
            },
            HarnessTurnEvent::ToolCallEnd {
                call_id: "cmd-int".to_owned(),
                name: "run_command".to_owned(),
                input: r#"{"command":"cargo test --workspace","cwd":"/workspace/project"}"#
                    .to_owned(),
            },
            HarnessTurnEvent::ThinkingEnd {
                stream_id: "rs-int".to_owned(),
                content: "Running long test suite".to_owned(),
            },
            HarnessTurnEvent::ToolError {
                call_id: "cmd-int".to_owned(),
                message: "Cancelled.".to_owned(),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: true },
        ]
    );

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 6);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_turn_start_line(
        &captured[4],
        ExpectedTurnStart {
            id: 4,
            thread_id: "01941234-5678-7000-8000-000000000020",
            prompt: "Run full workspace suite.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    assert_eq!(
        decode_line::<CapturedRequest<CapturedTurnInterruptParams>>(&captured[5])?,
        CapturedRequest {
            id: 5,
            method: "turn/interrupt".to_owned(),
            params: CapturedTurnInterruptParams {
                thread_id: "01941234-5678-7000-8000-000000000020".to_owned(),
                turn_id: "01941234-5678-7000-8000-000000000201".to_owned(),
            },
        }
    );
    Ok(())
}

fn expected_fork_request(
    id: u64,
    thread_id: &str,
    last_turn_id: Option<&str>,
    cwd: String,
) -> CapturedRequest<CapturedThreadForkParams> {
    CapturedRequest {
        id,
        method: "thread/fork".to_owned(),
        params: CapturedThreadForkParams {
            thread_id: thread_id.to_owned(),
            last_turn_id: last_turn_id.map(str::to_owned),
            exclude_turns: true,
            cwd,
            model: Some("gpt-6.1-sol".to_owned()),
            approval_policy: CapturedApprovalPolicy::Never,
            sandbox: CapturedSandboxMode::DangerFullAccess,
            config: CapturedThreadConfig {
                default_mode_request_user_input: false,
            },
        },
    }
}

#[tokio::test]
async fn replay_thread_fork_handles_latest_and_anchored_turn_ids() -> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("fork", "thread_fork.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000030");

    let fork_latest = started
        .handle
        .fork_session("01941234-5678-7000-8000-000000000030".to_owned(), None)
        .await?;
    assert_eq!(fork_latest, "01941234-5678-7000-8000-000000000031");

    let fork_anchored = started
        .handle
        .fork_session(
            "01941234-5678-7000-8000-000000000030".to_owned(),
            Some("turn-1".to_owned()),
        )
        .await?;
    assert_eq!(fork_anchored, "01941234-5678-7000-8000-000000000032");
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-after-fork".to_owned(),
            prompt: "Continue on the forked thread.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let events = sandbox
        .collect_turn_events(&mut rx, "turn-after-fork")
        .await?;
    assert_eq!(
        events,
        vec![
            HarnessTurnEvent::TextStart {
                stream_id: "msg-fork-1".to_owned(),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: "msg-fork-1".to_owned(),
                delta: "Continuing on forked thread.".to_owned(),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: "msg-fork-1".to_owned(),
                content: "Continuing on forked thread.".to_owned(),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 7);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_eq!(
        decode_line::<CapturedRequest<CapturedThreadForkParams>>(&captured[4])?,
        expected_fork_request(
            4,
            "01941234-5678-7000-8000-000000000030",
            None,
            sandbox.project_cwd(),
        )
    );
    assert_eq!(
        decode_line::<CapturedRequest<CapturedThreadForkParams>>(&captured[5])?,
        expected_fork_request(
            5,
            "01941234-5678-7000-8000-000000000030",
            Some("turn-1"),
            sandbox.project_cwd(),
        )
    );
    assert_turn_start_line(
        &captured[6],
        ExpectedTurnStart {
            id: 6,
            thread_id: "01941234-5678-7000-8000-000000000032",
            prompt: "Continue on the forked thread.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn replay_thread_compact_covers_deduplicated_auto_native_and_handoff()
-> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("compact", "thread_compact.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000040");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-auto-compact".to_owned(),
            prompt: "Continue long conversation.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let turn_events = sandbox
        .collect_turn_events(&mut rx, "turn-auto-compact")
        .await?;
    assert_eq!(
        turn_events,
        vec![
            HarnessTurnEvent::ContextCompacted {
                reason: CompactionReason::Automatic,
            },
            HarnessTurnEvent::TextStart {
                stream_id: "msg-auto-1".to_owned(),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: "msg-auto-1".to_owned(),
                delta: "Compacted during turn.".to_owned(),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: "msg-auto-1".to_owned(),
                content: "Compacted during turn.".to_owned(),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    let native_result = started.handle.compact_session(None).await?;
    assert!(native_result.is_empty());
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

    let handoff_summary = started
        .handle
        .compact_session(Some("Summarize state for handoff.".to_owned()))
        .await?;
    assert_eq!(
        handoff_summary,
        "Handoff summary: tests green and branch clean."
    );
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 7);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_turn_start_line(
        &captured[4],
        ExpectedTurnStart {
            id: 4,
            thread_id: "01941234-5678-7000-8000-000000000040",
            prompt: "Continue long conversation.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    assert_eq!(
        decode_line::<CapturedRequest<CapturedThreadCompactStartParams>>(&captured[5])?,
        CapturedRequest {
            id: 5,
            method: "thread/compact/start".to_owned(),
            params: CapturedThreadCompactStartParams {
                thread_id: "01941234-5678-7000-8000-000000000040".to_owned(),
            },
        }
    );
    assert_turn_start_line(
        &captured[6],
        ExpectedTurnStart {
            id: 6,
            thread_id: "01941234-5678-7000-8000-000000000040",
            prompt: "Do not call any tools or run commands. Output only the summary.\n\nSummarize state for handoff.",
            sandbox_policy: CapturedSandboxPolicy::ReadOnly,
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn replay_unexpected_approvals_declines_all_families_without_hanging()
-> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("approvals", "unexpected_approvals.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000050");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-approvals".to_owned(),
            prompt: "Handle unexpected server requests.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let events = sandbox
        .collect_turn_events(&mut rx, "turn-approvals")
        .await?;
    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    assert_eq!(
        events,
        vec![
            HarnessTurnEvent::TextStart {
                stream_id: "msg-ap-1".to_owned(),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: "msg-ap-1".to_owned(),
                delta: "Recovered after declining approvals.".to_owned(),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: "msg-ap-1".to_owned(),
                content: "Recovered after declining approvals.".to_owned(),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 14);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_turn_start_line(
        &captured[4],
        ExpectedTurnStart {
            id: 4,
            thread_id: "01941234-5678-7000-8000-000000000050",
            prompt: "Handle unexpected server requests.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    assert_all_approval_decline_replies(&captured[5..])?;
    Ok(())
}

#[tokio::test]
async fn replay_mid_turn_exit_closes_open_text_and_tool_call_and_fails_turn()
-> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("mid-turn-exit", "mid_turn_exit.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000060");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "turn-crash".to_owned(),
            prompt: "Build workspace.".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let events = sandbox.collect_turn_events(&mut rx, "turn-crash").await?;
    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    assert_eq!(
        events,
        vec![
            HarnessTurnEvent::TextStart {
                stream_id: "msg-crash".to_owned(),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: "msg-crash".to_owned(),
                delta: "Partial answer before crash".to_owned(),
            },
            HarnessTurnEvent::ToolCallStart {
                stream_id: "cmd-crash".to_owned(),
                call_id: "cmd-crash".to_owned(),
                name: "run_command".to_owned(),
            },
            HarnessTurnEvent::ToolCallEnd {
                call_id: "cmd-crash".to_owned(),
                name: "run_command".to_owned(),
                input: r#"{"command":"cargo build","cwd":"/workspace/project"}"#.to_owned(),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: "msg-crash".to_owned(),
                content: "Partial answer before crash".to_owned(),
            },
            HarnessTurnEvent::ToolError {
                call_id: "cmd-crash".to_owned(),
                message: "Tool call did not complete before turn ended.".to_owned(),
            },
            HarnessTurnEvent::TurnFailed {
                message: "Codex app-server exited unexpectedly.".to_owned(),
            },
        ]
    );

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 5);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert_turn_start_line(
        &captured[4],
        ExpectedTurnStart {
            id: 4,
            thread_id: "01941234-5678-7000-8000-000000000060",
            prompt: "Build workspace.",
            sandbox_policy: CapturedSandboxPolicy::DangerFullAccess,
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn replay_review_mode_captures_exited_review_output() -> Result<(), ReplayError> {
    let sandbox = ReplaySandbox::new("review-mode", "review_mode.ndjson")?;
    let (sink, mut rx) = event_sink_pair();
    let driver = sandbox.driver()?;

    let started = driver
        .start_session(sandbox.session_spec(), sandbox.layer.manifest(), sink)
        .await?;
    assert_eq!(started.session_id, "01941234-5678-7000-8000-000000000070");

    started
        .handle
        .run_command(SlashCommandRequest {
            turn_id: "turn-review".to_owned(),
            name: "review".to_owned(),
            args: String::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let events = sandbox.collect_turn_events(&mut rx, "turn-review").await?;
    started.handle.close().await?;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));

    assert_eq!(
        events,
        vec![
            HarnessTurnEvent::CommandOutput {
                content: "No defects found in uncommitted changes.".to_owned(),
                is_error: false,
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    sandbox.assert_no_runner_error()?;
    let captured = sandbox.captured_lines()?;
    assert_eq!(captured.len(), 5);
    assert_initialize_handshake(&captured)?;
    assert_thread_start_line(&captured[2], &sandbox.project_cwd())?;
    assert!(captured[3].contains(r#""method":"skills/list""#));
    assert!(captured[4].contains(r#""method":"review/start""#));
    Ok(())
}
