// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::hint::black_box;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_actor::lock_unpoison;
use beamshift_core::board::{TaskStatus, TaskTrack};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner, TabState};
use beamshift_guest_wire::{MCP_CONFIG_FILE_NAME, McpBridgeConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::private_files::{
    PreviousAccess, create_private_dir, read_private_file, write_private_file_atomic,
};

const SIGNING_KEY_FILE_NAME: &str = "mcp-signing-key";
const HOST_FILE_PREFIX: &str = "tab-";
const MANAGER_HOST_FILE_PREFIX: &str = "manager-";
const HOST_FILE_SUFFIX: &str = ".json";
const JWT_ISSUER: &str = "beamshift";
const JWT_ALG_HS256: &str = "HS256";
const JWT_TYP_JWT: &str = "JWT";
const SHA256_BLOCK_SIZE: usize = 64;
const SIGNING_KEY_LEN: usize = 32;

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
    CreateRuntimeDir { path: PathBuf, source: io::Error },
    ReadSigningKey { path: PathBuf, source: io::Error },
    WriteSigningKey { path: PathBuf, source: io::Error },
    InvalidSigningKey { path: PathBuf },
    RandomKey { source: getrandom::Error },
    EncodeToken { source: serde_json::Error },
    WriteHostFile { path: PathBuf, source: io::Error },
    VmRuntimeDirMissing { vm_id: String },
    InvalidTokenFormat,
    InvalidSignature,
    InvalidHeader,
    InvalidClaims,
    Revoked,
}

