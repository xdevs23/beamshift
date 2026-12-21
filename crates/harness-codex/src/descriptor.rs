// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_harness::{
    BoxFuture, CompactSupport, DriverError, ForkSupport, HarnessCapabilities, HarnessDescriptor,
    HarnessDiscovery, HarnessDriver, HarnessEntrypoint, HarnessManifest, ImagePromptSupport,
    SessionStartSpec, StartedSession, TurnEventSink, resolve_harness_program,
};

use crate::discovery::discover_codex;
use crate::session::start_codex_session;

const CODEX_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
    id: "codex",
    label: "Codex",
    flag: "--entrypoint codex",
    package_name: None,
}];

pub const CODEX_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    id: "codex",
    display_name: "Codex",
    short_label: "Codex",
    vendor: Some("OpenAI"),
    package_name: "codex",
    binary_name: "codex",
    mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
    mcp_schema_path_prefix: None,
    terminal_entrypoints: CODEX_ENTRYPOINTS,
    accent_css_var: "--review",
    sort_order: 40,
    capabilities: HarnessCapabilities {
        fork: ForkSupport::Session {
            session_dir_copy: false,
        },
        compact: CompactSupport::InPlace {
            accepts_instructions: false,
        },
        native_session_resume: true,
        image_prompt_support: ImagePromptSupport::Always,
        loads_guest_vm_prompt_natively: false,
    },
};

#[derive(Debug, Clone, Copy)]
pub struct CodexDriver;

impl CodexDriver {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl HarnessDriver for CodexDriver {
    fn descriptor(&self) -> &'static HarnessDescriptor {
        &CODEX_DESCRIPTOR
    }

    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        Box::pin(discover_codex(program))
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        manifest: &HarnessManifest,
        events: Arc<dyn TurnEventSink>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        Box::pin(start_codex_session(spec, program, events))
    }
}
