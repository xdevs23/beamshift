// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_contracts::llm::{
    Modality, ProviderInstanceId, ProviderKind, ReasoningOrigin, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_ledger::projection::InlineMedia;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::model_execution::frontier::assert_forward_frontier_clean;
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::tools::{
    NativeToolExecutionResult, NativeToolExecutor, NativeToolFuture, NativeToolListFuture,
    NativeToolScope, NoopNativeToolExecutor,
};
use crate::model_execution::types::{NativeToolCall, NativeToolSpec};

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireError, MockWireEvent, seed_provider_instance};

pub(super) struct TempDir {
    pub(super) path: PathBuf,
}

impl TempDir {
    pub(super) fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(path = %self.path.display(), %err, "temp dir cleanup failed");
        }
    }
}

pub(super) struct ScriptedToolExecutor {
    pub(super) specs: Vec<NativeToolSpec>,
    pub(super) return_image: bool,
}

impl NativeToolExecutor for ScriptedToolExecutor {
    fn list_tools<'a>(&'a self, _scope: &'a NativeToolScope) -> NativeToolListFuture<'a> {
        let specs = self.specs.clone();
        Box::pin(async move { specs })
    }

    fn execute_tool<'a>(
        &'a self,
        _scope: &'a NativeToolScope,
        call: &'a NativeToolCall,
        cancel: CancellationToken,
    ) -> NativeToolFuture<'a> {
        let return_image = self.return_image;
        Box::pin(async move {
            if cancel.is_cancelled() {
                return NativeToolExecutionResult {
                    content: String::from("Cancelled."),
                    inline_media: Vec::new(),
                    is_error: true,
                };
            }
            match call.name.as_str() {
                "tool_ok" => {
                    let media = if return_image {
                        vec![InlineMedia {
                            media_type: String::from("image/png"),
                            data: vec![0x89, b'P', b'N', b'G', 1, 2, 3],
                            display_name: Some(String::from("tool-shot.png")),
                            modality: Modality::Image,
                        }]
                    } else {
                        Vec::new()
                    };
                    NativeToolExecutionResult {
                        content: format!("ok:{}", call.input),
                        inline_media: media,
                        is_error: false,
                    }
                }
                "tool_fail" => NativeToolExecutionResult {
                    content: String::from("tool failed intentionally"),
                    inline_media: Vec::new(),
                    is_error: true,
                },
                other => NativeToolExecutionResult {
                    content: format!("unknown tool {other}"),
                    inline_media: Vec::new(),
                    is_error: true,
                },
            }
        })
    }
}

pub(super) fn seed_project_and_conversation(
    store: &SqliteStore,
    workspace: &std::path::Path,
) -> Result<(ProjectId, ConversationId), Box<dyn Error>> {
    let project_id = ProjectId::new(format!("proj-{}", Uuid::new_v4().simple()));
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Native Test Project"),
        root_path: workspace.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let conv = store.create_conversation(&project_id)?;
    Ok((project_id, conv.id))
}

fn push_parallel_tool_replies(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-r1")),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc-1"),
            call_id: String::from("call-1"),
            name: String::from("tool_ok"),
            input: String::from("{\"a\":1}"),
            output_position: Some(0),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc-2"),
            call_id: String::from("call-2"),
            name: String::from("tool_fail"),
            input: String::from("{\"b\":2}"),
            output_position: Some(1),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-r1")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-r2")),
        },
        MockWireEvent::Text {
            stream_id: String::from("txt-1"),
            content: String::from("Both tool outcomes handled."),
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-r2")),
        },
    ]));
}

fn parallel_tool_executor() -> Arc<ScriptedToolExecutor> {
    Arc::new(ScriptedToolExecutor {
        specs: vec![
            NativeToolSpec {
                name: String::from("tool_ok"),
                description: String::from("succeeds"),
                input_schema: serde_json::json!({"type": "object"}),
            },
            NativeToolSpec {
                name: String::from("tool_fail"),
                description: String::from("fails"),
                input_schema: serde_json::json!({"type": "object"}),
            },
        ],
        return_image: false,
    })
}

fn push_interrupted_tool_reply(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-mid-err")),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc-dangling"),
            call_id: String::from("call-dangling"),
            name: String::from("tool_ok"),
            input: String::from("{}"),
            output_position: Some(0),
        },
        MockWireEvent::StreamError {
            error: MockWireError::ClientError {
                status_code: 502,
                message: String::from("mid-stream disconnect"),
            },
        },
    ]));
}