impl fmt::Display for McpAuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRuntimeDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create MCP runtime directory {}",
                    path.display()
                )
            }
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
            Self::WriteHostFile { path, .. } => {
                write!(
                    formatter,
                    "failed to write MCP credential file {}",
                    path.display()
                )
            }
            Self::VmRuntimeDirMissing { vm_id } => {
                write!(formatter, "VM runtime directory unavailable for {vm_id}")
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
            Self::CreateRuntimeDir { source, .. }
            | Self::ReadSigningKey { source, .. }
            | Self::WriteSigningKey { source, .. }
            | Self::WriteHostFile { source, .. } => Some(source),
            Self::RandomKey { source } => Some(source),
            Self::EncodeToken { source } => Some(source),
            Self::InvalidSigningKey { .. }
            | Self::VmRuntimeDirMissing { .. }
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

#[derive(Serialize, Deserialize)]
struct JwtHeader {
    alg: String,
    typ: String,
}

#[derive(Serialize, Deserialize)]
struct JwtClaims {
    iss: String,
    jti: String,
    sub: String,
    project_id: String,
    role: String,
    author_label: String,
    perms: Vec<String>,
    tracks: Vec<String>,
    target_statuses: Vec<String>,
    #[serde(default)]
    subtask_target_statuses: Option<Vec<String>>,
    iat: i64,
}

struct ActiveSession {
    project_id: ProjectId,
    subject: McpSubject,
    role: McpRole,
    active_tab: Option<TabId>,
    vm_id: Option<String>,
    host_file: Option<PathBuf>,
}

struct PendingProjectTab {
    project_id: ProjectId,
    author_label: String,
}

#[derive(Default)]
struct SessionRegistry {
    by_jti: HashMap<String, ActiveSession>,
    jti_by_tab: HashMap<TabId, String>,
    jti_by_vm: HashMap<String, String>,
    jti_by_manager: HashMap<ConversationId, String>,
    pending_project_tabs: HashMap<TabId, PendingProjectTab>,
}

impl SessionRegistry {
    fn register_tab(
        &mut self,
        tab_id: &TabId,
        jti: String,
        subject: McpSubject,
        role: McpRole,
        project_id: ProjectId,
        host_file: Option<PathBuf>,
    ) -> Option<PathBuf> {
        self.forget_pending_project_tab(tab_id);
        let mut stale_file = None;
        if let Some(replaced_jti) = self.jti_by_tab.insert(tab_id.clone(), jti.clone())
            && replaced_jti != jti
            && let Some(old_session) = self.by_jti.remove(&replaced_jti)
        {
            stale_file = old_session.host_file;
            self.jti_by_vm
                .retain(|_, bound_jti| bound_jti != &replaced_jti);
        }
        let session = ActiveSession {
            project_id,
            subject,
            role,
            active_tab: Some(tab_id.clone()),
            vm_id: None,
            host_file,
        };
        if let Some(previous) = self.by_jti.insert(jti, session) {
            warn!(tab = %tab_id, "replaced an existing MCP session binding");
            if stale_file.is_none() {
                stale_file = previous.host_file;
            }
        }
        stale_file
    }

    fn register_vm_session(
        &mut self,
        tab_id: &TabId,
        vm_id: &str,
        jti: String,
        subject: McpSubject,
        role: McpRole,
        project_id: ProjectId,
    ) -> Vec<PathBuf> {
        self.forget_pending_project_tab(tab_id);
        let mut stale_files = Vec::new();
        if let Some(prev_vm_jti) = self.jti_by_vm.insert(vm_id.to_owned(), jti.clone())
            && prev_vm_jti != jti
            && let Some(old) = self.by_jti.remove(&prev_vm_jti)
        {
            if let Some(path) = old.host_file {
                stale_files.push(path);
            }
            self.jti_by_tab
                .retain(|_, bound_jti| bound_jti != &prev_vm_jti);
        }
        if let Some(prev_tab_jti) = self.jti_by_tab.insert(tab_id.clone(), jti.clone())
            && prev_tab_jti != jti
            && let Some(old) = self.by_jti.remove(&prev_tab_jti)
        {
            if let Some(path) = old.host_file {
                stale_files.push(path);
            }
            self.jti_by_vm
                .retain(|_, bound_jti| bound_jti != &prev_tab_jti);
        }
        let session = ActiveSession {
            project_id,
            subject,
            role,
            active_tab: Some(tab_id.clone()),
            vm_id: Some(vm_id.to_owned()),
            host_file: None,
        };
        if let Some(previous) = self.by_jti.insert(jti, session)
            && let Some(path) = previous.host_file
        {
            stale_files.push(path);
        }
        stale_files
    }

    fn revoke_vm(&mut self, vm_id: &str) -> Option<PathBuf> {
        let jti = self.jti_by_vm.remove(vm_id)?;
        self.jti_by_tab.retain(|_, bound_jti| bound_jti != &jti);
        self.by_jti
            .remove(&jti)
            .and_then(|mut session| session.host_file.take())
    }

    fn register_manager_conversation(
        &mut self,
        conv_id: ConversationId,
        jti: String,
        subject: McpSubject,
        role: McpRole,
        project_id: ProjectId,
        host_file: PathBuf,
    ) -> Option<PathBuf> {
        let mut stale_file = None;
        if let Some(replaced_jti) = self.jti_by_manager.insert(conv_id, jti.clone())
            && replaced_jti != jti
            && let Some(old_session) = self.by_jti.remove(&replaced_jti)
        {
            stale_file = old_session.host_file;
        }
        let session = ActiveSession {
            project_id,
            subject,
            role,
            active_tab: None,
            vm_id: None,
            host_file: Some(host_file),
        };
        if let Some(previous) = self.by_jti.insert(jti, session) {
            warn!(
                conversation_id = conv_id.as_i64(),
                "replaced an existing MCP manager session binding"
            );
            if stale_file.is_none() {
                stale_file = previous.host_file;
            }
        }
        stale_file
    }

    fn revoke_manager_conversation(&mut self, conv_id: ConversationId) -> Option<PathBuf> {
        let jti = self.jti_by_manager.remove(&conv_id)?;
        self.by_jti
            .remove(&jti)
            .and_then(|mut session| session.host_file.take())
    }

    fn remember_pending_project_tab(
        &mut self,
        tab_id: &TabId,
        project_id: &ProjectId,
        author_label: String,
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
        for session in self.by_jti.values_mut() {
            if session
                .active_tab
                .as_ref()
                .is_some_and(|tab_id| stale_tabs.contains(tab_id))
            {
                session.host_file = None;
            }
        }
        let by_jti = &self.by_jti;
        self.jti_by_vm.retain(|_, jti| by_jti.contains_key(jti));
    }

    fn forget_unreferenced(&mut self) {
        let referenced: HashSet<&String> = self
            .jti_by_tab
            .values()
            .chain(self.jti_by_vm.values())
            .chain(self.jti_by_manager.values())
            .collect();
        self.by_jti.retain(|jti, _| referenced.contains(jti));
    }
}

pub struct McpTokenBroker {
    mcp_url: String,
    runtime_dir: PathBuf,
    signing_key: McpSigningKey,
    registry: Mutex<SessionRegistry>,
}

impl McpTokenBroker {
    pub fn new(
        mcp_url: String,
        runtime_dir: PathBuf,
        signing_key: McpSigningKey,
    ) -> Result<Self, McpAuthError> {
        let previous_access =
            create_private_dir(&runtime_dir).map_err(|source| McpAuthError::CreateRuntimeDir {
                path: runtime_dir.clone(),
                source,
            })?;
        warn_if_access_was_shared(&runtime_dir, &previous_access);
        Ok(Self {
            mcp_url,
            runtime_dir,
            signing_key,
            registry: Mutex::new(SessionRegistry::default()),
        })
    }

    pub fn provision_tab(
        &self,
        tab_id: &TabId,
        project_id: &ProjectId,
        role: McpRole,
        author_label: String,
    ) -> Result<PathBuf, McpAuthError> {
        let jti = Uuid::new_v4().to_string();
        let subject = McpSubject::Tab(tab_id.clone());
        let principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            author_label,
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let file_path = self.host_file_path(tab_id);
        let payload = encode_config_json(&self.mcp_url, &token)?;

        let stale_file = {
            let mut reg = lock_unpoison(&self.registry);
            write_private_file_atomic(&file_path, payload.as_bytes()).map_err(|source| {
                McpAuthError::WriteHostFile {
                    path: file_path.clone(),
                    source,
                }
            })?;
            reg.register_tab(
                tab_id,
                jti,
                subject,
                role,
                project_id.clone(),
                Some(file_path.clone()),
            )
        };
        if let Some(old_path) = stale_file
            && old_path != file_path
        {
            remove_host_file(&old_path);
        }

        Ok(file_path)
    }

    pub fn provision_manager_conversation(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
    ) -> Result<PathBuf, McpAuthError> {
        let jti = Uuid::new_v4().to_string();
        let subject = McpSubject::ManagerConversation(conv_id);
        let role = McpRole::ProjectManager;
        let principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            String::from("Project Manager"),
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let file_path = self.manager_host_file_path(conv_id);
        let payload = encode_config_json(&self.mcp_url, &token)?;

        let stale_file = {
            let mut reg = lock_unpoison(&self.registry);
            write_private_file_atomic(&file_path, payload.as_bytes()).map_err(|source| {
                McpAuthError::WriteHostFile {
                    path: file_path.clone(),
                    source,
                }
            })?;
            reg.register_manager_conversation(
                conv_id,
                jti,
                subject,
                role,
                project_id.clone(),
                file_path.clone(),
            )
        };
        if let Some(old_path) = stale_file
            && old_path != file_path
        {
            remove_host_file(&old_path);
        }

        Ok(file_path)
    }

    pub fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        let pending = {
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
                return;
            }
            if let Some(jti) = reg.jti_by_vm.get(vm_id).cloned() {
                reg.forget_pending_project_tab(tab_id);
                if let Some(session) = reg.by_jti.get_mut(&jti) {
                    session.active_tab = Some(tab_id.clone());
                }
                if let Some(replaced) = reg.jti_by_tab.insert(tab_id.clone(), jti.clone())
                    && replaced != jti
                {
                    reg.forget_unreferenced();
                }
                return;
            }
            reg.pending_project_tabs.remove(tab_id)
        };
        if let Some(pending) = pending {
            if let Err(err) = self.attach_vm(
                tab_id,
                vm_id,
                &pending.project_id,
                McpRole::ManualSession,
                pending.author_label,
            ) {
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

    pub fn attach_vm(
        &self,
        tab_id: &TabId,
        vm_id: &str,
        project_id: &ProjectId,
        role: McpRole,
        author_label: String,
    ) -> Result<(), McpAuthError> {
        let Some(vm_dir) = beamshift_isolated_vm::vm_data_dir(vm_id) else {
            return Err(McpAuthError::VmRuntimeDirMissing {
                vm_id: vm_id.to_owned(),
            });
        };
        let config_path = vm_dir.join(MCP_CONFIG_FILE_NAME);
        let jti = Uuid::new_v4().to_string();
        let subject = McpSubject::Vm(vm_id.to_owned());
        let principal = McpPrincipal::for_role(
            jti.clone(),
            subject.clone(),
            project_id.clone(),
            role,
            author_label,
        );
        let token = mint_jwt(&self.signing_key, &principal)?;
        let payload = encode_config_json(&self.mcp_url, &token)?;

        let stale = {
            let mut reg = lock_unpoison(&self.registry);
            write_private_file_atomic(&config_path, payload.as_bytes()).map_err(|source| {
                McpAuthError::WriteHostFile {
                    path: config_path,
                    source,
                }
            })?;
            reg.register_vm_session(tab_id, vm_id, jti, subject, role, project_id.clone())
        };
        for path in stale {
            remove_host_file(&path);
        }
        Ok(())
    }

    pub fn release_tab(&self, tab_id: &TabId) {
        let file_to_remove = {
            let mut reg = lock_unpoison(&self.registry);
            reg.forget_pending_project_tab(tab_id);
            let Some(jti) = reg.jti_by_tab.remove(tab_id) else {
                return;
            };
            let keep_for_vm = reg
                .by_jti
                .get(&jti)
                .is_some_and(|session| session.vm_id.is_some());
            if keep_for_vm {
                reg.by_jti
                    .get_mut(&jti)
                    .and_then(|session| session.host_file.take())
            } else {
                reg.by_jti
                    .remove(&jti)
                    .and_then(|mut session| session.host_file.take())
            }
        };
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
        }
    }

    pub fn release_closed_tab(&self, tab_id: &TabId, is_vm_running: impl FnOnce(&str) -> bool) {
        let (file_to_remove, vm_id) = {
            let mut reg = lock_unpoison(&self.registry);
            reg.forget_pending_project_tab(tab_id);
            let Some(jti) = reg.jti_by_tab.remove(tab_id) else {
                return;
            };
            let vm_id = reg
                .by_jti
                .get(&jti)
                .and_then(|session| session.vm_id.clone());
            let file = if vm_id.is_some() {
                reg.by_jti
                    .get_mut(&jti)
                    .and_then(|session| session.host_file.take())
            } else {
                reg.by_jti
                    .remove(&jti)
                    .and_then(|mut session| session.host_file.take())
            };
            (file, vm_id)
        };
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
        }
        if let Some(vm_id) = vm_id
            && !is_vm_running(&vm_id)
        {
            self.revoke_vm(&vm_id);
        }
    }

    pub fn release_unbound_tab(&self, tab_id: &TabId) {
        let file_to_remove = {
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
                return;
            }
            let removed_tab = reg.jti_by_tab.remove(tab_id);
            if removed_tab.is_none() {
                return;
            }
            reg.by_jti
                .remove(&jti)
                .and_then(|mut session| session.host_file.take())
        };
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
        }
    }

    pub fn revoke_vm(&self, vm_id: &str) {
        let file_to_remove = lock_unpoison(&self.registry).revoke_vm(vm_id);
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
        }
        if let Some(vm_dir) = beamshift_isolated_vm::vm_data_dir(vm_id) {
            remove_host_file(&vm_dir.join(MCP_CONFIG_FILE_NAME));
        }
    }

    pub fn revoke_manager_conversation(&self, conv_id: ConversationId) {
        let file_to_remove = lock_unpoison(&self.registry).revoke_manager_conversation(conv_id);
        let expected_path = self.manager_host_file_path(conv_id);
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
            if path != expected_path {
                remove_host_file(&expected_path);
            }
        } else {
            remove_host_file(&expected_path);
        }
    }

    pub fn reconcile_live_tabs(&self, live_tabs: &[TabMeta], keeps_tab: impl Fn(&TabId) -> bool) {
        let bound_tabs = lock_unpoison(&self.registry).bound_tabs();
        let stale_tabs: HashSet<TabId> = bound_tabs
            .into_iter()
            .filter(|tab_id| !keeps_tab(tab_id))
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
            if let Some(vm_id) = tab.vm_id.as_deref() {
                if let Err(err) = self.attach_vm(
                    &tab.id,
                    vm_id,
                    project_id,
                    McpRole::ManualSession,
                    author_label,
                ) {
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
                );
            } else {
                lock_unpoison(&self.registry).forget_pending_project_tab(&tab.id);
            }
        }

        lock_unpoison(&self.registry).forget_unreferenced();
        self.remove_host_files_of_other_tabs(keeps_tab);
        self.sweep_stale_manager_files();
    }

    pub fn sweep_stale_manager_files(&self) {
        let entries = match fs::read_dir(&self.runtime_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(err) => {
                warn!(
                    path = %self.runtime_dir.display(),
                    %err,
                    "failed to list MCP runtime directory for manager credential cleanup"
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    warn!(%err, "failed to read an MCP manager credential file entry");
                    continue;
                }
            };
            let file_name = entry.file_name();
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            if !name_str.starts_with(MANAGER_HOST_FILE_PREFIX)
                || !name_str.ends_with(HOST_FILE_SUFFIX)
            {
                continue;
            }
            let conv_id = host_file_manager_conversation_id(&file_name);
            let reg = lock_unpoison(&self.registry);
            let is_active = conv_id.is_some_and(|id| reg.jti_by_manager.contains_key(&id));
            if !is_active {
                remove_host_file(&entry.path());
            }
        }
    }

    pub fn has_vm_session(&self, vm_id: &str) -> bool {
        lock_unpoison(&self.registry).jti_by_vm.contains_key(vm_id)
    }

    pub fn active_tab_for_vm(&self, vm_id: &str) -> Option<TabId> {
        let reg = lock_unpoison(&self.registry);
        let jti = reg.jti_by_vm.get(vm_id)?;
        reg.by_jti
            .get(jti)
            .and_then(|session| session.active_tab.clone())
    }

    pub fn authenticate(&self, bearer_token: &str) -> Result<McpPrincipal, McpAuthError> {
        let principal = verify_jwt(&self.signing_key, bearer_token)?;
        let active = {
            let reg = lock_unpoison(&self.registry);
            reg.by_jti.get(&principal.jti).is_some_and(|session| {
                session.project_id == principal.project_id
                    && session.subject == principal.sub
                    && session.role == principal.role
            })
        };
        if !active {
            return Err(McpAuthError::Revoked);
        }
        Ok(principal)
    }

    fn host_file_path(&self, tab_id: &TabId) -> PathBuf {
        self.runtime_dir.join(format!(
            "{HOST_FILE_PREFIX}{}{HOST_FILE_SUFFIX}",
            tab_id.as_str()
        ))
    }

    fn manager_host_file_path(&self, conv_id: ConversationId) -> PathBuf {
        self.runtime_dir.join(format!(
            "{MANAGER_HOST_FILE_PREFIX}{}{HOST_FILE_SUFFIX}",
            conv_id.as_i64()
        ))
    }

    fn remove_host_files_of_other_tabs(&self, keeps_tab: impl Fn(&TabId) -> bool) {
        let entries = match fs::read_dir(&self.runtime_dir) {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    path = %self.runtime_dir.display(),
                    %err,
                    "failed to list MCP credential files"
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    warn!(%err, "failed to read an MCP credential file entry");
                    continue;
                }
            };
            let Some(tab_id) = host_file_tab_id(&entry.file_name()) else {
                continue;
            };
            if keeps_tab(&tab_id) {
                continue;
            }
            remove_host_file(&entry.path());
        }
    }
}

