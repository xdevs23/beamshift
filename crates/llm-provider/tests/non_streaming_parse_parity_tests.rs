// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;

use beamshift_contracts::llm::MoneyAmount;
use beamshift_llm_provider::{
    FinishReason, LlmError, ProtocolErrorDetail, parse_chat_completion_response,
    parse_responses_response,
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[test]
fn non_streaming_enforces_tool_call_count_and_byte_caps() -> TestResult {
    let mut many_chat = String::from(
        r#"{"id":"c-many","choices":[{"finish_reason":"tool_calls","message":{"tool_calls":["#,
    );
    for idx in 0..257_u32 {
        if idx > 0 {
            many_chat.push(',');
        }
        write!(
            many_chat,
            r#"{{"id":"c{idx}","function":{{"name":"f","arguments":"{{}}"}}}}"#
        )?;
    }
    many_chat.push_str(r"]}}]}");
    assert!(matches!(
        parse_chat_completion_response(many_chat.as_bytes()),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::TooManyToolCalls { limit: 256 },
            ..
        })
    ));

    let huge_val = "a".repeat(4 * 1024 * 1024 + 16);
    let huge_chat = format!(
        r#"{{"id":"c-huge","choices":[{{"finish_reason":"tool_calls","message":{{"tool_calls":[{{"id":"c0","function":{{"name":"f","arguments":"{{\"k\":\"{huge_val}\"}}"}}}}]}}}}]}}"#
    );
    assert!(matches!(
        parse_chat_completion_response(huge_chat.as_bytes()),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::ToolCallBufferOverflow { .. },
            ..
        })
    ));

    let mut many_resp = String::from(r#"{"id":"r-many","status":"completed","output":["#);
    for idx in 0..257_u32 {
        if idx > 0 {
            many_resp.push(',');
        }
        write!(
            many_resp,
            r#"{{"type":"function_call","id":"i{idx}","call_id":"c{idx}","name":"f","arguments":"{{}}"}}"#
        )?;
    }
    many_resp.push_str(r"]}");
    assert!(matches!(
        parse_responses_response(many_resp.as_bytes()),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::TooManyToolCalls { limit: 256 },
            ..
        })
    ));

    let huge_resp = format!(
        r#"{{"id":"r-huge","status":"completed","output":[{{"type":"function_call","id":"i0","call_id":"c0","name":"f","arguments":"{{\"k\":\"{huge_val}\"}}"}}]}}"#
    );
    assert!(matches!(
        parse_responses_response(huge_resp.as_bytes()),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::ToolCallBufferOverflow { .. },
            ..
        })
    ));
    Ok(())
}

#[test]
fn non_streaming_preserves_truncated_usage_and_extracts_plain_reasoning_text() -> TestResult {
    let truncated_chat = br#"{
        "id":"c-trunc",
        "choices":[{
            "finish_reason":"length",
            "message":{
                "content":"partial text",
                "tool_calls":[{"id":"c1","function":{"name":"write_file","arguments":"{\"path\":\"/tmp/x"}}]
            }
        }],
        "usage":{"prompt_tokens":100,"completion_tokens":50,"cost":0.0005}
    }"#;
    let parsed_chat = parse_chat_completion_response(truncated_chat)?;
    assert_eq!(parsed_chat.finish_reason, Some(FinishReason::Length));
    assert_eq!(parsed_chat.text.as_deref(), Some("partial text"));
    assert!(parsed_chat.tool_calls.is_empty());
    assert_eq!(parsed_chat.tool_call_errors.len(), 1);
    assert_eq!(parsed_chat.tool_call_errors[0].call_id, "c1");
    assert_eq!(
        parsed_chat.tool_call_errors[0].raw_arguments,
        "{\"path\":\"/tmp/x"
    );
    assert_eq!(
        parsed_chat
            .usage
            .as_ref()
            .and_then(|u| u.reported_cost)
            .map(|c| c.amount),
        Some(MoneyAmount::from_picos(500_000_000))
    );

    let incomplete_resp = br#"{
        "id":"r-inc",
        "status":"incomplete",
        "incomplete_details":{"reason":"max_output_tokens"},
        "output":[
            {"type":"reasoning","id":"rs1","summary":[],"content":[{"type":"reasoning_text","text":"step by step"}]},
            {"type":"message","content":[{"type":"output_text","text":"partial reply"}]},
            {"type":"function_call","id":"i1","call_id":"call_ok","name":"ok_fn","arguments":"{\"a\":1}"},
            {"type":"function_call","id":"i2","call_id":"call_cut","name":"cut_fn","arguments":"{\"a\":"}
        ],
        "usage":{"input_tokens":80,"output_tokens":40,"cost":0.00025}
    }"#;
    let parsed_resp = parse_responses_response(incomplete_resp)?;
    assert_eq!(parsed_resp.finish_reason, Some(FinishReason::Length));
    assert_eq!(parsed_resp.text.as_deref(), Some("partial reply"));
    assert_eq!(parsed_resp.reasoning.len(), 1);
    assert_eq!(
        parsed_resp.reasoning[0].text.as_deref(),
        Some("step by step")
    );
    assert_eq!(parsed_resp.tool_calls.len(), 1);
    assert_eq!(parsed_resp.tool_calls[0].call_id, "call_ok");
    assert_eq!(parsed_resp.tool_call_errors.len(), 1);
    assert_eq!(parsed_resp.tool_call_errors[0].call_id, "call_cut");
    assert_eq!(
        parsed_resp
            .usage
            .as_ref()
            .and_then(|u| u.reported_cost)
            .map(|c| c.amount),
        Some(MoneyAmount::from_picos(250_000_000))
    );

    let filtered_resp = br#"{
        "id":"r-cf",
        "status":"incomplete",
        "incomplete_details":{"reason":"content_filter"},
        "output":[]
    }"#;
    assert_eq!(
        parse_responses_response(filtered_resp)?.finish_reason,
        Some(FinishReason::ContentFilter)
    );

    let generic_incomplete = br#"{"id":"r-gen","status":"incomplete","output":[]}"#;
    assert_eq!(
        parse_responses_response(generic_incomplete)?.finish_reason,
        Some(FinishReason::Incomplete)
    );
    Ok(())
}
