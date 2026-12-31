// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use beamshift_actor::lock_unpoison;
use beamshift_confined_fs::{ConfinedDir, ConfinedFileMoveError, ConfinedPathError};
use beamshift_core::access::{
    AccessLinkId, AccessStore, EffectiveRolePermissions, McpSubjectKind, Permission, RoleId,
};
use beamshift_core::board::{TaskId, TaskStatus, TaskTrack};
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::mcp_auth::{
    McpPermission, McpPrincipal, McpRole, McpSubject, McpTabScope, SubagentMcpBroker,
    SubagentTokenRequest,
};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{MAX_SUBAGENT_DEPTH, SubagentAttenuationError, SubagentId};
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner, TabState};
use beamshift_guest_wire::{MCP_API_PATH, MCP_BOARD_EVENTS_API_PATH, McpBridgeConfig};
use beamshift_store::SqliteStore;
use jsonwebtoken::errors::ErrorKind as JwtErrorKind;
use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, decode_header, encode,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::task;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::guest_credentials::{
    CredentialOwner, GuestCredentialsError, GuestCredentialsHandle, GuestService, SweepScope,
};
use crate::private_files::{
    PreviousAccess, create_private_dir, read_private_file, write_private_file_atomic,
};

const SIGNING_KEY_FILE_NAME: &str = "mcp-signing-key";
const JWT_ISSUER: &str = "beamshift";
const JWT_TYP_JWT: &str = "JWT";
const SIGNING_KEY_LEN: usize = 32;
const MAX_MCP_CONFIG_BYTES: u64 = 64 * 1024;

pub struct McpSigningKey([u8; SIGNING_KEY_LEN]);

impl fmt::Debug for McpSigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("McpSigningKey(<redacted>)")
    }
}

struct SignedMcpToken(String);

impl SignedMcpToken {
    fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SignedMcpToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SignedMcpToken(<redacted>)")
    }
}

#[derive(Debug)]
pub enum McpAuthError {
    ReadSigningKey {
        path: PathBuf,
        source: io::Error,
    },
    WriteSigningKey {
        path: PathBuf,
        source: io::Error,
    },
    InvalidSigningKey {
        path: PathBuf,
    },
    RandomKey {
        source: getrandom::Error,
    },
    EncodeToken {
        source: jsonwebtoken::errors::Error,
    },
    EncodeConfig {
        source: serde_json::Error,
    },
    DecodeConfig {
        source: serde_json::Error,
    },
    Credentials(GuestCredentialsError),
    Attenuation(SubagentAttenuationError),
    SubagentConfigDir {
        path: PathBuf,
        source: ConfinedPathError,
    },
    SubagentConfigTarget {
        path: PathBuf,
        source: ConfinedPathError,
    },
    ReadSubagentConfig {
        path: PathBuf,
        source: io::Error,
    },
    ConfigTooLarge {
        path: PathBuf,
        limit_bytes: u64,
    },
    WriteSubagentConfig {
        path: PathBuf,
        source: io::Error,
    },
    ReplaceSubagentConfig {
        path: PathBuf,
        source: ConfinedFileMoveError,
    },
    BlockingTask {
        source: task::JoinError,
    },
    InvalidTokenFormat,
    InvalidSignature,
    InvalidHeader,
    InvalidClaims,
    Revoked,
}

impl fmt::Display for McpAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadSigningKey { path, .. } => {
                write!(
                    formatter,
                    "failed to read MCP signing key {}",
                    path.display()
                )
            }
            Self::WriteSigningKey { path, .. } => {
                write!(
                    formatter,
                    "failed to write MCP signing key {}",
                    path.display()
                )
            }
            Self::InvalidSigningKey { path } => {
                write!(formatter, "MCP signing key {} is malformed", path.display())
            }
            Self::RandomKey { .. } => formatter.write_str("failed to generate MCP signing key"),
            Self::EncodeToken { .. } => formatter.write_str("failed to encode MCP JWT"),
            Self::EncodeConfig { .. } => formatter.write_str("failed to encode MCP config"),
            Self::DecodeConfig { .. } => formatter.write_str("failed to decode MCP config"),
            Self::Credentials(err) => write!(formatter, "MCP credential storage failed: {err}"),
            Self::Attenuation(err) => write!(formatter, "subagent MCP attenuation failed: {err}"),
            Self::SubagentConfigDir { path, source } => {
                write!(
                    formatter,
                    "invalid subagent MCP config directory {}: {source}",
                    path.display()
                )
            }
            Self::SubagentConfigTarget { path, source } => {
                write!(
                    formatter,
                    "invalid subagent MCP config target {}: {source}",
                    path.display()
                )
            }
            Self::ReadSubagentConfig { path, .. } => {
                write!(
                    formatter,
                    "failed to read subagent MCP config {}",
                    path.display()
                )
            }
            Self::ConfigTooLarge { path, limit_bytes } => {
                write!(
                    formatter,
                    "subagent MCP config {} exceeds the {limit_bytes}-byte limit",
                    path.display()
                )
            }
            Self::WriteSubagentConfig { path, .. } => {
                write!(
                    formatter,
                    "failed to write subagent MCP config {}",
                    path.display()
                )
            }
            Self::ReplaceSubagentConfig { path, source } => {
                write!(
                    formatter,
                    "failed to replace subagent MCP config {}: {source}",
                    path.display()
                )
            }
            Self::BlockingTask { .. } => {
                formatter.write_str("MCP credential I/O task terminated abnormally")
            }
            Self::InvalidTokenFormat => formatter.write_str("invalid MCP token format"),
            Self::InvalidSignature => formatter.write_str("invalid MCP token signature"),
            Self::InvalidHeader => formatter.write_str("invalid MCP token header"),
            Self::InvalidClaims => formatter.write_str("invalid MCP token claims"),
            Self::Revoked => formatter.write_str("MCP token is revoked or unknown"),
        }
    }
}

impl Error for McpAuthError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadSigningKey { source, .. }
            | Self::WriteSigningKey { source, .. }
            | Self::ReadSubagentConfig { source, .. }
            | Self::WriteSubagentConfig { source, .. } => Some(source),
            Self::RandomKey { source } => Some(source),
            Self::EncodeToken { source } => Some(source),
            Self::EncodeConfig { source } | Self::DecodeConfig { source } => Some(source),
            Self::Credentials(source) => Some(source),
            Self::Attenuation(source) => Some(source),
            Self::SubagentConfigDir { source, .. } | Self::SubagentConfigTarget { source, .. } => {
                Some(source)
            }
            Self::ReplaceSubagentConfig { source, .. } => Some(source),
            Self::BlockingTask { source } => Some(source),
            Self::InvalidSigningKey { .. }
            | Self::ConfigTooLarge { .. }
            | Self::InvalidTokenFormat
            | Self::InvalidSignature
            | Self::InvalidHeader
            | Self::InvalidClaims
            | Self::Revoked => None,
        }
    }
}

pub fn load_or_create_signing_key(data_dir: &Path) -> Result<McpSigningKey, McpAuthError> {
    let path = data_dir.join(SIGNING_KEY_FILE_NAME);
    match read_private_file(&path) {
        Ok(content) => {
            warn_if_access_was_shared(&path, &content.previous_access);
            let key = decode_signing_key_hex(&content.bytes)
                .ok_or(McpAuthError::InvalidSigningKey { path })?;
            Ok(McpSigningKey(key))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let previous_access =
                create_private_dir(data_dir).map_err(|source| McpAuthError::WriteSigningKey {
                    path: path.clone(),
                    source,
                })?;
            warn_if_access_was_shared(data_dir, &previous_access);
            let mut key = [0_u8; SIGNING_KEY_LEN];
            getrandom::fill(&mut key).map_err(|source| McpAuthError::RandomKey { source })?;
            let encoded = format!("{}\n", encode_lower_hex(&key));
            write_private_file_atomic(&path, encoded.as_bytes())
                .map_err(|source| McpAuthError::WriteSigningKey { path, source })?;
            Ok(McpSigningKey(key))
        }
        Err(source) => Err(McpAuthError::ReadSigningKey { path, source }),
    }
}

fn warn_if_access_was_shared(path: &Path, previous_access: &PreviousAccess) {
    if let PreviousAccess::Shared { mode } = previous_access {
        warn!(
            path = %path.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to this MCP storage path, which is now restricted to its owner"
        );
    }
}

#[derive(Debug, Clone)]
pub struct McpAccessPolicy {
    pub role_id: Option<RoleId>,
    pub link_id: Option<AccessLinkId>,
    pub effective: Arc<EffectiveRolePermissions>,
}

impl McpAccessPolicy {
    #[must_use]
    pub fn bound(
        role_id: RoleId,
        link_id: Option<AccessLinkId>,
        effective: Arc<EffectiveRolePermissions>,
    ) -> Self {
        Self {
            role_id: Some(role_id),
            link_id,
            effective,
        }
    }