fn mint_jwt(
    signing_key: &McpSigningKey,
    principal: &McpPrincipal,
) -> Result<SignedMcpToken, McpAuthError> {
    let header = JwtHeader {
        alg: String::from(JWT_ALG_HS256),
        typ: String::from(JWT_TYP_JWT),
    };
    let claims = JwtClaims {
        iss: String::from(JWT_ISSUER),
        jti: principal.jti.clone(),
        sub: principal.sub.to_string(),
        project_id: principal.project_id.as_str().to_owned(),
        role: principal.role.as_str().to_owned(),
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
        iat: OffsetDateTime::now_utc().unix_timestamp(),
    };
    let header_json =
        serde_json::to_vec(&header).map_err(|source| McpAuthError::EncodeToken { source })?;
    let claims_json =
        serde_json::to_vec(&claims).map_err(|source| McpAuthError::EncodeToken { source })?;
    let header_b64 = URL_SAFE_NO_PAD.encode(header_json);
    let claims_b64 = URL_SAFE_NO_PAD.encode(claims_json);
    let signing_input = format!("{header_b64}.{claims_b64}");
    let mac = hmac_sha256(&signing_key.0, signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac);
    Ok(SignedMcpToken(format!("{signing_input}.{sig_b64}")))
}

fn verify_jwt(signing_key: &McpSigningKey, token: &str) -> Result<McpPrincipal, McpAuthError> {
    let mut parts = token.split('.');
    let Some(header_b64) = parts.next().filter(|part| !part.is_empty()) else {
        return Err(McpAuthError::InvalidTokenFormat);
    };
    let Some(claims_b64) = parts.next().filter(|part| !part.is_empty()) else {
        return Err(McpAuthError::InvalidTokenFormat);
    };
    let Some(sig_b64) = parts.next().filter(|part| !part.is_empty()) else {
        return Err(McpAuthError::InvalidTokenFormat);
    };
    if parts.next().is_some() {
        return Err(McpAuthError::InvalidTokenFormat);
    }

    let provided_sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| McpAuthError::InvalidTokenFormat)?;
    let provided_sig: [u8; SIGNING_KEY_LEN] = provided_sig_bytes
        .try_into()
        .map_err(|_| McpAuthError::InvalidSignature)?;

    let signing_input = format!("{header_b64}.{claims_b64}");
    let expected_sig = hmac_sha256(&signing_key.0, signing_input.as_bytes());
    if !constant_time_eq_32(&expected_sig, &provided_sig) {
        return Err(McpAuthError::InvalidSignature);
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| McpAuthError::InvalidHeader)?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| McpAuthError::InvalidHeader)?;
    if header.alg != JWT_ALG_HS256 || header.typ != JWT_TYP_JWT {
        return Err(McpAuthError::InvalidHeader);
    }

    let claims_bytes = URL_SAFE_NO_PAD
        .decode(claims_b64)
        .map_err(|_| McpAuthError::InvalidClaims)?;
    let claims: JwtClaims =
        serde_json::from_slice(&claims_bytes).map_err(|_| McpAuthError::InvalidClaims)?;
    if claims.iss != JWT_ISSUER
        || claims.jti.trim().is_empty()
        || claims.project_id.trim().is_empty()
    {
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
    let permissions: BTreeSet<McpPermission> = claims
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
        None => role
            .default_allowed_subtask_target_statuses()
            .iter()
            .copied()
            .collect(),
    };

    Ok(McpPrincipal {
        jti: claims.jti,
        sub,
        project_id: ProjectId::new(claims.project_id),
        role,
        author_label: claims.author_label,
        permissions,
        allowed_tracks,
        allowed_target_statuses,
        allowed_subtask_target_statuses,
    })
}

