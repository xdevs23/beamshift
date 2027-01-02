// SPDX-License-Identifier: AGPL-3.0-only

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_contracts::llm::Modality;
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_ledger::projection::InlineMedia;
use beamshift_store::SqliteStore;
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::draft_renderer::DraftHtmlRenderer;
use crate::mcp_tools::{self, McpToolContext, ToolContent, ToolInvocation};
use crate::subagent_manager::SubagentManager;
use crate::task_claims::ClaimRuntime;

use super::types::{NativeToolCall, NativeToolSpec};

#[derive(Debug, Clone, Default)]
pub struct NativeToolScope {
    pub principal: Option<McpPrincipal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeToolExecutionResult {
    pub content: String,
    pub inline_media: Vec<InlineMedia>,
    pub is_error: bool,
}

pub type NativeToolFuture<'a> =
    Pin<Box<dyn Future<Output = NativeToolExecutionResult> + Send + 'a>>;

pub trait NativeToolExecutor: Send + Sync {
    fn list_tools(&self, scope: &NativeToolScope) -> Vec<NativeToolSpec>;

    fn execute_tool<'a>(
        &'a self,
        scope: &'a NativeToolScope,
        call: &'a NativeToolCall,
        cancel: CancellationToken,
    ) -> NativeToolFuture<'a>;
}

#[derive(Default)]
pub struct NoopNativeToolExecutor;

impl NativeToolExecutor for NoopNativeToolExecutor {
    fn list_tools(&self, _scope: &NativeToolScope) -> Vec<NativeToolSpec> {
        Vec::new()
    }

    fn execute_tool<'a>(
        &'a self,
        _scope: &'a NativeToolScope,
        call: &'a NativeToolCall,
        _cancel: CancellationToken,
    ) -> NativeToolFuture<'a> {
        let name = call.name.clone();
        Box::pin(async move {
            NativeToolExecutionResult {
                content: format!("Tool '{name}' is not available in this session."),
                inline_media: Vec::new(),
                is_error: true,
            }
        })
    }
}

pub struct BeamshiftMcpToolHost {
    pub store: Arc<SqliteStore>,
    pub data_dir: PathBuf,
    pub bus: Arc<ChangeHub>,
    pub schedule_notify: Arc<Notify>,
    pub subagents: Arc<SubagentManager>,
    pub claim_runtime: ClaimRuntime,
    pub draft_renderer: Arc<dyn DraftHtmlRenderer>,
}

pub struct BeamshiftMcpToolExecutor {
    host: BeamshiftMcpToolHost,
}

impl BeamshiftMcpToolExecutor {
    #[must_use]
    pub const fn new(host: BeamshiftMcpToolHost) -> Self {
        Self { host }
    }
}

pub fn wire_native_tool_executor(context: &crate::routes::ServerContext) {
    let executor = Arc::new(BeamshiftMcpToolExecutor::new(BeamshiftMcpToolHost {
        store: Arc::clone(&context.store),
        data_dir: context.data_dir.clone(),
        bus: Arc::clone(&context.bus),
        schedule_notify: Arc::clone(&context.schedule_notify),
        subagents: Arc::clone(&context.subagents),
        claim_runtime: ClaimRuntime::from_context(context),
        draft_renderer: Arc::clone(&context.draft_renderer),
    }));
    tracing::debug!(
        has_spend_sink = Arc::strong_count(&context.provider_registry().spend_sink()) > 0,
        "wired Beamshift MCP native tool executor"
    );
    context.manager_runner.set_native_tool_executor(executor);
}

fn parse_tool_arguments(raw: &str) -> Result<Option<Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<Value>(trimmed)
        .map(Some)
        .map_err(|err| format!("Invalid JSON tool arguments: {err}"))
}

fn convert_mcp_result(result: mcp_tools::CallToolResult) -> NativeToolExecutionResult {
    let is_error = result.is_error.unwrap_or(false);
    let mut texts: Vec<String> = Vec::new();
    let mut inline_media: Vec<InlineMedia> = Vec::new();

    for item in result.content {
        match item {
            ToolContent::Text { text } => {
                if !text.is_empty() {
                    texts.push(text);
                }
            }
            ToolContent::Image { data, mime_type } => {
                if let Ok(decoded) = BASE64_STANDARD.decode(&data) {
                    inline_media.push(InlineMedia {
                        media_type: mime_type,
                        data: decoded,
                        display_name: Some(String::from("tool-image")),
                        modality: Modality::Image,
                    });
                } else {
                    texts.push(String::from("[Tool returned undecodable base64 image]"));
                }
            }
        }
    }

    let content = if texts.is_empty() && !inline_media.is_empty() {
        format!("[Tool returned {} inline image(s)]", inline_media.len())
    } else {
        texts.join("\n")
    };

    NativeToolExecutionResult {
        content,
        inline_media,
        is_error,
    }
}

impl NativeToolExecutor for BeamshiftMcpToolExecutor {
    fn list_tools(&self, scope: &NativeToolScope) -> Vec<NativeToolSpec> {
        let Some(principal) = scope.principal.as_ref() else {
            return Vec::new();
        };
        mcp_tools::list_tools(principal)
            .into_iter()
            .map(|def| NativeToolSpec {
                name: def.name.to_owned(),
                description: def.description.into_owned(),
                input_schema: def.input_schema,
            })
            .collect()
    }

    fn execute_tool<'a>(
        &'a self,
        scope: &'a NativeToolScope,
        call: &'a NativeToolCall,
        cancel: CancellationToken,
    ) -> NativeToolFuture<'a> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return NativeToolExecutionResult {
                    content: String::from("Cancelled."),
                    inline_media: Vec::new(),
                    is_error: true,
                };
            }
            let Some(principal) = scope.principal.as_ref() else {
                return NativeToolExecutionResult {
                    content: format!(
                        "Tool '{}' is not authorized without a project MCP principal.",
                        call.name
                    ),
                    inline_media: Vec::new(),
                    is_error: true,
                };
            };
            let args = match parse_tool_arguments(&call.input) {
                Ok(parsed) => parsed,
                Err(message) => {
                    return NativeToolExecutionResult {
                        content: message,
                        inline_media: Vec::new(),
                        is_error: true,
                    };
                }
            };
            let tool_ctx = McpToolContext {
                store: &self.host.store,
                data_dir: &self.host.data_dir,
                bus: &self.host.bus,
                schedule_notify: &self.host.schedule_notify,
                subagents: &self.host.subagents,
                claim_runtime: self.host.claim_runtime.clone(),
                draft_renderer: Arc::clone(&self.host.draft_renderer),
            };
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return NativeToolExecutionResult {
                        content: String::from("Cancelled."),
                        inline_media: Vec::new(),
                        is_error: true,
                    };
                }
                invocation = mcp_tools::call_tool(&tool_ctx, principal, &call.name, args) => invocation,
            };
            match outcome {
                ToolInvocation::Result(result) => convert_mcp_result(result),
                ToolInvocation::UnknownTool(name) => NativeToolExecutionResult {
                    content: format!("Unknown tool: {name}"),
                    inline_media: Vec::new(),
                    is_error: true,
                },
            }
        })
    }
}