    #[must_use]
    pub fn fail_closed() -> Self {
        Self {
            role_id: None,
            link_id: None,
            effective: Arc::new(EffectiveRolePermissions::default()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveAccessBinding {
    Role {
        role_id: RoleId,
        link_id: Option<AccessLinkId>,
    },
    FailClosed,
    Unconstrained,
}

#[derive(Serialize, Deserialize)]
struct JwtClaims {
    iss: String,
    jti: String,
    sub: String,
    project_id: String,
    role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_id: Option<i64>,
    author_label: String,
    perms: Vec<String>,
    tracks: Vec<String>,
    target_statuses: Vec<String>,
    #[serde(default)]
    subtask_target_statuses: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task_id: Option<i64>,
    #[serde(default)]
    subagent_depth: u32,
    iat: i64,
}

struct ActiveSession {
    project_id: ProjectId,
    subject: McpSubject,
    role: McpRole,
    access_binding: LiveAccessBinding,
    scoped_task_id: Option<TaskId>,
    subagent_depth: u32,
    active_tab: Option<TabId>,
    vm_id: Option<String>,
    write_seq: u64,
}

struct SessionRegistration {
    jti: String,
    subject: McpSubject,
    role: McpRole,
    access_binding: LiveAccessBinding,
    scoped_task_id: Option<TaskId>,
    subagent_depth: u32,
    project_id: ProjectId,
    write_seq: u64,
}

struct PendingProjectTab {
    project_id: ProjectId,
    author_label: String,
    policy: Option<McpAccessPolicy>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentConfigLocation {
    anchor_dir: PathBuf,
    rel_subdirs: Vec<OsString>,
    file_name: OsString,
}

impl SubagentConfigLocation {
    fn display_path(&self) -> PathBuf {
        let mut path = self.anchor_dir.clone();
        for segment in &self.rel_subdirs {
            path.push(segment);
        }
        path.push(&self.file_name);
        path
    }
}

struct SubagentSessionEntry {
    parent_conversation_id: ConversationId,
    parent_subagent: Option<SubagentId>,
    jti: String,
    config_location: SubagentConfigLocation,
}

#[derive(Default)]
struct SessionRegistry {
    by_jti: HashMap<String, ActiveSession>,
    jti_by_tab: HashMap<TabId, String>,
    jti_by_vm: HashMap<String, String>,
    jti_by_manager: HashMap<ConversationId, String>,
    jti_by_subagent: HashMap<SubagentId, SubagentSessionEntry>,
    subagents_by_manager: HashMap<ConversationId, HashSet<SubagentId>>,
    children_by_subagent: HashMap<SubagentId, HashSet<SubagentId>>,
    pending_project_tabs: HashMap<TabId, PendingProjectTab>,
}

impl SessionRegistry {
    fn has_newer_write(&self, jti: Option<&String>, write_seq: u64) -> bool {
        jti.and_then(|key| self.by_jti.get(key))
            .is_some_and(|session| write_seq < session.write_seq)
    }

    fn register_tab(&mut self, tab_id: &TabId, reg: SessionRegistration) {
        if self.has_newer_write(self.jti_by_tab.get(tab_id), reg.write_seq) {
            debug!(
                tab = %tab_id,
                write_seq = reg.write_seq,
                "skipping stale MCP tab session registration"
            );
            return;
        }
        self.forget_pending_project_tab(tab_id);
        if let Some(replaced_jti) = self.jti_by_tab.insert(tab_id.clone(), reg.jti.clone())
            && replaced_jti != reg.jti
            && self.by_jti.remove(&replaced_jti).is_some()
        {
            self.jti_by_vm
                .retain(|_, bound_jti| bound_jti != &replaced_jti);
        }
        let session = ActiveSession {
            project_id: reg.project_id,
            subject: reg.subject,
            role: reg.role,
            access_binding: reg.access_binding,
            scoped_task_id: reg.scoped_task_id,
            subagent_depth: reg.subagent_depth,
            active_tab: Some(tab_id.clone()),
            vm_id: None,
            write_seq: reg.write_seq,
        };
        if self.by_jti.insert(reg.jti, session).is_some() {
            warn!(tab = %tab_id, "replaced an existing MCP session binding");
        }
    }

    fn register_vm_session(&mut self, tab_id: &TabId, vm_id: &str, reg: SessionRegistration) {
        if self.has_newer_write(self.jti_by_vm.get(vm_id), reg.write_seq)
            || self.has_newer_write(self.jti_by_tab.get(tab_id), reg.write_seq)
        {
            debug!(
                tab = %tab_id,
                %vm_id,
                write_seq = reg.write_seq,
                "skipping stale MCP VM session registration"
            );
            return;
        }
        self.forget_pending_project_tab(tab_id);
        if let Some(prev_vm_jti) = self.jti_by_vm.insert(vm_id.to_owned(), reg.jti.clone())
            && prev_vm_jti != reg.jti
            && self.by_jti.remove(&prev_vm_jti).is_some()
        {
            self.jti_by_tab
                .retain(|_, bound_jti| bound_jti != &prev_vm_jti);
        }
        if let Some(prev_tab_jti) = self.jti_by_tab.insert(tab_id.clone(), reg.jti.clone())
            && prev_tab_jti != reg.jti
            && self.by_jti.remove(&prev_tab_jti).is_some()
        {
            self.jti_by_vm
                .retain(|_, bound_jti| bound_jti != &prev_tab_jti);
        }
        let session = ActiveSession {
            project_id: reg.project_id,
            subject: reg.subject,
            role: reg.role,
            access_binding: reg.access_binding,
            scoped_task_id: reg.scoped_task_id,
            subagent_depth: reg.subagent_depth,
            active_tab: Some(tab_id.clone()),
            vm_id: Some(vm_id.to_owned()),
            write_seq: reg.write_seq,
        };
        if self.by_jti.insert(reg.jti, session).is_some() {
            warn!(tab = %tab_id, %vm_id, "replaced an existing MCP VM session binding");
        }
    }

    fn revoke_vm(&mut self, vm_id: &str) {
        let Some(jti) = self.jti_by_vm.remove(vm_id) else {
            return;
        };
        self.jti_by_tab.retain(|_, bound_jti| bound_jti != &jti);
        if self.by_jti.remove(&jti).is_none() {
            debug!(%vm_id, "MCP VM session already removed");
        }
    }

    fn register_manager_conversation(&mut self, conv_id: ConversationId, reg: SessionRegistration) {
        if self.has_newer_write(self.jti_by_manager.get(&conv_id), reg.write_seq) {
            debug!(
                conversation_id = conv_id.as_i64(),
                write_seq = reg.write_seq,
                "skipping stale MCP manager session registration"
            );
            return;
        }
        if let Some(replaced_jti) = self.jti_by_manager.insert(conv_id, reg.jti.clone())
            && replaced_jti != reg.jti
            && self.by_jti.remove(&replaced_jti).is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "replaced previous MCP manager session"
            );
        }
        let session = ActiveSession {
            project_id: reg.project_id,
            subject: reg.subject,
            role: reg.role,
            access_binding: reg.access_binding,
            scoped_task_id: reg.scoped_task_id,
            subagent_depth: reg.subagent_depth,
            active_tab: None,
            vm_id: None,
            write_seq: reg.write_seq,
        };
        if self.by_jti.insert(reg.jti, session).is_some() {
            warn!(
                conversation_id = conv_id.as_i64(),
                "replaced an existing MCP manager session binding"
            );
        }
    }

    fn update_manager_conversation_binding(
        &mut self,
        conv_id: ConversationId,
        binding: LiveAccessBinding,
    ) {
        if let Some(jti) = self.jti_by_manager.get(&conv_id).cloned()
            && let Some(session) = self.by_jti.get_mut(&jti)
        {
            session.access_binding = binding;
        }
        if let Some(subagent_ids) = self.subagents_by_manager.get(&conv_id).cloned() {
            for subagent_id in subagent_ids {
                if let Some(entry) = self.jti_by_subagent.get(&subagent_id)
                    && let Some(session) = self.by_jti.get_mut(&entry.jti)
                {
                    session.access_binding = binding;
                }
            }
        }
    }

    fn revoke_manager_conversation(
        &mut self,
        conv_id: ConversationId,
    ) -> Vec<SubagentConfigLocation> {
        if let Some(jti) = self.jti_by_manager.remove(&conv_id)
            && self.by_jti.remove(&jti).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "MCP manager session already removed"
            );
        }
        let mut config_locations = Vec::new();
        if let Some(subagent_ids) = self.subagents_by_manager.remove(&conv_id) {
            for subagent_id in subagent_ids {
                config_locations.extend(self.revoke_subagent(subagent_id));
            }
        }
        config_locations
    }

    fn ensure_subagent_parent_active(
        &self,
        parent: &McpPrincipal,
        parent_conversation_id: ConversationId,
    ) -> Result<(), McpAuthError> {
        let parent_subagent = self.validate_subagent_parent(parent, parent_conversation_id)?;
        debug!(
            parent_conversation_id = parent_conversation_id.as_i64(),
            parent_subagent_id = parent_subagent.map(SubagentId::as_i64),
            "verified active parent principal before provisioning subagent MCP token"
        );
        Ok(())
    }

    fn validate_subagent_parent(
        &self,
        parent: &McpPrincipal,
        parent_conversation_id: ConversationId,
    ) -> Result<Option<SubagentId>, McpAuthError> {
        let Some(session) = self.by_jti.get(&parent.jti) else {
            return Err(McpAuthError::Revoked);
        };
        if session.project_id != parent.project_id
            || session.subject != parent.sub
            || session.role != parent.role
            || session.scoped_task_id != parent.scoped_task_id
            || session.subagent_depth != parent.subagent_depth
        {
            return Err(McpAuthError::InvalidClaims);
        }
        match &parent.sub {
            McpSubject::ManagerConversation(conv_id) | McpSubject::CodingConversation(conv_id) => {
                if *conv_id != parent_conversation_id {
                    return Err(McpAuthError::InvalidClaims);
                }
                Ok(None)
            }
            McpSubject::Subagent(parent_subagent_id) => {
                let Some(entry) = self.jti_by_subagent.get(parent_subagent_id) else {
                    return Err(McpAuthError::Revoked);
                };
                if entry.jti != parent.jti {
                    return Err(McpAuthError::Revoked);
                }
                if entry.parent_conversation_id != parent_conversation_id {
                    return Err(McpAuthError::InvalidClaims);
                }
                Ok(Some(*parent_subagent_id))
            }
            McpSubject::Tab(_) | McpSubject::Vm(_) => Err(McpAuthError::InvalidClaims),
        }
    }

    fn unlink_subagent_from_parents(
        &mut self,
        subagent_id: SubagentId,
        parent_conversation_id: ConversationId,
        parent_subagent: Option<SubagentId>,
    ) {
        if let Some(children) = self.subagents_by_manager.get_mut(&parent_conversation_id) {
            children.retain(|&id| id != subagent_id);
            if children.is_empty() {
                self.subagents_by_manager
                    .retain(|&conv_id, _| conv_id != parent_conversation_id);
            }
        }
        if let Some(parent_sid) = parent_subagent
            && let Some(siblings) = self.children_by_subagent.get_mut(&parent_sid)
        {
            siblings.retain(|&id| id != subagent_id);
            if siblings.is_empty() {
                self.children_by_subagent
                    .retain(|&sid, _| sid != parent_sid);
            }
        }
    }

    fn insert_subagent_session(
        &mut self,
        parent_conversation_id: ConversationId,
        parent_subagent: Option<SubagentId>,
        subagent_id: SubagentId,
        config_location: SubagentConfigLocation,
        reg: SessionRegistration,
    ) -> Option<SubagentConfigLocation> {
        let mut replaced_location = None;
        if let Some(previous) = self.jti_by_subagent.remove(&subagent_id) {
            if previous.jti != reg.jti && self.by_jti.remove(&previous.jti).is_some() {
                debug!(
                    subagent_id = subagent_id.as_i64(),
                    "replaced previous MCP subagent session"
                );
            }
            self.unlink_subagent_from_parents(
                subagent_id,
                previous.parent_conversation_id,
                previous.parent_subagent,
            );
            if previous.config_location != config_location {
                replaced_location = Some(previous.config_location);
            }
        }
        self.subagents_by_manager
            .entry(parent_conversation_id)
            .or_default()
            .extend([subagent_id]);
        if let Some(parent_sid) = parent_subagent {
            self.children_by_subagent
                .entry(parent_sid)
                .or_default()
                .extend([subagent_id]);
        }
        self.jti_by_subagent.extend([(
            subagent_id,
            SubagentSessionEntry {
                parent_conversation_id,
                parent_subagent,
                jti: reg.jti.clone(),
                config_location,
            },
        )]);
        let session = ActiveSession {
            project_id: reg.project_id,
            subject: reg.subject,
            role: reg.role,
            access_binding: reg.access_binding,
            scoped_task_id: reg.scoped_task_id,
            subagent_depth: reg.subagent_depth,
            active_tab: None,
            vm_id: None,
            write_seq: reg.write_seq,
        };
        if self.by_jti.insert(reg.jti, session).is_some() {
            warn!(
                subagent_id = subagent_id.as_i64(),
                "replaced an existing MCP subagent session binding"
            );
        }
        replaced_location
    }

    fn register_subagent_if_parent_active(
        &mut self,
        parent: &McpPrincipal,
        parent_conversation_id: ConversationId,
        subagent_id: SubagentId,
        config_location: SubagentConfigLocation,
        mut reg: SessionRegistration,
    ) -> Result<Option<SubagentConfigLocation>, McpAuthError> {
        let parent_subagent = self.validate_subagent_parent(parent, parent_conversation_id)?;
        if let Some(parent_session) = self.by_jti.get(&parent.jti) {
            reg.access_binding = parent_session.access_binding;
        }
        Ok(self.insert_subagent_session(
            parent_conversation_id,
            parent_subagent,
            subagent_id,
            config_location,
            reg,
        ))
    }

    fn register_adopted_subagent(
        &mut self,
        parent_conversation_id: ConversationId,
        parent_subagent: Option<SubagentId>,
        subagent_id: SubagentId,
        config_location: SubagentConfigLocation,
        mut reg: SessionRegistration,
    ) -> Result<(), McpAuthError> {
        let Some(manager_jti) = self.jti_by_manager.get(&parent_conversation_id) else {
            return Err(McpAuthError::Revoked);
        };
        let Some(manager_session) = self.by_jti.get(manager_jti) else {
            return Err(McpAuthError::Revoked);
        };
        let inherited_binding = manager_session.access_binding;
        if manager_session.project_id != reg.project_id || manager_session.role != reg.role {
            return Err(McpAuthError::InvalidClaims);
        }
        if let Some(parent_sid) = parent_subagent {
            let Some(parent_entry) = self.jti_by_subagent.get(&parent_sid) else {
                return Err(McpAuthError::Revoked);
            };
            let Some(parent_session) = self.by_jti.get(&parent_entry.jti) else {
                return Err(McpAuthError::Revoked);
            };
            if parent_entry.parent_conversation_id != parent_conversation_id
                || parent_session.project_id != reg.project_id
                || parent_session.role != reg.role
                || parent_session.subagent_depth.checked_add(1) != Some(reg.subagent_depth)
            {
                return Err(McpAuthError::InvalidClaims);
            }
        } else if reg.subagent_depth != 1 {
            return Err(McpAuthError::InvalidClaims);
        }
        reg.access_binding = inherited_binding;
        if self
            .insert_subagent_session(
                parent_conversation_id,
                parent_subagent,
                subagent_id,
                config_location,
                reg,
            )
            .is_some()
        {
            debug!(
                subagent_id = subagent_id.as_i64(),
                "replaced previous config path when adopting subagent MCP session"
            );
        }
        Ok(())
    }

    fn revoke_subagent(&mut self, root_id: SubagentId) -> Vec<SubagentConfigLocation> {
        let mut stack = vec![root_id];
        let mut visited = HashSet::new();
        let mut config_locations = Vec::new();
        while let Some(current_id) = stack.pop() {
            if !visited.insert(current_id) {
                continue;
            }
            if let Some(children) = self.children_by_subagent.remove(&current_id) {
                stack.extend(children);
            }
            if let Some(entry) = self.jti_by_subagent.remove(&current_id) {
                self.unlink_subagent_from_parents(
                    current_id,
                    entry.parent_conversation_id,
                    entry.parent_subagent,
                );
                if self.by_jti.remove(&entry.jti).is_none() {
                    debug!(
                        subagent_id = current_id.as_i64(),
                        "MCP subagent session already removed"
                    );
                }
                config_locations.push(entry.config_location);
            }
        }
        config_locations
    }

    fn remember_pending_project_tab(
        &mut self,
        tab_id: &TabId,
        project_id: &ProjectId,
        author_label: String,
        policy: Option<McpAccessPolicy>,
    ) {
        if self.jti_by_tab.contains_key(tab_id) {
            return;
        }
        if self
            .pending_project_tabs
            .insert(
                tab_id.clone(),
                PendingProjectTab {
                    project_id: project_id.clone(),
                    author_label,
                    policy,
                },
            )
            .is_some()
        {
            debug!(tab = %tab_id, "updated pending booting project tab MCP context");
        }
    }

    fn forget_pending_project_tab(&mut self, tab_id: &TabId) {
        self.pending_project_tabs.retain(|id, _| id != tab_id);
    }

    fn bound_tabs(&self) -> HashSet<TabId> {
        self.jti_by_tab
            .keys()
            .chain(self.pending_project_tabs.keys())
            .chain(
                self.by_jti
                    .values()
                    .filter_map(|session| session.active_tab.as_ref()),
            )
            .cloned()
            .collect()
    }

    fn forget_tabs(&mut self, stale_tabs: &HashSet<TabId>, live_vm_ids: &HashSet<&str>) {
        self.jti_by_tab
            .retain(|tab_id, _| !stale_tabs.contains(tab_id));
        self.pending_project_tabs
            .retain(|tab_id, _| !stale_tabs.contains(tab_id));
        self.by_jti.retain(|_, session| {
            let Some(tab_id) = session.active_tab.as_ref() else {
                return true;
            };
            !stale_tabs.contains(tab_id)
                || session
                    .vm_id
                    .as_deref()
                    .is_some_and(|vm_id| live_vm_ids.contains(vm_id))
        });
        let by_jti = &self.by_jti;
        self.jti_by_vm.retain(|_, jti| by_jti.contains_key(jti));
    }

    fn forget_unreferenced(&mut self) {
        let referenced: HashSet<&String> = self
            .jti_by_tab
            .values()
            .chain(self.jti_by_vm.values())
            .chain(self.jti_by_manager.values())
            .chain(self.jti_by_subagent.values().map(|entry| &entry.jti))
            .collect();
        self.by_jti.retain(|jti, _| referenced.contains(jti));
    }
}

#[must_use]
pub fn attenuate_mcp_permissions_for_role(
    base: &[McpPermission],
    effective: &EffectiveRolePermissions,
    project_id: &ProjectId,
) -> Vec<McpPermission> {
    let can_read_board = effective.allows_project(Permission::ProjectBoardRead, project_id);
    let can_write_board = effective.allows_project(Permission::ProjectBoardWrite, project_id);
    let can_write_manager = effective.allows_project(Permission::ProjectManagerWrite, project_id);
    let can_read_files = effective.allows_project(Permission::ProjectFilesRead, project_id);
    base.iter()
        .copied()
        .filter(|perm| match perm {
            McpPermission::BoardTasksRead
            | McpPermission::BoardMilestonesRead
            | McpPermission::BoardCommentsRead
            | McpPermission::BoardEvidenceRead
            | McpPermission::BoardRequestsRead
            | McpPermission::BoardDraftsRead => can_read_board,
            McpPermission::BoardTasksCreate
            | McpPermission::BoardTasksEditFields
            | McpPermission::BoardTasksMoveStatus
            | McpPermission::BoardTasksSetTrack
            | McpPermission::BoardTasksClaim
            | McpPermission::BoardMilestonesWrite
            | McpPermission::BoardCommentsCreate
            | McpPermission::BoardCommentsReply
            | McpPermission::BoardEvidenceWrite
            | McpPermission::BoardRequestsCreate
            | McpPermission::BoardDraftsWrite
            | McpPermission::BoardSnippetsWrite => can_write_board,
            McpPermission::SchedulesManageOwn => can_write_manager,
            McpPermission::GitRead | McpPermission::FilesRead => can_read_files,
            McpPermission::SubagentsManage | McpPermission::SubagentSubmitResult => true,
        })
        .collect()
}

fn apply_access_policy(
    principal: &mut McpPrincipal,
    notify_enabled: &mut bool,
    policy: Option<&McpAccessPolicy>,
    fail_closed_when_missing: bool,
) -> LiveAccessBinding {
    match policy {
        Some(policy) => {
            principal.role_id = policy.role_id;
            principal.link_id = policy.link_id;
            let base: Vec<McpPermission> = principal.permissions.iter().copied().collect();
            let attenuated = attenuate_mcp_permissions_for_role(
                &base,
                policy.effective.as_ref(),
                &principal.project_id,
            );
            principal.permissions = attenuated.into_iter().collect();
            if !policy
                .effective
                .allows_project(Permission::ProjectBoardRead, &principal.project_id)
            {
                *notify_enabled = false;
            }
            match policy.role_id {
                Some(role_id) => LiveAccessBinding::Role {
                    role_id,
                    link_id: policy.link_id,
                },
                None if fail_closed_when_missing => LiveAccessBinding::FailClosed,
                None => LiveAccessBinding::Unconstrained,
            }
        }
        None if fail_closed_when_missing => {
            let empty = EffectiveRolePermissions::default();
            let base: Vec<McpPermission> = principal.permissions.iter().copied().collect();
            principal.permissions =
                attenuate_mcp_permissions_for_role(&base, &empty, &principal.project_id)
                    .into_iter()
                    .collect();
            *notify_enabled = false;
            LiveAccessBinding::FailClosed
        }
        None => LiveAccessBinding::Unconstrained,
    }
}

fn enforce_live_access_binding(
    mut principal: McpPrincipal,
    binding: LiveAccessBinding,
    store: &SqliteStore,
) -> Result<McpPrincipal, McpAuthError> {
    match binding {
        LiveAccessBinding::Unconstrained => {
            if let Some(role_id) = principal.role_id {
                let link_id = principal.link_id;
                return enforce_live_access_binding(
                    principal,
                    LiveAccessBinding::Role { role_id, link_id },
                    store,
                );
            }
            Ok(principal)
        }
        LiveAccessBinding::FailClosed => {
            let empty = EffectiveRolePermissions::default();
            let base: Vec<McpPermission> = principal.permissions.iter().copied().collect();
            principal.permissions =
                attenuate_mcp_permissions_for_role(&base, &empty, &principal.project_id)
                    .into_iter()
                    .collect();
            principal.role_id = None;
            principal.link_id = None;
            Ok(principal)
        }
        LiveAccessBinding::Role { role_id, link_id } => {
            if let Some(lid) = link_id {
                let active = store
                    .is_access_link_active(lid)
                    .map_err(|_| McpAuthError::Revoked)?;
                if !active {
                    return Err(McpAuthError::Revoked);
                }
            }
            let effective = store
                .effective_role_permissions(role_id)
                .map_err(|_| McpAuthError::Revoked)?
                .ok_or(McpAuthError::Revoked)?;
            let base: Vec<McpPermission> = principal.permissions.iter().copied().collect();
            principal.permissions = attenuate_mcp_permissions_for_role(
                &base,
                effective.as_ref(),
                &principal.project_id,
            )
            .into_iter()
            .collect();
            principal.role_id = Some(role_id);
            principal.link_id = link_id;
            Ok(principal)
        }
    }
}

pub struct McpTokenBroker {
    mcp_url: String,
    signing_key: McpSigningKey,
    credentials: GuestCredentialsHandle,
    store: Option<Arc<SqliteStore>>,
    next_subagent_write_seq: AtomicU64,
    registry: Mutex<SessionRegistry>,
}

impl McpTokenBroker {
    #[must_use]
    pub fn new(
        mcp_url: String,
        signing_key: McpSigningKey,
        credentials: GuestCredentialsHandle,
    ) -> Self {
        Self {
            mcp_url,
            signing_key,
            credentials,
            store: None,
            next_subagent_write_seq: AtomicU64::new(1),
            registry: Mutex::new(SessionRegistry::default()),
        }
    }