fn hmac_sha256(key: &[u8; SIGNING_KEY_LEN], message: &[u8]) -> [u8; SIGNING_KEY_LEN] {
    let mut ipad = [0x36_u8; SHA256_BLOCK_SIZE];
    let mut opad = [0x5c_u8; SHA256_BLOCK_SIZE];
    for (idx, &byte) in key.iter().enumerate() {
        ipad[idx] ^= byte;
        opad[idx] ^= byte;
    }
    let inner = Sha256::new()
        .chain_update(ipad)
        .chain_update(message)
        .finalize();
    let outer = Sha256::new()
        .chain_update(opad)
        .chain_update(inner)
        .finalize();
    outer.into()
}

fn constant_time_eq_32(left: &[u8; SIGNING_KEY_LEN], right: &[u8; SIGNING_KEY_LEN]) -> bool {
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= black_box(a ^ b);
    }
    black_box(diff) == 0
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

fn encode_config_json(url: &str, token: &SignedMcpToken) -> Result<String, McpAuthError> {
    serde_json::to_string(&McpBridgeConfig {
        url: url.to_owned(),
        token: token.as_str().to_owned(),
    })
    .map_err(|source| McpAuthError::EncodeToken { source })
}

fn host_file_tab_id(file_name: &OsStr) -> Option<TabId> {
    file_name
        .to_str()?
        .strip_prefix(HOST_FILE_PREFIX)?
        .strip_suffix(HOST_FILE_SUFFIX)
        .filter(|tab_id| !tab_id.is_empty())
        .map(TabId::new)
}

