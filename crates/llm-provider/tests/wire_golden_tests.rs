// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::llm::{Modality, ReasoningOrigin, WireFormat};
use beamshift_core::ledger::{ReasoningEffort, Role};
use beamshift_ledger::projection::{
    ContentPart, FoldedHistory, InlineMedia, NeutralMessage, ReasoningPart, ReasoningPartInput,
};
use beamshift_llm_provider::{
    AppliedRefusals, JsonSchema, LearnedRefusalFlag, LlmRequest, ReasoningEncoding,
    ReasoningRequestConfig, RequestContext, StructuredOutputSpec, ToolDefinition,
    render_chat_completions_json, render_responses_json,
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn sample_tool() -> Result<ToolDefinition, Box<dyn Error + Send + Sync>> {
    Ok(ToolDefinition {
        name: String::from("read_file"),
        description: Some(String::from("Read UTF-8 file")),
        parameters: JsonSchema::parse_str(
            r#"{"additionalProperties":false,"properties":{"path":{"type":"string"}},"required":["path"],"type":"object"}"#,
        )?,
        strict: true,
    })
}

fn sample_structured_output() -> Result<StructuredOutputSpec, Box<dyn Error + Send + Sync>> {
    Ok(StructuredOutputSpec {
        name: String::from("summary_output"),
        description: Some(String::from("Structured summary")),
        schema: JsonSchema::parse_str(
            r#"{"additionalProperties":false,"properties":{"ok":{"type":"boolean"}},"required":["ok"],"type":"object"}"#,
        )?,
        strict: true,
    })
}

fn build_chat_golden_history() -> Result<FoldedHistory, Box<dyn Error + Send + Sync>> {
    let origin = ReasoningOrigin::try_new("openai", "o3-mini")?;
    let unsealed_reasoning = ReasoningPart::try_new(ReasoningPartInput {
        origin,
        id: Some(String::from("rs_1")),
        text: Some(String::from("check file first")),
        summary: None,
        encrypted: None,
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    Ok(FoldedHistory {
        system_prefix: vec![String::from("You are concise.")],
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("Inspect chart"))],
            },
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::ReasoningPart(unsealed_reasoning),
                    ContentPart::ToolUse {
                        call_id: String::from("call_1"),
                        name: String::from("read_file"),
                        input: String::from(r#"{"path":"a.png"}"#),
                    },
                    ContentPart::ToolUse {
                        call_id: String::from("call_2"),
                        name: String::from("read_file"),
                        input: String::from(r#"{"path":"b.txt"}"#),
                    },
                ],
            },
            NeutralMessage {
                role: Role::Tool,
                parts: vec![
                    ContentPart::ToolResult {
                        call_id: String::from("call_1"),
                        content: String::from("loaded image"),
                        is_error: false,
                    },
                    ContentPart::InlineMedia(InlineMedia {
                        media_type: String::from("image/png"),
                        data: vec![0x89, 0x50, 0x4e, 0x47],
                        display_name: Some(String::from("a.png")),
                        modality: Modality::Image,
                    }),
                ],
            },
            NeutralMessage {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: String::from("call_2"),
                    content: String::from("hello text"),
                    is_error: false,
                }],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Reminder: keep brief"))],
            },
        ],
        active_compaction_cut: None,
    })
}