    #[must_use]
    pub fn with_store(mut self, store: Arc<SqliteStore>) -> Self {
        self.store = Some(store);
        self
    }

    async fn resolve_persisted_subject_policy(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: String,
    ) -> Option<McpAccessPolicy> {
        let store = self.store.as_ref().map(Arc::clone)?;
        let loaded = task::spawn_blocking(move || {
            let binding = store.get_mcp_subject_binding(subject_kind, &subject_id)?;
            let Some(binding) = binding else {
                return Ok::<_, beamshift_store::StoreError>(None);
            };
            let Some(effective) = store.effective_role_permissions(binding.role_id)? else {
                return Ok(None);
            };
            Ok(Some(McpAccessPolicy::bound(
                binding.role_id,
                binding.link_id,
                effective,
            )))
        })
        .await;
        match loaded {
            Ok(Ok(Some(policy))) => Some(policy),
            Ok(Ok(None)) => Some(McpAccessPolicy::fail_closed()),
            Ok(Err(err)) => {
                warn!(
                    subject_kind = subject_kind.as_str(),
                    %err,
                    "failed to load persisted MCP subject binding; failing closed"
                );
                Some(McpAccessPolicy::fail_closed())
            }
            Err(err) => {
                warn!(
                    subject_kind = subject_kind.as_str(),
                    %err,
                    "persisted MCP subject binding task failed; failing closed"
                );
                Some(McpAccessPolicy::fail_closed())
            }
        }
    }