#[tokio::test]
async fn parallel_tools_failure_and_interrupted_turn_preserve_forward_frontier()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-frontier")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let (_project_id, conv_id) = seed_project_and_conversation(&store, &dir.path)?;

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("mock-native")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));

    let seeded = store.append_blocks(
        conv_id,
        &[
            config_block(ConversationConfig {
                harness: HarnessId::parse("mock-native")?,
                model: String::from("model-a"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Run parallel tools"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(seeded.len(), 2);
    push_parallel_tool_replies(&server);

    let ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: String::from("model-a"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(None)),
        media_cache: Arc::new(MediaFallbackCache::default()),
        tool_executor: parallel_tool_executor(),
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(&store),
        bus: Arc::clone(&bus),
        providers: Arc::clone(&providers),
    };

    let outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(outcome.completed);
    assert_eq!(outcome.tool_rounds, 1);

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 2);
    let r2_results = recorded[1].tool_result_call_ids();
    assert!(r2_results.contains(&String::from("call-1")));
    assert!(r2_results.contains(&String::from("call-2")));

    push_interrupted_tool_reply(&server);
    let appended = store.append_blocks(
        conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Trigger mid-stream error"),
            queued_from: None,
        })],
    )?;
    assert_eq!(appended.len(), 1);
    let interrupted = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(!interrupted.completed);
    assert!(interrupted.failure.is_some());

    let blocks_after = store.list_blocks(conv_id)?;
    assert!(blocks_after.iter().any(|b| {
        matches!(
            &b.payload,
            BlockPayload::ToolError { call_id, .. } if call_id == "call-dangling"
        )
    }));

    let folded = crate::model_execution::projection::fold_native_history(
        &blocks_after,
        &ctx.turn_metadata
            .snapshot(&blocks_after.iter().map(|b| b.id).collect::<Vec<_>>()),
        &std::collections::HashMap::new(),
        &ReasoningOrigin::try_new("mock-native", "model-a")?,
    );
    assert!(assert_forward_frontier_clean(&folded.messages).is_ok());

    server.shutdown().await;
    Ok(())
}

fn seed_cli_then_native_a_blocks(
    store: &SqliteStore,
    conv_id: ConversationId,
) -> Result<(), Box<dyn Error>> {
    let seeded = store.append_blocks(
        conv_id,
        &[
            config_block(ConversationConfig {
                harness: HarnessId::parse("cc")?,
                model: String::from("claude-sonnet-4-6"),
                reasoning_effort: ReasoningEffort::High,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("CLI question"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Thinking {
                content: String::from("CLI private thought"),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("CLI answer"),
                queued_from: None,
            }),
            config_block(ConversationConfig {
                harness: HarnessId::parse("native-a")?,
                model: String::from("model-a"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Native A question"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(seeded.len(), 6);
    Ok(())
}

fn push_switch_replies(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-a1")),
        },
        MockWireEvent::Thinking {
            stream_id: String::from("th-a1"),
            provider: String::from("native-a"),
            model: String::from("model-a"),
            text: String::from("Native A thought"),
            encrypted: Some(String::from("enc-a1")),
            output_position: Some(0),
        },
        MockWireEvent::Text {
            stream_id: String::from("tx-a1"),
            content: String::from("Native A answer"),
            output_position: Some(1),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-a1")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-b1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("tx-b1"),
            content: String::from("Native B answer"),
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-b1")),
        },
    ]));
}

#[tokio::test]
async fn mid_session_switching_cli_to_native_a_to_native_b_strips_foreign_reasoning()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-switch")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let (_project_id, conv_id) = seed_project_and_conversation(&store, &dir.path)?;

    let server = LoopbackMockServer::start().await?;
    let provider_a = ProviderInstanceId::parse("native-a")?;
    let provider_b = ProviderInstanceId::parse("native-b")?;
    seed_provider_instance(&store, &provider_a, ProviderKind::OpenAiCompatible, true)?;
    seed_provider_instance(&store, &provider_b, ProviderKind::OpenRouter, true)?;
    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_a.clone(), ProviderKind::OpenAiCompatible));
    providers.register_backend(server.backend(provider_b.clone(), ProviderKind::OpenRouter));
    let metadata = Arc::new(TurnMetadataStore::new());

    seed_cli_then_native_a_blocks(&store, conv_id)?;
    push_switch_replies(&server);

    let ctx_a = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_a,
        model_id: String::from("model-a"),
        wire_format: WireFormat::Responses,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(None)),
        media_cache: Arc::new(MediaFallbackCache::default()),
        tool_executor: Arc::new(NoopNativeToolExecutor),
        turn_metadata: Arc::clone(&metadata),
        store: Arc::clone(&store),
        bus: Arc::clone(&bus),
        providers: Arc::clone(&providers),
    };
    assert!(
        run_native_turn(&ctx_a, CancellationToken::new())
            .await?
            .completed
    );

    let switched = store.append_blocks(
        conv_id,
        &[
            config_block(ConversationConfig {
                harness: HarnessId::parse("native-b")?,
                model: String::from("model-b"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Native B question"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(switched.len(), 2);

    let ctx_b = NativeTurnContext {
        provider_instance_id: provider_b,
        model_id: String::from("model-b"),
        wire_format: WireFormat::ChatCompletions,
        ..ctx_a
    };
    assert!(
        run_native_turn(&ctx_b, CancellationToken::new())
            .await?
            .completed
    );

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[0].reasoning_parts().is_empty());
    assert!(recorded[1].reasoning_parts().is_empty());
    let b_texts: Vec<&str> = recorded[1]
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| p.text.as_deref())
        .collect();
    assert!(b_texts.contains(&"CLI question"));
    assert!(b_texts.contains(&"CLI answer"));
    assert!(b_texts.contains(&"Native A question"));
    assert!(b_texts.contains(&"Native A answer"));
    assert!(b_texts.contains(&"Native B question"));

    server.shutdown().await;
    Ok(())
}
