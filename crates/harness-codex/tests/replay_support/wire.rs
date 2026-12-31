// SPDX-License-Identifier: AGPL-3.0-only

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::ReplayError;

pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<T, ReplayError> {
    Ok(serde_json::from_str(line)?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapturedApprovalPolicy {
    Never,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CapturedSandboxMode {
    DangerFullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum CapturedSandboxPolicy {
    DangerFullAccess,
    ReadOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapturedReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapturedReasoningSummary {
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CapturedApprovalDecision {
    Decline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CapturedPermissionScope {
    Turn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CapturedElicitationAction {
    Decline,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedRequest<P> {
    pub id: u64,
    pub method: String,
    pub params: P,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedNotification {
    pub method: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum CapturedReplyId {
    Number(i64),
    Text(String),
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedResponse<R> {
    pub id: CapturedReplyId,
    pub result: R,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedErrorResponse {
    pub id: CapturedReplyId,
    pub error: CapturedErrorBody,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedErrorBody {
    pub code: i64,
    pub message: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedInitializeParams {
    pub client_info: CapturedClientInfo,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedModelListParams {
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedThreadConfig {
    #[serde(rename = "features.default_mode_request_user_input")]
    pub default_mode_request_user_input: bool,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedThreadStartParams {
    pub cwd: String,
    pub model: Option<String>,
    pub approval_policy: CapturedApprovalPolicy,
    pub sandbox: CapturedSandboxMode,
    pub config: CapturedThreadConfig,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedThreadForkParams {
    pub thread_id: String,
    #[serde(default)]
    pub last_turn_id: Option<String>,
    pub exclude_turns: bool,
    pub cwd: String,
    pub model: Option<String>,
    pub approval_policy: CapturedApprovalPolicy,
    pub sandbox: CapturedSandboxMode,
    pub config: CapturedThreadConfig,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedTurnStartParams {
    pub thread_id: String,
    pub input: Vec<CapturedUserInput>,
    pub model: Option<String>,
    pub effort: Option<CapturedReasoningEffort>,
    pub approval_policy: CapturedApprovalPolicy,
    pub sandbox_policy: CapturedSandboxPolicy,
    pub summary: CapturedReasoningSummary,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum CapturedUserInput {
    Text { text: String },
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedTurnInterruptParams {
    pub thread_id: String,
    pub turn_id: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedThreadCompactStartParams {
    pub thread_id: String,
}

#[derive(Clone, Copy)]
pub struct ExpectedTurnStart<'a> {
    pub id: u64,
    pub thread_id: &'a str,
    pub prompt: &'a str,
    pub sandbox_policy: CapturedSandboxPolicy,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedEmptyObject {}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedDecisionDecline {
    decision: CapturedApprovalDecision,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedPermissionsDecline {
    permissions: CapturedEmptyObject,
    scope: CapturedPermissionScope,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedUserInputDecline {
    answers: CapturedEmptyObject,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedElicitationDecline {
    action: CapturedElicitationAction,
    content: (),
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
enum CapturedUnexpectedItem {}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CapturedDynamicToolDecline {
    content_items: Vec<CapturedUnexpectedItem>,
    success: bool,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedLegacyApprovalDecline {
    decision: CapturedLegacyDenied,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedLegacyDenied {
    denied: CapturedLegacyRejection,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct CapturedLegacyRejection {
    rejection: String,
}

pub fn assert_initialize_handshake(lines: &[String]) -> Result<(), ReplayError> {
    let init: CapturedRequest<CapturedInitializeParams> = decode_line(&lines[0])?;
    assert_eq!(
        init,
        CapturedRequest {
            id: 1,
            method: "initialize".to_owned(),
            params: CapturedInitializeParams {
                client_info: CapturedClientInfo {
                    name: "beamshift".to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                },
            },
        }
    );
    let initialized: CapturedNotification = decode_line(&lines[1])?;
    assert_eq!(
        initialized,
        CapturedNotification {
            method: "initialized".to_owned(),
        }
    );
    Ok(())
}

pub fn assert_thread_start_line(line: &str, expected_cwd: &str) -> Result<(), ReplayError> {
    let req: CapturedRequest<CapturedThreadStartParams> = decode_line(line)?;
    assert_eq!(
        req,
        CapturedRequest {
            id: 2,
            method: "thread/start".to_owned(),
            params: CapturedThreadStartParams {
                cwd: expected_cwd.to_owned(),
                model: Some("gpt-6.1-sol".to_owned()),
                approval_policy: CapturedApprovalPolicy::Never,
                sandbox: CapturedSandboxMode::DangerFullAccess,
                config: CapturedThreadConfig {
                    default_mode_request_user_input: false,
                },
            },
        }
    );
    Ok(())
}

pub fn assert_turn_start_line(
    line: &str,
    expected: ExpectedTurnStart<'_>,
) -> Result<(), ReplayError> {
    let req: CapturedRequest<CapturedTurnStartParams> = decode_line(line)?;
    assert_eq!(
        req,
        CapturedRequest {
            id: expected.id,
            method: "turn/start".to_owned(),
            params: CapturedTurnStartParams {
                thread_id: expected.thread_id.to_owned(),
                input: vec![CapturedUserInput::Text {
                    text: expected.prompt.to_owned(),
                }],
                model: Some("gpt-6.1-sol".to_owned()),
                effort: Some(CapturedReasoningEffort::High),
                approval_policy: CapturedApprovalPolicy::Never,
                sandbox_policy: expected.sandbox_policy,
                summary: CapturedReasoningSummary::Auto,
            },
        }
    );
    Ok(())
}

pub fn assert_all_approval_decline_replies(replies: &[String]) -> Result<(), ReplayError> {
    assert_eq!(replies.len(), 9);
    assert_eq!(
        decode_line::<CapturedResponse<CapturedDecisionDecline>>(&replies[0])?,
        CapturedResponse {
            id: CapturedReplyId::Number(101),
            result: CapturedDecisionDecline {
                decision: CapturedApprovalDecision::Decline,
            },
        }
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedDecisionDecline>>(&replies[1])?,
        CapturedResponse {
            id: CapturedReplyId::Number(102),
            result: CapturedDecisionDecline {
                decision: CapturedApprovalDecision::Decline,
            },
        }
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedPermissionsDecline>>(&replies[2])?,
        CapturedResponse {
            id: CapturedReplyId::Number(103),
            result: CapturedPermissionsDecline {
                permissions: CapturedEmptyObject {},
                scope: CapturedPermissionScope::Turn,
            },
        }
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedUserInputDecline>>(&replies[3])?,
        CapturedResponse {
            id: CapturedReplyId::Number(104),
            result: CapturedUserInputDecline {
                answers: CapturedEmptyObject {},
            },
        }
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedElicitationDecline>>(&replies[4])?,
        CapturedResponse {
            id: CapturedReplyId::Text("elicit-1".to_owned()),
            result: CapturedElicitationDecline {
                action: CapturedElicitationAction::Decline,
                content: (),
            },
        }
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedDynamicToolDecline>>(&replies[5])?,
        CapturedResponse {
            id: CapturedReplyId::Number(106),
            result: CapturedDynamicToolDecline {
                content_items: Vec::new(),
                success: false,
            },
        }
    );
    let legacy_decline = |id: &str| CapturedResponse {
        id: CapturedReplyId::Text(id.to_owned()),
        result: CapturedLegacyApprovalDecline {
            decision: CapturedLegacyDenied {
                denied: CapturedLegacyRejection {
                    rejection: "Approval requests are declined in non-interactive mode.".to_owned(),
                },
            },
        },
    };
    assert_eq!(
        decode_line::<CapturedResponse<CapturedLegacyApprovalDecline>>(&replies[6])?,
        legacy_decline("exec-1")
    );
    assert_eq!(
        decode_line::<CapturedResponse<CapturedLegacyApprovalDecline>>(&replies[7])?,
        legacy_decline("patch-1")
    );
    assert_eq!(
        decode_line::<CapturedErrorResponse>(&replies[8])?,
        CapturedErrorResponse {
            id: CapturedReplyId::Text("unknown-1".to_owned()),
            error: CapturedErrorBody {
                code: -32601,
                message: "unsupported server request".to_owned(),
            },
        }
    );
    Ok(())
}