    pub fn update_conversation_access_binding(
        &self,
        conv_id: ConversationId,
        binding: Option<(RoleId, Option<AccessLinkId>)>,
    ) {
        let live_binding = match binding {
            Some((role_id, link_id)) => LiveAccessBinding::Role { role_id, link_id },
            None => LiveAccessBinding::FailClosed,
        };
        lock_unpoison(&self.registry).update_manager_conversation_binding(conv_id, live_binding);
    }

    fn allocate_subagent_write_seq(&self) -> u64 {
        self.next_subagent_write_seq.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn provision_tab(
        &self,
        tab_id: &TabId,
        project_id: &ProjectId,
        scope: McpTabScope,
        author_label: String,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        let jti = Uuid::new_v4().to_string();
        let subject = McpSubject::Tab(tab_id.clone());
        let role = scope.role();
        let scoped_task_id = scope.scoped_task_id();
        let mut principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            author_label,
        );
        if let Some(task_id) = scoped_task_id {
            principal = principal.with_scoped_task(task_id);
        }
        let mut notify_enabled = role != McpRole::ProjectManager;
        let access_binding = apply_access_policy(
            &mut principal,
            &mut notify_enabled,
            policy,
            self.store.is_some(),
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let payload = encode_config_json(&self.mcp_url, notify_enabled, &token)?;
        let provisioned = self
            .credentials
            .provision_host_file(
                GuestService::Mcp,
                CredentialOwner::Tab(tab_id.clone()),
                payload,
            )
            .await
            .map_err(McpAuthError::Credentials)?;
        lock_unpoison(&self.registry).register_tab(
            tab_id,
            SessionRegistration {
                jti,
                subject,
                role,
                access_binding,
                scoped_task_id,
                subagent_depth: 0,
                project_id: project_id.clone(),
                write_seq: provisioned.write_seq,
            },
        );
        Ok(provisioned.path)
    }

    pub async fn provision_manager_conversation(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        self.provision_conversation_session(
            conv_id,
            project_id,
            McpSubject::ManagerConversation(conv_id),
            McpRole::ProjectManager,
            String::from("Project Manager"),
            policy,
        )
        .await
    }

    pub async fn provision_coding_conversation(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        self.provision_conversation_session(
            conv_id,
            project_id,
            McpSubject::CodingConversation(conv_id),
            McpRole::ManualSession,
            String::from("Session"),
            policy,
        )
        .await
    }

    async fn provision_conversation_session(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        subject: McpSubject,
        role: McpRole,
        author_label: String,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        let jti = Uuid::new_v4().to_string();
        let mut principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            author_label,
        );
        let mut notify_enabled = false;
        let access_binding = apply_access_policy(
            &mut principal,
            &mut notify_enabled,
            policy,
            self.store.is_some(),
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let payload = encode_config_json(&self.mcp_url, notify_enabled, &token)?;
        let provisioned = self
            .credentials
            .provision_host_file(
                GuestService::Mcp,
                CredentialOwner::ManagerConversation(conv_id),
                payload,
            )
            .await
            .map_err(McpAuthError::Credentials)?;
        lock_unpoison(&self.registry).register_manager_conversation(
            conv_id,
            SessionRegistration {
                jti,
                subject,
                role,
                access_binding,
                scoped_task_id: None,
                subagent_depth: 0,
                project_id: project_id.clone(),
                write_seq: provisioned.write_seq,
            },
        );
        Ok(provisioned.path)
    }

    pub async fn adopt_conversation(
        &self,
        conv_id: ConversationId,
        expected_project_id: &ProjectId,
        expected_kind: ConversationKind,
    ) -> Result<bool, McpAuthError> {
        let (expected_subject, expected_role) = match expected_kind {
            ConversationKind::Manager => (
                McpSubject::ManagerConversation(conv_id),
                McpRole::ProjectManager,
            ),
            ConversationKind::Coding => (
                McpSubject::CodingConversation(conv_id),
                McpRole::ManualSession,
            ),
            ConversationKind::Subagent | ConversationKind::Scratch => {
                return Err(McpAuthError::InvalidClaims);
            }
        };
        let Some(loaded) = self
            .credentials
            .read_host_file(
                GuestService::Mcp,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await
            .map_err(McpAuthError::Credentials)?
        else {
            return Ok(false);
        };
        let config: McpBridgeConfig = serde_json::from_slice(&loaded.bytes)
            .map_err(|source| McpAuthError::DecodeConfig { source })?;
        let principal = verify_jwt(&self.signing_key, &config.token)?;
        if principal.project_id != *expected_project_id
            || principal.sub != expected_subject
            || principal.role != expected_role
            || principal.scoped_task_id.is_some()
            || principal.subagent_depth != 0
        {
            return Err(McpAuthError::InvalidClaims);
        }
        let access_binding = if let Some(store) = self.store.as_ref().map(Arc::clone) {
            let subject_id = conv_id.as_i64().to_string();
            let persisted = task::spawn_blocking(move || {
                store.get_mcp_subject_binding(McpSubjectKind::Conversation, &subject_id)
            })
            .await;
            match persisted {
                Ok(Ok(Some(binding))) => LiveAccessBinding::Role {
                    role_id: binding.role_id,
                    link_id: binding.link_id,
                },
                Ok(Ok(None)) => LiveAccessBinding::FailClosed,
                Ok(Err(err)) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to load conversation MCP binding during adoption; failing closed"
                    );
                    LiveAccessBinding::FailClosed
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "conversation MCP binding lookup task failed during adoption; failing closed"
                    );
                    LiveAccessBinding::FailClosed
                }
            }
        } else {
            match principal.role_id {
                Some(role_id) => LiveAccessBinding::Role {
                    role_id,
                    link_id: principal.link_id,
                },
                None => LiveAccessBinding::Unconstrained,
            }
        };
        lock_unpoison(&self.registry).register_manager_conversation(
            conv_id,
            SessionRegistration {
                jti: principal.jti,
                subject: principal.sub,
                role: principal.role,
                access_binding,
                scoped_task_id: principal.scoped_task_id,
                subagent_depth: principal.subagent_depth,
                project_id: principal.project_id,
                write_seq: loaded.write_seq,
            },
        );
        Ok(true)
    }

