// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::sync::Arc;

#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
    HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, HarnessCapabilities,
    HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint, HarnessManifest,
    ImagePromptSupport, SessionStartSpec, StartedSession, TurnEventSink, resolve_harness_program,
};

use crate::auth::{CODEX_AUTH_SPEC, check_codex_auth};
use crate::discovery::discover_codex;
use crate::session::start_codex_session;
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::CODEX_TERMINAL_SESSION_STORE;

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
        supports_mid_turn_steer: true,
        cancel_session_policy: CancelSessionPolicy::KeepSession,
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

    fn auth_spec(&self) -> Option<HarnessAuthSpec> {
        Some(CODEX_AUTH_SPEC)
    }

    fn check_auth_with_command<'a>(
        &'a self,
        program: &'a OsStr,
        prefix_args: &'a [OsString],
        _target: HarnessAuthCheckTarget<'a>,
    ) -> BoxFuture<'a, HarnessAuthStatus> {
        Box::pin(check_codex_auth(program, prefix_args))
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

    #[cfg(feature = "terminal-session-import")]
    fn terminal_session_store(&self) -> Option<&dyn TerminalSessionStore> {
        Some(&CODEX_TERMINAL_SESSION_STORE)
    }
}