#[test]
fn chat_completions_golden_system_tools_group_tool_media_and_effort_reasoning() -> TestResult {
    let history = build_chat_golden_history()?;
    let ctx = RequestContext::from_opaque_scope("user:alice@example.com:conv-42")?;
    assert_eq!(ctx.identity_tag().len(), 32);
    assert!(!ctx.identity_tag().contains("alice"));

    let mut req = LlmRequest::new("o3-mini", WireFormat::ChatCompletions, history);
    req.tools = vec![sample_tool()?];
    req.response_format = Some(sample_structured_output()?);
    req.max_output_tokens = Some(1024);
    req.reasoning = Some(ReasoningRequestConfig {
        effort: Some(ReasoningEffort::High),
        enabled: None,
        encoding: ReasoningEncoding::EffortField,
        echo_reasoning_details: false,
    });
    req.context = Some(ctx.clone());

    let rendered = render_chat_completions_json(&req, &AppliedRefusals::default())?;
    let expected_prefix = concat!(
        r#"{"model":"o3-mini","messages":["#,
        r#"{"role":"system","content":"You are concise."},"#,
        r#"{"role":"user","content":"Inspect chart"},"#,
        r#"{"role":"assistant","tool_calls":["#,
        r#"{"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.png\"}"}},"#,
        r#"{"id":"call_2","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"b.txt\"}"}}"#,
        r#"],"reasoning_content":"check file first"},"#,
        r#"{"role":"tool","content":"loaded image","tool_call_id":"call_1"},"#,
        r#"{"role":"tool","content":"hello text","tool_call_id":"call_2"},"#,
        r#"{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw=="}}]},"#,
        r#"{"role":"system","content":"Reminder: keep brief"}"#,
        r#"],"stream":true,"stream_options":{"include_usage":true},"#,
        r#""tools":[{"type":"function","function":{"name":"read_file","description":"Read UTF-8 file","#,
        r#""parameters":{"additionalProperties":false,"properties":{"path":{"type":"string"}},"required":["path"],"type":"object"},"strict":true}}],"#,
        r#""response_format":{"type":"json_schema","json_schema":{"name":"summary_output","description":"Structured summary","#,
        r#""schema":{"additionalProperties":false,"properties":{"ok":{"type":"boolean"}},"required":["ok"],"type":"object"},"strict":true}},"#,
    );
    let expected_full = format!(
        "{expected_prefix}\"max_completion_tokens\":1024,\"reasoning_effort\":\"high\",\"user\":\"{}\"}}",
        ctx.identity_tag()
    );
    assert_eq!(rendered, expected_full);
    assert!(!rendered.contains("alice@example.com"));

    let with_flags = AppliedRefusals::default()
        .with_flag(LearnedRefusalFlag::LaterSystemAsUser)
        .with_flag(LearnedRefusalFlag::OmitStreamOptions);
    let rendered_flags = render_chat_completions_json(&req, &with_flags)?;
    assert!(!rendered_flags.contains("\"stream_options\""));
    assert!(rendered_flags.contains(r#"{"role":"user","content":"Reminder: keep brief"}"#));
    Ok(())
}

#[test]
fn chat_completions_enabled_reasoning_and_details_echo() -> TestResult {
    let origin = ReasoningOrigin::try_new("openrouter", "anthropic/claude-sonnet")?;
    let sealed = ReasoningPart::try_new(ReasoningPartInput {
        origin,
        id: Some(String::from("r_enc")),
        text: None,
        summary: Some(String::from("summary step")),
        encrypted: Some(String::from("enc_blob_xyz")),
        signature: Some(String::from("sig_1")),
        scheme: Some(String::from("anthropic-claude-v1")),
        output_position: Some(0),
    })?;

    let history = FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("Hello"))],
            },
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::ReasoningPart(sealed),
                    ContentPart::Text(String::from("Hi there")),
                ],
            },
        ],
        active_compaction_cut: None,
    };

    let mut req = LlmRequest::new(
        "anthropic/claude-sonnet",
        WireFormat::ChatCompletions,
        history,
    );
    req.reasoning = Some(ReasoningRequestConfig {
        effort: Some(ReasoningEffort::Medium),
        enabled: Some(true),
        encoding: ReasoningEncoding::EnabledField,
        echo_reasoning_details: true,
    });

    let rendered = render_chat_completions_json(&req, &AppliedRefusals::default())?;
    let expected = concat!(
        r#"{"model":"anthropic/claude-sonnet","messages":["#,
        r#"{"role":"user","content":"Hello"},"#,
        r#"{"role":"assistant","content":"Hi there","reasoning_details":["#,
        r#"{"type":"reasoning.encrypted","id":"r_enc","summary":"summary step","data":"enc_blob_xyz","signature":"sig_1","format":"anthropic-claude-v1"}"#,
        r#"]}],"stream":true,"stream_options":{"include_usage":true},"#,
        r#""reasoning":{"enabled":true,"effort":"medium"}}"#,
    );
    assert_eq!(rendered, expected);
    Ok(())
}