    pub async fn adopt_subagent_config(
        &self,
        parent_conversation_id: ConversationId,
        parent_subagent_id: Option<SubagentId>,
        subagent_id: SubagentId,
        expected_project_id: &ProjectId,
        expected_depth: u32,
        sessions_root: &Path,
    ) -> Result<bool, McpAuthError> {
        let config_location = SubagentConfigLocation {
            anchor_dir: sessions_root.to_path_buf(),
            rel_subdirs: vec![
                OsString::from(format!("conv-{}", parent_conversation_id.as_i64())),
                OsString::from("subagents"),
                OsString::from(format!("subagent-{}", subagent_id.as_i64())),
                OsString::from("mcp"),
            ],
            file_name: OsString::from(format!("subagent-{}.json", subagent_id.as_i64())),
        };
        let location_for_read = config_location.clone();
        let bytes = task::spawn_blocking(move || read_subagent_config_file(&location_for_read))
            .await
            .map_err(|source| McpAuthError::BlockingTask { source })??;
        let Some(bytes) = bytes else {
            return Ok(false);
        };
        let config: McpBridgeConfig = serde_json::from_slice(&bytes)
            .map_err(|source| McpAuthError::DecodeConfig { source })?;
        let principal = verify_jwt(&self.signing_key, &config.token)?;
        if principal.sub != McpSubject::Subagent(subagent_id)
            || principal.project_id != *expected_project_id
            || !principal.role.can_own_subagents()
            || principal.subagent_depth != expected_depth
            || !principal.has_permission(McpPermission::SubagentSubmitResult)
            || principal.has_permission(McpPermission::SchedulesManageOwn)
        {
            return Err(McpAuthError::InvalidClaims);
        }
        let write_seq = self.allocate_subagent_write_seq();
        lock_unpoison(&self.registry).register_adopted_subagent(
            parent_conversation_id,
            parent_subagent_id,
            subagent_id,
            config_location,
            SessionRegistration {
                jti: principal.jti,
                subject: principal.sub,
                role: principal.role,
                access_binding: LiveAccessBinding::FailClosed,
                scoped_task_id: principal.scoped_task_id,
                subagent_depth: principal.subagent_depth,
                project_id: principal.project_id,
                write_seq,
            },
        )?;
        Ok(true)
    }