fn host_file_manager_conversation_id(file_name: &OsStr) -> Option<ConversationId> {
    file_name
        .to_str()?
        .strip_prefix(MANAGER_HOST_FILE_PREFIX)?
        .strip_suffix(HOST_FILE_SUFFIX)?
        .parse::<i64>()
        .ok()
        .map(ConversationId::new)
}

fn remove_host_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove MCP credential file");
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use beamshift_core::board::TaskStatus;
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
    use beamshift_core::project::ProjectId;

    use super::{McpSigningKey, mint_jwt, verify_jwt};

    #[test]
    fn jwt_round_trip_preserves_subtask_target_statuses() -> Result<(), Box<dyn Error>> {
        let key = McpSigningKey([7_u8; 32]);
        let pm = McpPrincipal::for_role(
            String::from("jti-pm"),
            McpSubject::ManagerConversation(ConversationId::new(1)),
            ProjectId::new("proj-1"),
            McpRole::ProjectManager,
            String::from("Project Manager"),
        );
        let token = mint_jwt(&key, &pm)?;
        let decoded = verify_jwt(&key, token.as_str())?;
        assert!(!decoded.allows_target_status(TaskStatus::Done));
        assert!(decoded.allows_subtask_target_status(TaskStatus::Done));

        let manual = McpPrincipal::for_role(
            String::from("jti-manual"),
            McpSubject::ManagerConversation(ConversationId::new(2)),
            ProjectId::new("proj-1"),
            McpRole::ManualSession,
            String::from("Manual"),
        );
        let manual_token = mint_jwt(&key, &manual)?;
        let decoded_manual = verify_jwt(&key, manual_token.as_str())?;
        assert!(!decoded_manual.allows_target_status(TaskStatus::Done));
        assert!(!decoded_manual.allows_subtask_target_status(TaskStatus::Done));
        Ok(())
    }
}
