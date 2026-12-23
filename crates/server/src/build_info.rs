// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ComponentKind, ComponentVersions};

pub const WEB_ASSETS_HASH: &str = env!("BEAMSHIFT_WEB_ASSETS_HASH");
pub const SERVER_BUILD_HASH: &str = env!("BEAMSHIFT_SERVER_BUILD_HASH");
pub const DAEMON_BUILD_HASH: &str = env!("BEAMSHIFT_DAEMON_BUILD_HASH");
pub const AGENTD_BUILD_HASH: &str = env!("BEAMSHIFT_AGENTD_BUILD_HASH");

#[must_use]
pub fn component_versions() -> ComponentVersions {
    ComponentVersions::new()
        .with_known(ComponentKind::WebAssets, WEB_ASSETS_HASH)
        .with_known(ComponentKind::Server, SERVER_BUILD_HASH)
        .with_known(ComponentKind::Daemon, DAEMON_BUILD_HASH)
        .with_known(ComponentKind::Agentd, AGENTD_BUILD_HASH)
}