    pub async fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        let (bound_existing, pending) = {
            let mut reg = lock_unpoison(&self.registry);
            if let Some(jti) = reg.jti_by_tab.get(tab_id).cloned() {
                reg.forget_pending_project_tab(tab_id);
                if let Some(session) = reg.by_jti.get_mut(&jti) {
                    session.vm_id = Some(vm_id.to_owned());
                }
                if let Some(replaced) = reg.jti_by_vm.insert(vm_id.to_owned(), jti.clone())
                    && replaced != jti
                {
                    reg.forget_unreferenced();
                }
                (true, None)
            } else if let Some(jti) = reg.jti_by_vm.get(vm_id).cloned() {
                reg.forget_pending_project_tab(tab_id);
                if let Some(session) = reg.by_jti.get_mut(&jti) {
                    session.active_tab = Some(tab_id.clone());
                }
                if let Some(replaced) = reg.jti_by_tab.insert(tab_id.clone(), jti.clone())
                    && replaced != jti
                {
                    reg.forget_unreferenced();
                }
                (true, None)
            } else {
                (false, reg.pending_project_tabs.remove(tab_id))
            }
        };
        if bound_existing {
            self.credentials
                .bind_vm(GuestService::Mcp, tab_id.clone(), vm_id.to_owned())
                .await;
            return;
        }
        if let Some(pending) = pending {
            let resolved_policy = if self.store.is_some() {
                self.resolve_persisted_subject_policy(
                    McpSubjectKind::Tab,
                    tab_id.as_str().to_owned(),
                )
                .await
                .or(pending.policy)
            } else {
                pending.policy
            };
            if let Err(err) = self
                .attach_vm(
                    tab_id,
                    vm_id,
                    &pending.project_id,
                    McpTabScope::ManualSession,
                    pending.author_label,
                    resolved_policy.as_ref(),
                )
                .await
            {
                warn!(
                    tab = %tab_id,
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to issue MCP credentials for booting project VM after restart"
                );
            }
            return;
        }
        debug!(tab = %tab_id, %vm_id, "no active MCP session found to bind VM");
    }

    pub async fn attach_vm(
        &self,
        tab_id: &TabId,
        vm_id: &str,
        project_id: &ProjectId,
        scope: McpTabScope,
        author_label: String,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<(), McpAuthError> {
        let jti = Uuid::new_v4().to_string();
        let subject = McpSubject::Vm(vm_id.to_owned());
        let role = scope.role();
        let scoped_task_id = scope.scoped_task_id();
        let mut principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            author_label,
        );
        if let Some(task_id) = scoped_task_id {
            principal = principal.with_scoped_task(task_id);
        }
        let mut notify_enabled = role != McpRole::ProjectManager;
        let access_binding = apply_access_policy(
            &mut principal,
            &mut notify_enabled,
            policy,
            self.store.is_some(),
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let payload = encode_config_json(&self.mcp_url, notify_enabled, &token)?;

        let provisioned = self
            .credentials
            .provision_vm_file(GuestService::Mcp, vm_id.to_owned(), payload)
            .await
            .map_err(McpAuthError::Credentials)?;
        debug!(tab = %tab_id, %vm_id, path = %provisioned.path.display(), "attached MCP credentials to VM");
        self.credentials
            .release_tab_host_file(GuestService::Mcp, tab_id.clone())
            .await;
        self.credentials
            .bind_vm(GuestService::Mcp, tab_id.clone(), vm_id.to_owned())
            .await;
        lock_unpoison(&self.registry).register_vm_session(
            tab_id,
            vm_id,
            SessionRegistration {
                jti,
                subject,
                role,
                access_binding,
                scoped_task_id,
                subagent_depth: 0,
                project_id: project_id.clone(),
                write_seq: provisioned.write_seq,
            },
        );
        Ok(())
    }

    pub async fn release_tab(&self, tab_id: &TabId) {
        {
            let mut reg = lock_unpoison(&self.registry);
            reg.forget_pending_project_tab(tab_id);
            if let Some(jti) = reg.jti_by_tab.remove(tab_id) {
                let keep_for_vm = reg
                    .by_jti
                    .get(&jti)
                    .is_some_and(|session| session.vm_id.is_some());
                if !keep_for_vm && reg.by_jti.remove(&jti).is_none() {
                    debug!(tab = %tab_id, "MCP session already removed on tab release");
                }
            }
        }
        self.credentials
            .release_tab_host_file(GuestService::Mcp, tab_id.clone())
            .await;
    }

    pub async fn release_closed_tab(
        &self,
        tab_id: &TabId,
        is_vm_running: impl FnOnce(&str) -> bool + Send + 'static,
    ) {
        let vm_id = {
            let mut reg = lock_unpoison(&self.registry);
            reg.forget_pending_project_tab(tab_id);
            let Some(jti) = reg.jti_by_tab.remove(tab_id) else {
                return;
            };
            let vm_id = reg
                .by_jti
                .get(&jti)
                .and_then(|session| session.vm_id.clone());
            if vm_id.is_none() && reg.by_jti.remove(&jti).is_none() {
                debug!(tab = %tab_id, "MCP session already removed on closed tab");
            }
            vm_id
        };
        self.credentials
            .release_tab_host_file(GuestService::Mcp, tab_id.clone())
            .await;
        if let Some(vm_id) = vm_id {
            let check_id = vm_id.clone();
            let running = match task::spawn_blocking(move || is_vm_running(&check_id)).await {
                Ok(running) => running,
                Err(err) => {
                    warn!(%vm_id, %err, "VM running check failed while closing MCP tab");
                    true
                }
            };
            if !running {
                self.revoke_vm(&vm_id).await;
            }
        }
    }

    pub async fn release_unbound_tab(&self, tab_id: &TabId) {
        let should_remove_file = {
            let mut reg = lock_unpoison(&self.registry);
            reg.forget_pending_project_tab(tab_id);
            let Some(jti) = reg.jti_by_tab.get(tab_id).cloned() else {
                return;
            };
            let is_bound_to_vm = reg
                .by_jti
                .get(&jti)
                .is_some_and(|session| session.vm_id.is_some());
            if is_bound_to_vm {
                false
            } else {
                let removed = reg.jti_by_tab.remove(tab_id).is_some();
                if removed && reg.by_jti.remove(&jti).is_none() {
                    debug!(tab = %tab_id, "MCP unbound session already removed");
                }
                removed
            }
        };
        if should_remove_file {
            self.credentials
                .release_tab_host_file(GuestService::Mcp, tab_id.clone())
                .await;
        }
    }

    pub async fn revoke_vm(&self, vm_id: &str) {
        lock_unpoison(&self.registry).revoke_vm(vm_id);
        self.credentials
            .revoke_owner(GuestService::Mcp, CredentialOwner::Vm(vm_id.to_owned()))
            .await;
    }

    pub async fn revoke_conversation(&self, conv_id: ConversationId) {
        let subagent_config_paths =
            lock_unpoison(&self.registry).revoke_manager_conversation(conv_id);
        remove_subagent_config_files(subagent_config_paths).await;
        self.credentials
            .revoke_owner(
                GuestService::Mcp,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await;
    }

    pub async fn reconcile_live_tabs(
        &self,
        live_tabs: &[TabMeta],
        kept_tabs: impl Fn() -> HashSet<TabId> + Send + 'static,
    ) {
        let kept = kept_tabs();
        let bound_tabs = lock_unpoison(&self.registry).bound_tabs();
        let stale_tabs: HashSet<TabId> = bound_tabs
            .into_iter()
            .filter(|tab_id| !kept.contains(tab_id))
            .collect();
        let live_vm_ids: HashSet<&str> = live_tabs
            .iter()
            .filter_map(|tab| tab.vm_id.as_deref())
            .collect();
        lock_unpoison(&self.registry).forget_tabs(&stale_tabs, &live_vm_ids);

        for tab in live_tabs {
            let TabOwner::Project(project_id) = &tab.owner else {
                continue;
            };
            let author_label = tab.entrypoint.clone().unwrap_or_else(|| tab.label.clone());
            let persisted_policy = self
                .resolve_persisted_subject_policy(McpSubjectKind::Tab, tab.id.as_str().to_owned())
                .await;
            if let Some(vm_id) = tab.vm_id.as_deref() {
                if let Err(err) = self
                    .attach_vm(
                        &tab.id,
                        vm_id,
                        project_id,
                        McpTabScope::ManualSession,
                        author_label,
                        persisted_policy.as_ref(),
                    )
                    .await
                {
                    warn!(
                        tab = %tab.id,
                        %vm_id,
                        error = &err as &dyn Error,
                        "failed to reissue MCP credentials for surviving project VM"
                    );
                }
            } else if tab.kind == TabKind::Vm && !matches!(tab.state, TabState::Exited { .. }) {
                lock_unpoison(&self.registry).remember_pending_project_tab(
                    &tab.id,
                    project_id,
                    author_label,
                    persisted_policy,
                );
            } else {
                lock_unpoison(&self.registry).forget_pending_project_tab(&tab.id);
            }
        }

        lock_unpoison(&self.registry).forget_unreferenced();
        let live_vm_ids_owned: HashSet<String> =
            live_vm_ids.into_iter().map(str::to_owned).collect();
        self.credentials
            .reconcile_tabs(GuestService::Mcp, kept_tabs, live_vm_ids_owned)
            .await;
    }

    pub async fn sweep_stale_manager_files(&self) {
        self.credentials
            .sweep_stale(GuestService::Mcp, SweepScope::ManagerOnly)
            .await;
    }

    pub fn has_vm_session(&self, vm_id: &str) -> bool {
        lock_unpoison(&self.registry).jti_by_vm.contains_key(vm_id)
    }

    pub fn vm_id_for_tab(&self, tab_id: &TabId) -> Option<String> {
        let reg = lock_unpoison(&self.registry);
        if let Some(jti) = reg.jti_by_tab.get(tab_id)
            && let Some(vm_id) = reg
                .by_jti
                .get(jti)
                .and_then(|session| session.vm_id.clone())
        {
            return Some(vm_id);
        }
        reg.by_jti.values().find_map(|session| {
            let matches_tab = session.active_tab.as_ref() == Some(tab_id)
                || matches!(&session.subject, McpSubject::Tab(subject_tab) if subject_tab == tab_id);
            matches_tab.then(|| session.vm_id.clone()).flatten()
        })
    }

    pub fn has_subagent_session(&self, subagent_id: SubagentId) -> bool {
        lock_unpoison(&self.registry)
            .jti_by_subagent
            .contains_key(&subagent_id)
    }

    fn authenticate_registered(
        &self,
        bearer_token: &str,
    ) -> Result<(McpPrincipal, LiveAccessBinding), McpAuthError> {
        let principal = verify_jwt(&self.signing_key, bearer_token)?;
        let binding = {
            let reg = lock_unpoison(&self.registry);
            reg.by_jti
                .get(&principal.jti)
                .filter(|session| {
                    session.project_id == principal.project_id
                        && session.subject == principal.sub
                        && session.role == principal.role
                        && session.scoped_task_id == principal.scoped_task_id
                        && session.subagent_depth == principal.subagent_depth
                })
                .map(|session| session.access_binding)
        };
        let Some(binding) = binding else {
            return Err(McpAuthError::Revoked);
        };
        Ok((principal, binding))
    }

    pub fn authenticate(&self, bearer_token: &str) -> Result<McpPrincipal, McpAuthError> {
        let (principal, binding) = self.authenticate_registered(bearer_token)?;
        if let Some(store) = self.store.as_deref() {
            return enforce_live_access_binding(principal, binding, store);
        }
        if binding == LiveAccessBinding::FailClosed {
            let mut attenuated = principal;
            let empty = EffectiveRolePermissions::default();
            let base: Vec<McpPermission> = attenuated.permissions.iter().copied().collect();
            attenuated.permissions =
                attenuate_mcp_permissions_for_role(&base, &empty, &attenuated.project_id)
                    .into_iter()
                    .collect();
            attenuated.role_id = None;
            attenuated.link_id = None;
            return Ok(attenuated);
        }
        Ok(principal)
    }

    pub async fn authenticate_live(
        self: &Arc<Self>,
        bearer_token: &str,
    ) -> Result<McpPrincipal, McpAuthError> {
        let broker = Arc::clone(self);
        let token = bearer_token.to_owned();
        task::spawn_blocking(move || broker.authenticate(&token))
            .await
            .map_err(|source| McpAuthError::BlockingTask { source })?
    }

    pub async fn provision_subagent_in_confined_dir(
        &self,
        request: &SubagentTokenRequest,
        confined_dir: ConfinedDir,
        anchor_dir: PathBuf,
        rel_subdirs: Vec<OsString>,
    ) -> Result<PathBuf, McpAuthError> {
        self.provision_subagent_with_writer(
            request.clone(),
            anchor_dir,
            rel_subdirs,
            move |file_name, payload| {
                write_subagent_config_in_confined_dir(&confined_dir, file_name, payload)
            },
        )
        .await
    }

    async fn provision_subagent_with_writer(
        &self,
        request: SubagentTokenRequest,
        anchor_dir: PathBuf,
        rel_subdirs: Vec<OsString>,
        write_config: impl FnOnce(&str, &[u8]) -> Result<PathBuf, McpAuthError> + Send + 'static,
    ) -> Result<PathBuf, McpAuthError> {
        lock_unpoison(&self.registry)
            .ensure_subagent_parent_active(&request.parent, request.parent_conversation_id)?;
        let jti = Uuid::new_v4().to_string();
        let principal = request
            .parent
            .attenuate_for_subagent(
                jti.clone(),
                request.subagent_id,
                &request.author_label,
                &request.attenuation,
            )
            .map_err(McpAuthError::Attenuation)?;
        let token = mint_jwt(&self.signing_key, &principal)?;
        let payload = encode_config_json(&self.mcp_url, false, &token)?;
        let file_name = format!("subagent-{}.json", request.subagent_id.as_i64());
        let config_location = SubagentConfigLocation {
            anchor_dir,
            rel_subdirs,
            file_name: OsString::from(&file_name),
        };
        let config_path = task::spawn_blocking(move || write_config(&file_name, &payload))
            .await
            .map_err(|source| McpAuthError::BlockingTask { source })??;

        let write_seq = self.allocate_subagent_write_seq();
        let registration = lock_unpoison(&self.registry).register_subagent_if_parent_active(
            &request.parent,
            request.parent_conversation_id,
            request.subagent_id,
            config_location.clone(),
            SessionRegistration {
                jti,
                subject: principal.sub,
                role: principal.role,
                access_binding: LiveAccessBinding::FailClosed,
                scoped_task_id: principal.scoped_task_id,
                subagent_depth: principal.subagent_depth,
                project_id: principal.project_id,
                write_seq,
            },
        );
        match registration {
            Ok(Some(old_location)) => {
                remove_subagent_config_files(vec![old_location]).await;
                Ok(config_path)
            }
            Ok(None) => Ok(config_path),
            Err(err) => {
                remove_subagent_config_files(vec![config_location]).await;
                Err(err)
            }
        }
    }
}

impl SubagentMcpBroker for McpTokenBroker {
    type Error = McpAuthError;

    fn provision_subagent_in_dir(
        &self,
        request: &SubagentTokenRequest,
        dir: &Path,
    ) -> impl Future<Output = Result<PathBuf, Self::Error>> + Send {
        let request = request.clone();
        let dir = dir.to_path_buf();
        let anchor_dir = dir.clone();
        async move {
            self.provision_subagent_with_writer(
                request,
                anchor_dir,
                Vec::new(),
                move |file_name, payload| {
                    let confined_dir = ConfinedDir::ensure_private(&dir).map_err(|source| {
                        McpAuthError::SubagentConfigDir {
                            path: dir.clone(),
                            source,
                        }
                    })?;
                    write_subagent_config_in_confined_dir(&confined_dir, file_name, payload)
                },
            )
            .await
        }
    }

    async fn revoke_subagent(&self, subagent_id: SubagentId) {
        let config_locations = lock_unpoison(&self.registry).revoke_subagent(subagent_id);
        remove_subagent_config_files(config_locations).await;
    }
}

fn write_subagent_config_in_confined_dir(
    confined_dir: &ConfinedDir,
    file_name: &str,
    payload: &[u8],
) -> Result<PathBuf, McpAuthError> {
    let target_path = confined_dir.as_path().join(file_name);
    match confined_dir.verify_regular_file_nofollow(OsStr::new(file_name)) {
        Ok(()) | Err(ConfinedPathError::NotFound) => {}
        Err(source) => {
            return Err(McpAuthError::SubagentConfigTarget {
                path: target_path,
                source,
            });
        }
    }
    let temp_name = format!(".{file_name}.{}.tmp", Uuid::new_v4());
    let written = confined_dir
        .write_new_private_file(OsStr::new(&temp_name), &mut &payload[..])
        .map_err(|source| McpAuthError::WriteSubagentConfig {
            path: target_path.clone(),
            source,
        })?;
    debug!(
        path = %target_path.display(),
        bytes = written,
        "staged subagent MCP config file"
    );
    if let Err(source) = confined_dir.move_regular_file_replacing(
        OsStr::new(&temp_name),
        confined_dir,
        OsStr::new(file_name),
    ) {
        if let Err(cleanup_err) = confined_dir.remove_file_nofollow(OsStr::new(&temp_name)) {
            warn!(
                path = %confined_dir.as_path().join(&temp_name).display(),
                error = %cleanup_err,
                "failed to clean up staged subagent MCP config file"
            );
        }
        return Err(McpAuthError::ReplaceSubagentConfig {
            path: target_path,
            source,
        });
    }
    Ok(target_path)
}

async fn remove_subagent_config_files(locations: Vec<SubagentConfigLocation>) {
    if locations.is_empty() {
        return;
    }
    if let Err(err) = task::spawn_blocking(move || {
        for location in locations {
            let display_path = location.display_path();
            match open_confined_location(&location.anchor_dir, &location.rel_subdirs) {
                Ok(confined_dir) => {
                    if let Err(remove_err) = confined_dir.remove_file_nofollow(&location.file_name)
                    {
                        warn!(
                            path = %display_path.display(),
                            error = %remove_err,
                            "failed to remove revoked subagent MCP config file"
                        );
                    }
                }
                Err(ConfinedPathError::NotFound) => {}
                Err(open_err) => {
                    warn!(
                        path = %display_path.display(),
                        error = %open_err,
                        "failed to open confined directory for revoked subagent MCP config file"
                    );
                }
            }
        }
    })
    .await
    {
        warn!(%err, "subagent MCP config cleanup task ended abnormally");
    }
}

fn open_confined_location(
    anchor_dir: &Path,
    rel_subdirs: &[OsString],
) -> Result<ConfinedDir, ConfinedPathError> {
    let mut current = ConfinedDir::open_nofollow(anchor_dir)?;
    for segment in rel_subdirs {
        current = current.open_subdir_nofollow(segment)?;
    }
    Ok(current)
}

fn read_subagent_config_file(
    location: &SubagentConfigLocation,
) -> Result<Option<Vec<u8>>, McpAuthError> {
    let confined_dir = match open_confined_location(&location.anchor_dir, &location.rel_subdirs) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(None),
        Err(source) => {
            return Err(McpAuthError::SubagentConfigDir {
                path: location.display_path(),
                source,
            });
        }
    };
    let Some(file) = confined_dir
        .open_regular_file_nofollow(&location.file_name)
        .map_err(|source| McpAuthError::ReadSubagentConfig {
            path: location.display_path(),
            source,
        })?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    let read_bytes = file
        .take(MAX_MCP_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|source| McpAuthError::ReadSubagentConfig {
            path: location.display_path(),
            source,
        })?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len > MAX_MCP_CONFIG_BYTES) {
        return Err(McpAuthError::ConfigTooLarge {
            path: location.display_path(),
            limit_bytes: MAX_MCP_CONFIG_BYTES,
        });
    }
    debug!(
        path = %location.display_path().display(),
        bytes = read_bytes,
        "loaded persisted subagent MCP config"
    );
    Ok(Some(bytes))
}

