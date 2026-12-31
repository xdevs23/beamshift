// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod attachments;
mod auth;
mod child_io;
mod commands;
mod descriptor;
mod driver;
mod effort;
mod layer;
mod manifest;
mod model_identity;
mod process;
mod system_notice;
#[cfg(feature = "terminal-session-import")]
mod terminal_sessions;
mod tool_policy;

pub use attachments::{
    EncodedImageAttachment, LocalImageAttachment, MAX_INLINE_IMAGE_BYTES,
    PreparedLocalTurnAttachments, PreparedTurnAttachments, compose_turn_text,
    compose_turn_text_from_references, prepare_turn_attachments, prepare_turn_local_images,
};
pub use auth::{
    AuthCommandOutput, HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus,
    owned_login_args, run_auth_check_command, run_auth_check_command_with_overrides,
    summarize_auth_command_output,
};
pub use beamshift_contracts::{
    HarnessId, InvalidHarnessId, MAX_HARNESS_ID_LEN, ReasoningEffortLevel,
};
pub use child_io::ChildProcess;
pub use commands::{
    COMPACT_COMMAND_NAME, SlashCommandDescriptor, compact_command_descriptor,
    format_slash_command_prompt, normalize_slash_command_name, normalize_slash_commands,
    validate_advertised_command,
};
pub use descriptor::{
    CancelSessionPolicy, CompactSupport, ForkSupport, HarnessCapabilities, HarnessDescriptor,
    HarnessEntrypoint, ImagePromptSupport,
};
pub use driver::{
    BoxFuture, DriverError, DriverTurnEvent, HarnessDiscovery, HarnessDriver, HarnessModel,
    LiveSessionHandle, SessionCommand, SessionStartSpec, SlashCommandRequest, StartedSession,
    SteerTurnRequest, TurnEventSink, TurnRequest, reply_oneshot,
};
pub use effort::{parse_effort_token, pick_preferred_effort, sort_and_dedup_efforts};
pub use layer::{DiscoveredHarnessModels, HarnessLayer, HarnessLayerError, HarnessProbeError};
pub use manifest::{
    HARNESS_MANIFEST_ENV, HarnessManifest, HarnessManifestEntry, HarnessManifestError,
};
pub use model_identity::{
    CanonicalModelSlug, HarnessModelAlias, finalize_model_aliases, normalize_claude_slug_version,
    normalize_wire_model_id, record_model_alias, split_trailing_effort_suffix,
    strip_claude_date_suffix, strip_colon_effort_suffix, strip_context_window_suffix,
    strip_provider_prefix,
};
pub use process::{
    BEAMSHIFT_MCP_BINARY_NAME, BEAMSHIFT_MCP_CONFIG_ENV_VAR, BEAMSHIFT_MCP_SERVER_NAME,
    apply_beamshift_mcp_config_env, inject_beamshift_mcp_config_env, is_beamshift_mcp_server_entry,
    is_beamshift_mcp_server_name, is_descriptor_available, is_executable_available,
    is_scoped_beamshift_mcp_server_name, resolve_harness_program, resolve_mcp_config_path,
    scoped_beamshift_mcp_server_name, validate_beamshift_mcp_config_path,
};
pub use system_notice::{
    classify_system_notice, is_standalone_vm_resource_report, is_vm_resource_notice,
};
#[cfg(feature = "terminal-session-import")]
pub use terminal_sessions::{
    DiscoveredTerminalSession, ImportedSessionVmMount, ImportedSessionVmMountRequest,
    ImportedSessionVmRule, MAX_DISCOVERY_SCAN_BYTES, MAX_IMPORT_THINKING_CHARS,
    MAX_IMPORT_TOOL_INPUT_CHARS, MAX_IMPORT_TOOL_META_CHARS, MAX_IMPORT_TOOL_OUTPUT_CHARS,
    MAX_PREVIEW_TURN_CHARS, MAX_TRANSCRIPT_PREVIEW_TURNS, MAX_TRANSCRIPT_TAIL_BYTES,
    TerminalSessionDiscoveryEnv, TerminalSessionError, TerminalSessionImportBlock,
    TerminalSessionOrigin, TerminalSessionPreviewRole, TerminalSessionPreviewTurn,
    TerminalSessionStore, TerminalSessionTranscript, agentic_vm_project_state_dir,
    bound_import_tool_meta, bound_tool_input_str, canonical_project_targets, copy_confined_file,
    deduplicate_and_sort_sessions, derive_title_from_prompt, file_modified_ms,
    finite_positive_f64_to_i64, is_valid_session_id, keep_recent_import_blocks, keep_recent_turns,
    parse_json_timestamp_ms, parse_rfc3339_millis, path_matches_targets, read_bounded_bytes,
    read_bounded_head_and_tail_lines, resolve_confined_dir, resolve_confined_regular_file,
    sanitize_preview_text, serialize_bounded_tool_input,
};
pub use tool_policy::{
    READ_ONLY_BEAMSHIFT_MCP_TOOLS, SessionToolPolicy, is_allowed_read_only_beamshift_mcp_tool,
};
