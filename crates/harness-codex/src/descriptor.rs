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

    fn canonical_model_slug(&self, wire_model_id: &str) -> beamshift_harness::CanonicalModelSlug {
        let lowered = beamshift_harness::normalize_wire_model_id(wire_model_id);
        let leaf = beamshift_harness::strip_provider_prefix(&lowered);
        let without_ctx = beamshift_harness::strip_context_window_suffix(leaf);
        beamshift_harness::CanonicalModelSlug::new(without_ctx)
    }

    fn is_native_canonical_model(
        &self,
        canonical_slug: &beamshift_harness::CanonicalModelSlug,
    ) -> bool {
        let slug = canonical_slug.as_str();
        slug.starts_with("gpt-")
            || slug.starts_with("codex-")
            || matches!(slug, "o1" | "o3" | "o4")
            || slug.starts_with("o1-")
            || slug.starts_with("o3-")
            || slug.starts_with("o4-")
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

#[cfg(test)]
mod tests {
    use beamshift_harness::HarnessDriver;

    use super::CodexDriver;

    #[test]
    fn canonicalizes_wire_slugs_and_identifies_native_models() {
        let driver = CodexDriver::new();
        let gpt = driver.canonical_model_slug("openai/gpt-5.4");
        assert_eq!(gpt.as_str(), "gpt-5.4");
        assert!(driver.is_native_canonical_model(&gpt));
        let o4 = driver.canonical_model_slug("o4-mini");
        assert_eq!(o4.as_str(), "o4-mini");
        assert!(driver.is_native_canonical_model(&o4));
        let non_native = driver.canonical_model_slug("vendor/claude-opus-5-5");
        assert_eq!(non_native.as_str(), "claude-opus-5-5");
        assert!(!driver.is_native_canonical_model(&non_native));
    }
}
