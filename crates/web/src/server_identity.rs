// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::PROTOCOL_VERSION;

use crate::api::{self, ClientApiError};

// RFC 9110 section 15.5.2 (https://www.rfc-editor.org/rfc/rfc9110#section-15.5.2), checked 2026-12-08.
pub(crate) const HTTP_UNAUTHORIZED: u16 = 401;

// RFC 9110 section 15.5.4 (https://www.rfc-editor.org/rfc/rfc9110#section-15.5.4), checked 2026-12-21.
pub(crate) const HTTP_FORBIDDEN: u16 = 403;

pub(crate) fn reload_for_revoked_session() {
    if let Some(window) = web_sys::window()
        && let Err(err) = window.location().reload()
    {
        web_sys::console::warn_2(&"session reload failed".into(), &err);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerIdentityCheck {
    SameServer,
    ServerReplaced,
    SessionRevoked,
    ServerUnreachable,
}

impl ServerIdentityCheck {
    pub const fn requires_page_reload(self) -> bool {
        matches!(self, Self::ServerReplaced | Self::SessionRevoked)
    }
}

pub fn is_same_server(
    expected_boot_id: Option<&str>,
    boot_id: Option<&str>,
    protocol_version: u32,
) -> bool {
    boot_id == expected_boot_id && protocol_version == PROTOCOL_VERSION
}

pub async fn check_server_identity(expected_boot_id: Option<String>) -> ServerIdentityCheck {
    let Ok(health) = api::fetch_health().await else {
        return ServerIdentityCheck::ServerUnreachable;
    };
    if !is_same_server(
        expected_boot_id.as_deref(),
        health.boot_id.as_deref(),
        health.protocol_version,
    ) {
        return ServerIdentityCheck::ServerReplaced;
    }
    match api::fetch_voice_status().await {
        Err(ClientApiError::Server {
            status: HTTP_UNAUTHORIZED,
            ..
        }) => ServerIdentityCheck::SessionRevoked,
        Err(ClientApiError::Network) => ServerIdentityCheck::ServerUnreachable,
        Ok(_)
        | Err(
            ClientApiError::NoWindow
            | ClientApiError::RequestBuild
            | ClientApiError::InvalidResponse
            | ClientApiError::Server { .. },
        ) => ServerIdentityCheck::SameServer,
    }
}