fn build_responses_golden_history() -> Result<FoldedHistory, Box<dyn Error + Send + Sync>> {
    let origin = ReasoningOrigin::try_new("openai", "gpt-5")?;
    let encrypted_reasoning = ReasoningPart::try_new(ReasoningPartInput {
        origin,
        id: Some(String::from("rs_42")),
        text: None,
        summary: Some(String::from("analyzed pdf")),
        encrypted: Some(String::from("ciphertext_abc")),
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    Ok(FoldedHistory {
        system_prefix: vec![String::from("System rules")],
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![
                    ContentPart::Text(String::from("Read PDF")),
                    ContentPart::InlineMedia(InlineMedia {
                        media_type: String::from("application/pdf"),
                        data: b"%PDF".to_vec(),
                        display_name: Some(String::from("doc.pdf")),
                        modality: Modality::Document,
                    }),
                ],
            },
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::ReasoningPart(encrypted_reasoning),
                    ContentPart::ToolUse {
                        call_id: String::from("fc_1"),
                        name: String::from("read_file"),
                        input: String::from(r#"{"path":"chart.png"}"#),
                    },
                ],
            },
            NeutralMessage {
                role: Role::Tool,
                parts: vec![
                    ContentPart::ToolResult {
                        call_id: String::from("fc_1"),
                        content: String::from("ok"),
                        is_error: false,
                    },
                    ContentPart::InlineMedia(InlineMedia {
                        media_type: String::from("image/png"),
                        data: vec![0x89, 0x50, 0x4e, 0x47],
                        display_name: Some(String::from("chart.png")),
                        modality: Modality::Image,
                    }),
                ],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Later system note"))],
            },
        ],
        active_compaction_cut: None,
    })
}

#[test]
fn responses_golden_flat_items_pdf_multipart_tool_output_and_store_false() -> TestResult {
    let history = build_responses_golden_history()?;
    let ctx = RequestContext::from_opaque_scope("tenant-99")?;
    let mut req = LlmRequest::new("gpt-5", WireFormat::Responses, history);
    req.tools = vec![sample_tool()?];
    req.response_format = Some(sample_structured_output()?);
    req.max_output_tokens = Some(2048);
    req.reasoning = Some(ReasoningRequestConfig {
        effort: Some(ReasoningEffort::Medium),
        enabled: Some(true),
        encoding: ReasoningEncoding::EffortField,
        echo_reasoning_details: false,
    });
    req.context = Some(ctx.clone());

    let rendered = render_responses_json(&req, &AppliedRefusals::default())?;
    let expected = format!(
        concat!(
            r#"{{"model":"gpt-5","instructions":"System rules","input":["#,
            r#"{{"type":"message","role":"user","content":["#,
            r#"{{"type":"input_text","text":"Read PDF"}},"#,
            r#"{{"type":"input_file","filename":"doc.pdf","file_data":"data:application/pdf;base64,JVBERg=="}}"#,
            r#"]}},"#,
            r#"{{"type":"reasoning","id":"rs_42","summary":[{{"type":"summary_text","text":"analyzed pdf"}}],"encrypted_content":"ciphertext_abc"}},"#,
            r#"{{"type":"function_call","call_id":"fc_1","name":"read_file","arguments":"{{\"path\":\"chart.png\"}}"}},"#,
            r#"{{"type":"function_call_output","call_id":"fc_1","output":["#,
            r#"{{"type":"input_text","text":"ok"}},"#,
            r#"{{"type":"input_image","image_url":"data:image/png;base64,iVBORw=="}}"#,
            r#"]}},"#,
            r#"{{"type":"message","role":"system","content":[{{"type":"input_text","text":"Later system note"}}]}}],"#,
            r#""store":false,"stream":true,"include":["reasoning.encrypted_content"],"#,
            r#""tools":[{{"type":"function","name":"read_file","description":"Read UTF-8 file","#,
            r#""parameters":{{"additionalProperties":false,"properties":{{"path":{{"type":"string"}}}},"required":["path"],"type":"object"}},"strict":true}}],"#,
            r#""text":{{"format":{{"type":"json_schema","name":"summary_output","description":"Structured summary","#,
            r#""schema":{{"additionalProperties":false,"properties":{{"ok":{{"type":"boolean"}}}},"required":["ok"],"type":"object"}},"strict":true}}}},"#,
            r#""max_output_tokens":2048,"reasoning":{{"effort":"medium","summary":"auto"}},"safety_identifier":"{}"}}"#,
        ),
        ctx.identity_tag()
    );
    assert_eq!(rendered, expected);

    let adapted = AppliedRefusals::default()
        .with_flag(LearnedRefusalFlag::ToolMediaAsUser)
        .with_flag(LearnedRefusalFlag::LaterSystemAsUser);
    let rendered_adapted = render_responses_json(&req, &adapted)?;
    assert!(rendered_adapted.contains(
        r#"{"type":"function_call_output","call_id":"fc_1","output":"ok"},{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,iVBORw=="}]},{"type":"message","role":"user","content":[{"type":"input_text","text":"Later system note"}]}"#
    ));
    Ok(())
}
