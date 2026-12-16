// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_harness::{ChildProcess, DriverError};
use serde::Serialize;
use serde_json::Value;

use crate::protocol::RpcRequestId;

const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;

#[derive(Serialize)]
struct JsonRpcResponseOut<R> {
    id: RpcRequestId,
    result: R,
}

#[derive(Serialize)]
struct JsonRpcErrorOut {
    id: RpcRequestId,
    error: JsonRpcErrorBodyOut,
}

#[derive(Serialize)]
struct JsonRpcErrorBodyOut {
    code: i64,
    message: &'static str,
}

#[derive(Serialize)]
struct EmptyObject {}

#[derive(Serialize)]
struct DeclineDecisionResponse {
    decision: &'static str,
}

#[derive(Serialize)]
struct DeclinePermissionsResponse {
    permissions: EmptyObject,
    scope: &'static str,
}

#[derive(Serialize)]
struct EmptyUserInputResponse {
    answers: EmptyObject,
}

#[derive(Serialize)]
struct DeclineElicitationResponse {
    action: &'static str,
    content: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeclineDynamicToolCallResponse {
    content_items: &'static [Value],
    success: bool,
}

#[derive(Serialize)]
struct DeniedLegacyApprovalResponse {
    decision: DeniedLegacyDecision,
}

#[derive(Serialize)]
struct DeniedLegacyDecision {
    denied: DeniedLegacyRejection,
}

#[derive(Serialize)]
struct DeniedLegacyRejection {
    rejection: &'static str,
}

pub(crate) fn encode_server_request_reply(
    id: RpcRequestId,
    method: &str,
) -> Result<String, DriverError> {
    let encoded = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            serde_json::to_string(&JsonRpcResponseOut {
                id,
                result: DeclineDecisionResponse {
                    decision: "decline",
                },
            })
        }
        "item/permissions/requestApproval" => serde_json::to_string(&JsonRpcResponseOut {
            id,
            result: DeclinePermissionsResponse {
                permissions: EmptyObject {},
                scope: "turn",
            },
        }),
        "item/tool/requestUserInput" => serde_json::to_string(&JsonRpcResponseOut {
            id,
            result: EmptyUserInputResponse {
                answers: EmptyObject {},
            },
        }),
        "mcpServer/elicitation/request" => serde_json::to_string(&JsonRpcResponseOut {
            id,
            result: DeclineElicitationResponse {
                action: "decline",
                content: None,
            },
        }),
        "item/tool/call" => serde_json::to_string(&JsonRpcResponseOut {
            id,
            result: DeclineDynamicToolCallResponse {
                content_items: &[],
                success: false,
            },
        }),
        "execCommandApproval" | "applyPatchApproval" => {
            serde_json::to_string(&JsonRpcResponseOut {
                id,
                result: DeniedLegacyApprovalResponse {
                    decision: DeniedLegacyDecision {
                        denied: DeniedLegacyRejection {
                            rejection: "Approval requests are declined in non-interactive mode.",
                        },
                    },
                },
            })
        }
        _ => serde_json::to_string(&JsonRpcErrorOut {
            id,
            error: JsonRpcErrorBodyOut {
                code: JSONRPC_METHOD_NOT_FOUND,
                message: "unsupported server request",
            },
        }),
    };
    encoded.map_err(|source| DriverError::Serialize { source })
}

pub(crate) fn reply_to_server_request(
    child: &ChildProcess,
    id: RpcRequestId,
    method: &str,
) -> Result<(), DriverError> {
    let line = encode_server_request_reply(id, method)?;
    child.send_line(line)
}