fn mint_jwt(
    signing_key: &McpSigningKey,
    principal: &McpPrincipal,
) -> Result<SignedMcpToken, McpAuthError> {
    let header = Header::new(Algorithm::HS256);
    let claims = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: principal.jti.clone(),
        sub: principal.sub.to_string(),
        project_id: principal.project_id.as_str().to_owned(),
        role: principal.role.as_str().to_owned(),
        role_id: principal.role_id.map(RoleId::as_i64),
        link_id: principal.link_id.map(AccessLinkId::as_i64),
        author_label: principal.author_label.clone(),
        perms: principal
            .permissions
            .iter()
            .map(|permission| permission.as_str().to_owned())
            .collect(),
        tracks: principal
            .allowed_tracks
            .iter()
            .map(|track| track.as_str().to_owned())
            .collect(),
        target_statuses: principal
            .allowed_target_statuses
            .iter()
            .map(|status| status.as_str().to_owned())
            .collect(),
        subtask_target_statuses: Some(
            principal
                .allowed_subtask_target_statuses
                .iter()
                .map(|status| status.as_str().to_owned())
                .collect(),
        ),
        task_id: principal.scoped_task_id.map(TaskId::as_i64),
        subagent_depth: principal.subagent_depth,
        iat: OffsetDateTime::now_utc().unix_timestamp(),
    };
    let encoding_key = EncodingKey::from_secret(&signing_key.0);
    let encoded = encode(&header, &claims, &encoding_key)
        .map_err(|source| McpAuthError::EncodeToken { source })?;
    Ok(SignedMcpToken(encoded))
}

