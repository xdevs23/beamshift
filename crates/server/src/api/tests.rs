// SPDX-License-Identifier: AGPL-3.0-only

use axum::http::StatusCode;
use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_daemon_protocol::protocol::DaemonErrorWire;

use super::ApiError;

#[test]
fn from_daemon_maps_unknown_error_to_internal_server_error() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unknown {
        variant: String::from("FutureFailure"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(api_error.code, "internal_error");
}

#[test]
fn from_daemon_maps_unsupported_error_to_service_unavailable() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unsupported {
        operation: String::from("FutureRpc"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(api_error.code, "daemon_operation_unsupported");
}
