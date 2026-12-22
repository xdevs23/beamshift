// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, InvalidHarnessId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct HarnessEntrypoint {
    pub id: &'static str,
    pub label: &'static str,
    pub flag: &'static str,
    pub package_name: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ForkSupport {
    Unsupported,
    Session { session_dir_copy: bool },
    Entry { session_dir_copy: bool },
}

impl ForkSupport {
    #[must_use]
    pub const fn supports_native_fork(self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    #[must_use]
    pub const fn supports_entry_fork(self) -> bool {
        matches!(self, Self::Entry { .. })
    }

    #[must_use]
    pub const fn requires_session_dir_copy(self) -> bool {
        match self {
            Self::Unsupported => false,
            Self::Session { session_dir_copy } | Self::Entry { session_dir_copy } => {
                session_dir_copy
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CompactSupport {
    Unsupported,
    HandoffOnly,
    InPlace { accepts_instructions: bool },
}

impl CompactSupport {
    #[must_use]
    pub const fn supports_handoff_compact(self) -> bool {
        !matches!(self, Self::Unsupported)
    }

    #[must_use]
    pub const fn supports_in_place_compact(self) -> bool {
        matches!(self, Self::InPlace { .. })
    }

    #[must_use]
    pub const fn in_place_accepts_instructions(self) -> bool {
        matches!(
            self,
            Self::InPlace {
                accepts_instructions: true,
            }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImagePromptSupport {
    Always,
    Negotiated,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelSessionPolicy {
    KeepSession,
    RecycleSession,
}

impl CancelSessionPolicy {
    #[must_use]
    pub const fn recycles_session(self) -> bool {
        matches!(self, Self::RecycleSession)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    pub fork: ForkSupport,
    pub compact: CompactSupport,
    pub native_session_resume: bool,
    pub image_prompt_support: ImagePromptSupport,
    pub loads_guest_vm_prompt_natively: bool,
    pub supports_mid_turn_steer: bool,
    pub cancel_session_policy: CancelSessionPolicy,
}

impl HarnessCapabilities {
    #[must_use]
    pub const fn recycle_session_after_cancel(self) -> bool {
        self.cancel_session_policy.recycles_session()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct HarnessDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub short_label: &'static str,
    pub vendor: Option<&'static str>,
    pub package_name: &'static str,
    pub binary_name: &'static str,
    pub mcp_config_env_var: Option<&'static str>,
    pub mcp_schema_path_prefix: Option<&'static str>,
    pub terminal_entrypoints: &'static [HarnessEntrypoint],
    pub accent_css_var: &'static str,
    pub sort_order: u16,
    pub capabilities: HarnessCapabilities,
}

impl HarnessDescriptor {
    pub fn harness_id(&self) -> Result<HarnessId, InvalidHarnessId> {
        HarnessId::parse(self.id)
    }

    #[must_use]
    pub fn matches_entrypoint(&self, entrypoint_id: &str) -> bool {
        let trimmed = entrypoint_id.trim();
        self.terminal_entrypoints
            .iter()
            .any(|entry| entry.id == trimmed)
    }
}