fn verify_jwt(signing_key: &McpSigningKey, token: &str) -> Result<McpPrincipal, McpAuthError> {
    let header = decode_header(token).map_err(|err| map_jwt_header_error(&err))?;
    if header.typ.as_deref() != Some(JWT_TYP_JWT) {
        return Err(McpAuthError::InvalidHeader);
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = false;
    validation.set_issuer(&[JWT_ISSUER]);
    validation.set_required_spec_claims(&["iss", "sub"]);
    let decoding_key = DecodingKey::from_secret(&signing_key.0);
    let claims = decode::<JwtClaims>(token, &decoding_key, &validation)
        .map_err(|err| map_jwt_decode_error(&err))?
        .claims;
    if claims.jti.trim().is_empty() || claims.project_id.trim().is_empty() {
        return Err(McpAuthError::InvalidClaims);
    }

    let sub = claims
        .sub
        .parse::<McpSubject>()
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let role = claims
        .role
        .parse::<McpRole>()
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let (role_id, link_id) = parse_jwt_access_ids(&claims)?;
    let mut permissions: BTreeSet<McpPermission> = claims
        .perms
        .iter()
        .map(|raw| raw.parse::<McpPermission>())
        .collect::<Result<_, _>>()
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let allowed_tracks: BTreeSet<TaskTrack> = claims
        .tracks
        .iter()
        .map(|raw| raw.parse::<TaskTrack>())
        .collect::<Result<_, _>>()
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let allowed_target_statuses: BTreeSet<TaskStatus> = claims
        .target_statuses
        .iter()
        .map(|raw| raw.parse::<TaskStatus>())
        .collect::<Result<_, _>>()
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let allowed_subtask_target_statuses: BTreeSet<TaskStatus> = match claims.subtask_target_statuses
    {
        Some(raw_statuses) => raw_statuses
            .iter()
            .map(|raw| raw.parse::<TaskStatus>())
            .collect::<Result<_, _>>()
            .map_err(|_| McpAuthError::InvalidClaims)?,
        None if matches!(sub, McpSubject::Subagent(_)) => {
            return Err(McpAuthError::InvalidClaims);
        }
        None => role.default_allowed_subtask_target_statuses(),
    };

    validate_and_clamp_jwt_claims(
        &sub,
        role,
        claims.subagent_depth,
        &mut permissions,
        &allowed_tracks,
        &allowed_target_statuses,
        &allowed_subtask_target_statuses,
    )?;

    Ok(McpPrincipal {
        jti: claims.jti,
        sub,
        project_id: ProjectId::new(claims.project_id),
        role,
        role_id,
        link_id,
        author_label: claims.author_label,
        scoped_task_id: claims.task_id.map(TaskId::new),
        subagent_depth: claims.subagent_depth,
        permissions,
        allowed_tracks,
        allowed_target_statuses,
        allowed_subtask_target_statuses,
    })
}

const RETIRED_MANUAL_SESSION_PERMISSIONS: [McpPermission; 4] = [
    McpPermission::BoardTasksCreate,
    McpPermission::BoardTasksEditFields,
    McpPermission::BoardTasksSetTrack,
    McpPermission::BoardMilestonesWrite,
];

fn validate_and_clamp_jwt_claims(
    sub: &McpSubject,
    role: McpRole,
    subagent_depth: u32,
    permissions: &mut BTreeSet<McpPermission>,
    allowed_tracks: &BTreeSet<TaskTrack>,
    allowed_target_statuses: &BTreeSet<TaskStatus>,
    allowed_subtask_target_statuses: &BTreeSet<TaskStatus>,
) -> Result<(), McpAuthError> {
    if permissions.contains(&McpPermission::SubagentSubmitResult)
        && !matches!(sub, McpSubject::Subagent(_))
    {
        return Err(McpAuthError::InvalidClaims);
    }

    if permissions.contains(&McpPermission::SubagentsManage) && !role.can_spawn_subagents_for(sub) {
        return Err(McpAuthError::InvalidClaims);
    }

    if matches!(sub, McpSubject::Subagent(_)) {
        if subagent_depth == 0 || subagent_depth > MAX_SUBAGENT_DEPTH {
            return Err(McpAuthError::InvalidClaims);
        }
        if subagent_depth >= MAX_SUBAGENT_DEPTH
            && permissions.contains(&McpPermission::SubagentsManage)
        {
            return Err(McpAuthError::InvalidClaims);
        }
        if role == McpRole::ManualSession {
            permissions
                .retain(|permission| !RETIRED_MANUAL_SESSION_PERMISSIONS.contains(permission));
        }
        if !subagent_claims_within_role_bounds(
            role,
            permissions,
            allowed_tracks,
            allowed_target_statuses,
            allowed_subtask_target_statuses,
        ) {
            return Err(McpAuthError::InvalidClaims);
        }
    } else {
        if subagent_depth != 0 {
            return Err(McpAuthError::InvalidClaims);
        }
        let role_defaults = role.default_permissions_for(sub);
        permissions.retain(|permission| role_defaults.contains(permission));
    }
    Ok(())
}

fn parse_jwt_access_ids(
    claims: &JwtClaims,
) -> Result<(Option<RoleId>, Option<AccessLinkId>), McpAuthError> {
    let role_id = claims
        .role_id
        .map(|raw| RoleId::new(raw).map_err(|_| McpAuthError::InvalidClaims))
        .transpose()?;
    let link_id = claims
        .link_id
        .map(|raw| AccessLinkId::new(raw).map_err(|_| McpAuthError::InvalidClaims))
        .transpose()?;
    Ok((role_id, link_id))
}

fn subagent_claims_within_role_bounds(
    role: McpRole,
    permissions: &BTreeSet<McpPermission>,
    allowed_tracks: &BTreeSet<TaskTrack>,
    allowed_target_statuses: &BTreeSet<TaskStatus>,
    allowed_subtask_target_statuses: &BTreeSet<TaskStatus>,
) -> bool {
    if !role.can_own_subagents() {
        return false;
    }
    if permissions.contains(&McpPermission::SchedulesManageOwn) {
        return false;
    }
    let role_permissions = role.default_permissions();
    let permissions_valid = permissions.iter().all(|perm| {
        *perm == McpPermission::SubagentSubmitResult
            || *perm == McpPermission::SubagentsManage
            || role_permissions.contains(perm)
    });
    let role_tracks = role.default_allowed_tracks();
    let tracks_valid = allowed_tracks
        .iter()
        .all(|track| role_tracks.contains(track));
    let role_targets = role.default_allowed_target_statuses();
    let targets_valid = allowed_target_statuses
        .iter()
        .all(|status| role_targets.contains(status));
    let role_subtask_targets = role.default_allowed_subtask_target_statuses();
    let subtask_targets_valid = allowed_subtask_target_statuses
        .iter()
        .all(|status| role_subtask_targets.contains(status));
    permissions_valid && tracks_valid && targets_valid && subtask_targets_valid
}

fn map_jwt_header_error(err: &jsonwebtoken::errors::Error) -> McpAuthError {
    match err.kind() {
        JwtErrorKind::InvalidAlgorithm
        | JwtErrorKind::InvalidAlgorithmName
        | JwtErrorKind::MissingAlgorithm
        | JwtErrorKind::Json(_) => McpAuthError::InvalidHeader,
        _ => McpAuthError::InvalidTokenFormat,
    }
}

fn map_jwt_decode_error(err: &jsonwebtoken::errors::Error) -> McpAuthError {
    match err.kind() {
        JwtErrorKind::InvalidSignature => McpAuthError::InvalidSignature,
        JwtErrorKind::InvalidAlgorithm
        | JwtErrorKind::InvalidAlgorithmName
        | JwtErrorKind::MissingAlgorithm => McpAuthError::InvalidHeader,
        JwtErrorKind::InvalidIssuer
        | JwtErrorKind::InvalidSubject
        | JwtErrorKind::InvalidAudience
        | JwtErrorKind::MissingRequiredClaim(_)
        | JwtErrorKind::InvalidClaimFormat(_)
        | JwtErrorKind::ExpiredSignature
        | JwtErrorKind::ImmatureSignature
        | JwtErrorKind::Json(_) => McpAuthError::InvalidClaims,
        _ => McpAuthError::InvalidTokenFormat,
    }
}

fn encode_lower_hex(bytes: &[u8; SIGNING_KEY_LEN]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(SIGNING_KEY_LEN * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn decode_signing_key_hex(raw: &[u8]) -> Option<[u8; SIGNING_KEY_LEN]> {
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    let (pairs, remainder) = trimmed.as_chunks::<2>();
    if !remainder.is_empty() || pairs.len() != SIGNING_KEY_LEN {
        return None;
    }
    let mut out = [0_u8; SIGNING_KEY_LEN];
    for (slot, &[hi_raw, lo_raw]) in out.iter_mut().zip(pairs) {
        let hi = decode_lower_hex_nibble(hi_raw)?;
        let lo = decode_lower_hex_nibble(lo_raw)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

const fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn derive_events_url(mcp_url: &str) -> String {
    let trimmed = mcp_url.trim_end_matches('/');
    let root = trimmed.strip_suffix(MCP_API_PATH).unwrap_or(trimmed);
    format!("{root}{MCP_BOARD_EVENTS_API_PATH}")
}

fn encode_config_json(
    url: &str,
    notify_enabled: bool,
    token: &SignedMcpToken,
) -> Result<Vec<u8>, McpAuthError> {
    serde_json::to_vec(&McpBridgeConfig {
        url: url.to_owned(),
        token: token.as_str().to_owned(),
        events_url: Some(derive_events_url(url)),
        notify_enabled: Some(notify_enabled),
    })
    .map_err(|source| McpAuthError::EncodeConfig { source })
}

#[cfg(test)]
mod tests;
