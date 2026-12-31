// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    CLIPBOARD_STAGE_ID_HEADER, CLIPBOARD_STAGE_MODE_HEADER, ClipboardOp, ClipboardReplyStatus,
    ClipboardStageMode, UnknownClipboardStageMode,
};
use beamshift_core::access::Permission;
use beamshift_core::terminal::{TabId, TabMeta, TabOwner};
use beamshift_guest_wire::ClipboardBridgeConfig;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, LengthLimitError, Limited};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::guest_credentials::{
    CredentialOwner, GuestCredentialsHandle, GuestService, tokens_equal,
};
use crate::routes::ServerContext;

const STREAM_PIPE_CAPACITY: usize = 32;
const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_STAGED_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const HEADER_CLIPBOARD_STATUS: &str = "x-beamshift-clipboard-status";
const HEADER_CLIPBOARD_ERROR: &str = "x-beamshift-clipboard-error";

#[derive(Debug, Deserialize)]
pub struct PasteQuery {
    #[serde(rename = "type")]
    pub mime_type: Option<String>,
}

struct TokenBinding {
    active_tab: TabId,
    vm_id: Option<String>,
    write_seq: u64,
}

#[derive(Default)]
struct TokenRegistry {
    by_token: HashMap<String, TokenBinding>,
    token_by_tab: HashMap<TabId, String>,
    token_by_vm: HashMap<String, String>,
}

impl TokenRegistry {
    fn has_newer_write(&self, token: Option<&String>, write_seq: u64) -> bool {
        token
            .and_then(|key| self.by_token.get(key))
            .is_some_and(|binding| write_seq < binding.write_seq)
    }

    fn bind_host_file(&mut self, tab_id: &TabId, token: String, write_seq: u64) {
        if self.has_newer_write(self.token_by_tab.get(tab_id), write_seq) {
            debug!(
                tab = %tab_id,
                write_seq,
                "skipping stale clipboard token registration"
            );
            return;
        }
        if let Some(replaced) = self.token_by_tab.insert(tab_id.clone(), token.clone())
            && replaced != token
            && self.by_token.remove(&replaced).is_some()
        {
            debug!(tab = %tab_id, "replaced the clipboard token of a tab");
        }
        let binding = TokenBinding {
            active_tab: tab_id.clone(),
            vm_id: None,
            write_seq,
        };
        if self.by_token.insert(token, binding).is_some() {
            warn!(tab = %tab_id, "replaced an existing clipboard token binding");
        }
    }

    fn bind_reloaded_vm_token(
        &mut self,
        tab_id: &TabId,
        vm_id: &str,
        token: String,
        write_seq: u64,
    ) -> bool {
        if self.has_newer_write(self.token_by_tab.get(tab_id), write_seq)
            || self.has_newer_write(self.token_by_vm.get(vm_id), write_seq)
        {
            debug!(
                tab = %tab_id,
                %vm_id,
                write_seq,
                "skipping stale reloaded clipboard VM token"
            );
            return false;
        }
        if self
            .token_by_tab
            .insert(tab_id.clone(), token.clone())
            .is_some()
        {
            debug!(tab = %tab_id, %vm_id, "replaced tab clipboard token on reload");
        }
        if self
            .token_by_vm
            .insert(vm_id.to_owned(), token.clone())
            .is_some()
        {
            debug!(tab = %tab_id, %vm_id, "replaced VM clipboard token on reload");
        }
        if self
            .by_token
            .insert(
                token,
                TokenBinding {
                    active_tab: tab_id.clone(),
                    vm_id: Some(vm_id.to_owned()),
                    write_seq,
                },
            )
            .is_some()
        {
            debug!(tab = %tab_id, %vm_id, "replaced clipboard token binding on reload");
        }
        self.forget_unreferenced_tokens();
        true
    }

    fn bound_tabs(&self) -> HashSet<TabId> {
        self.token_by_tab
            .keys()
            .chain(self.by_token.values().map(|binding| &binding.active_tab))
            .cloned()
            .collect()
    }

    fn forget_tabs(&mut self, stale_tabs: &HashSet<TabId>, live_vm_ids: &HashSet<&str>) {
        self.token_by_tab
            .retain(|tab_id, _| !stale_tabs.contains(tab_id));
        self.by_token.retain(|_, binding| {
            !stale_tabs.contains(&binding.active_tab)
                || binding
                    .vm_id
                    .as_deref()
                    .is_some_and(|vm_id| live_vm_ids.contains(vm_id))
        });
        let by_token = &self.by_token;
        self.token_by_vm
            .retain(|_, token| by_token.contains_key(token));
    }

    fn forget_unreferenced_tokens(&mut self) {
        let referenced: HashSet<&String> = self
            .token_by_tab
            .values()
            .chain(self.token_by_vm.values())
            .collect();
        self.by_token.retain(|token, _| referenced.contains(token));
    }

    fn live_staged_key(&self, tab_id: &TabId) -> Option<StagedKey> {
        let token = self.token_by_tab.get(tab_id)?;
        let vm_id = self
            .by_token
            .get(token)
            .and_then(|binding| binding.vm_id.as_deref());
        Some(match vm_id {
            Some(vm_id) => StagedKey::Vm(vm_id.to_owned()),
            None => StagedKey::Tab(tab_id.clone()),
        })
    }

    fn vm_id_for_tab(&self, tab_id: &TabId) -> Option<String> {
        if let Some(token) = self.token_by_tab.get(tab_id) {
            return self
                .by_token
                .get(token)
                .and_then(|binding| binding.vm_id.clone());
        }
        self.by_token
            .values()
            .find(|binding| &binding.active_tab == tab_id)
            .and_then(|binding| binding.vm_id.clone())
    }
}

struct StreamHead {
    content_type: String,
    chunks: mpsc::Receiver<Result<Bytes, io::Error>>,
}

enum ClipboardFailure {
    Empty,
    Message(String),
    AllRespondentsDeclined,
}

impl IntoResponse for ClipboardFailure {
    fn into_response(self) -> Response {
        match self {
            Self::Empty => StatusCode::NO_CONTENT.into_response(),
            Self::Message(msg) => text_error(StatusCode::BAD_GATEWAY, &msg),
            Self::AllRespondentsDeclined => text_error(
                StatusCode::BAD_GATEWAY,
                "No active browser window could access the clipboard",
            ),
        }
    }
}

#[derive(Default)]
struct DeclineTracker {
    expected_respondents: Option<usize>,
    declines: usize,
}

impl DeclineTracker {
    fn expect_respondents(&mut self, respondents: usize) {
        self.expected_respondents = Some(respondents);
    }

    fn record_decline(&mut self) {
        self.declines = self.declines.saturating_add(1);
    }

    fn all_declined(&self) -> bool {
        self.expected_respondents
            .is_some_and(|respondents| self.declines >= respondents)
    }
}

struct PendingEntry {
    tab_id: TabId,
    kind: PendingRendezvous,
}

enum PendingRendezvous {
    BrowserToVm {
        head_tx: oneshot::Sender<Result<StreamHead, ClipboardFailure>>,
        declines: DeclineTracker,
    },
    VmToBrowser {
        head: Option<StreamHead>,
        done_tx: oneshot::Sender<Result<(), ClipboardFailure>>,
        declines: DeclineTracker,
    },
    ClearOnly {
        done_tx: oneshot::Sender<Result<(), ClipboardFailure>>,
        declines: DeclineTracker,
    },
}

impl PendingRendezvous {
    fn open_declines(&mut self) -> Option<&mut DeclineTracker> {
        match self {
            Self::BrowserToVm { declines, .. }
            | Self::VmToBrowser {
                head: Some(_),
                declines,
                ..
            }
            | Self::ClearOnly { declines, .. } => Some(declines),
            Self::VmToBrowser { head: None, .. } => None,
        }
    }

    fn fail(self, failure: ClipboardFailure) -> bool {
        match self {
            Self::BrowserToVm { head_tx, .. } => head_tx.send(Err(failure)).is_ok(),
            Self::VmToBrowser { done_tx, .. } | Self::ClearOnly { done_tx, .. } => {
                done_tx.send(Err(failure)).is_ok()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum StagedKey {
    Tab(TabId),
    Vm(String),
}

struct StagedClipboard {
    stage_id: String,
    entries: Vec<(String, Bytes)>,
}

pub enum StageEntryOutcome {
    Staged,
    TabGone,
    StageMismatch,
}

pub enum StagedReadOutcome {
    NoStagedClipboard,
    Empty,
    Hit { content_type: String, body: Bytes },
}

impl StagedClipboard {
    fn types(&self) -> Vec<String> {
        self.entries.iter().map(|(mime, _)| mime.clone()).collect()
    }

    fn find_index(&self, wanted_mime: Option<&str>) -> Option<usize> {
        if let Some(target) = wanted_mime {
            let target_base = base_mime(target);
            if let Some(idx) = self
                .entries
                .iter()
                .position(|(mime, _)| mime.eq_ignore_ascii_case(target))
            {
                return Some(idx);
            }
            return self
                .entries
                .iter()
                .position(|(mime, _)| base_mime(mime).eq_ignore_ascii_case(target_base));
        }
        (!self.entries.is_empty()).then_some(0)
    }
}

pub struct ClipboardBroker {
    base_url: String,
    credentials: GuestCredentialsHandle,
    tokens: Mutex<TokenRegistry>,
    pending: Mutex<HashMap<String, PendingEntry>>,
    staged: Mutex<HashMap<StagedKey, StagedClipboard>>,
}

impl ClipboardBroker {
    #[must_use]
    pub fn new(base_url: String, credentials: GuestCredentialsHandle) -> Self {
        Self {
            base_url,
            credentials,
            tokens: Mutex::new(TokenRegistry::default()),
            pending: Mutex::new(HashMap::new()),
            staged: Mutex::new(HashMap::new()),
        }
    }

    pub fn clear_pending(&self) {
        lock_unpoison(&self.pending).clear();
    }

    pub fn has_live_tab(&self, tab_id: &TabId) -> bool {
        lock_unpoison(&self.tokens)
            .token_by_tab
            .contains_key(tab_id)
    }

    pub fn stage_entry(
        &self,
        tab_id: &TabId,
        stage_id: String,
        mime: String,
        body: Bytes,
        mode: ClipboardStageMode,
    ) -> StageEntryOutcome {
        let reg = lock_unpoison(&self.tokens);
        let Some(key) = reg.live_staged_key(tab_id) else {
            return StageEntryOutcome::TabGone;
        };
        let mut map = lock_unpoison(&self.staged);
        match mode {
            ClipboardStageMode::Replace => {
                let previous = map.insert(
                    key,
                    StagedClipboard {
                        stage_id,
                        entries: vec![(mime, body)],
                    },
                );
                if previous.is_some() {
                    debug!(tab = %tab_id, "replaced staged clipboard");
                }
                StageEntryOutcome::Staged
            }
            ClipboardStageMode::Append => {
                let Some(staged) = map.get_mut(&key) else {
                    return StageEntryOutcome::StageMismatch;
                };
                if staged.stage_id != stage_id {
                    return StageEntryOutcome::StageMismatch;
                }
                if let Some(existing) = staged
                    .entries
                    .iter_mut()
                    .find(|(existing_mime, _)| existing_mime.eq_ignore_ascii_case(&mime))
                {
                    *existing = (mime, body);
                } else {
                    staged.entries.push((mime, body));
                }
                StageEntryOutcome::Staged
            }
        }
    }

    pub fn clear_staged(&self, tab_id: &TabId, expected_stage_id: Option<&str>) {
        let reg = lock_unpoison(&self.tokens);
        let vm_id = reg.vm_id_for_tab(tab_id);
        let mut map = lock_unpoison(&self.staged);
        remove_staged_key(
            &mut map,
            &StagedKey::Tab(tab_id.clone()),
            expected_stage_id,
            tab_id,
        );
        if let Some(vm_id) = vm_id {
            remove_staged_key(&mut map, &StagedKey::Vm(vm_id), expected_stage_id, tab_id);
        }
    }

    pub fn staged_types(&self, tab_id: &TabId) -> Option<Vec<String>> {
        let reg = lock_unpoison(&self.tokens);
        let key = reg.live_staged_key(tab_id)?;
        let map = lock_unpoison(&self.staged);
        let types = map.get(&key)?.types();
        (!types.is_empty()).then_some(types)
    }

    pub fn read_staged_entry(
        &self,
        tab_id: &TabId,
        wanted_mime: Option<&str>,
    ) -> StagedReadOutcome {
        let reg = lock_unpoison(&self.tokens);
        let Some(key) = reg.live_staged_key(tab_id) else {
            return StagedReadOutcome::NoStagedClipboard;
        };
        let map = lock_unpoison(&self.staged);
        let Some(staged) = map.get(&key) else {
            return StagedReadOutcome::NoStagedClipboard;
        };
        let Some(matched_index) = staged.find_index(wanted_mime) else {
            return StagedReadOutcome::Empty;
        };
        let (content_type, body) = &staged.entries[matched_index];
        StagedReadOutcome::Hit {
            content_type: content_type.clone(),
            body: body.clone(),
        }
    }

    pub async fn reconcile_live_tabs(
        &self,
        adopted_tabs: &[TabMeta],
        kept_tabs: impl Fn() -> HashSet<TabId> + Send + 'static,
    ) {
        let kept = kept_tabs();
        let bound_tabs = lock_unpoison(&self.tokens).bound_tabs();
        let stale_tabs: HashSet<TabId> = bound_tabs
            .into_iter()
            .filter(|tab_id| !kept.contains(tab_id))
            .collect();
        let live_vm_ids: HashSet<&str> = adopted_tabs
            .iter()
            .filter_map(|tab| tab.vm_id.as_deref())
            .collect();
        {
            let mut reg = lock_unpoison(&self.tokens);
            reg.forget_tabs(&stale_tabs, &live_vm_ids);
            lock_unpoison(&self.staged).retain(|key, _| match key {
                StagedKey::Tab(tab_id) => kept.contains(tab_id),
                StagedKey::Vm(vm_id) => live_vm_ids.contains(vm_id.as_str()),
            });
        }
        for tab in adopted_tabs {
            self.adopt_host_file(&tab.id).await;
            if let Some(vm_id) = tab.vm_id.as_deref() {
                self.bind_vm(&tab.id, vm_id).await;
            }
        }
        {
            let mut reg = lock_unpoison(&self.tokens);
            reg.forget_unreferenced_tokens();
            lock_unpoison(&self.staged).retain(|key, _| match key {
                StagedKey::Tab(tab_id) => reg.token_by_tab.contains_key(tab_id),
                StagedKey::Vm(vm_id) => reg.token_by_vm.contains_key(vm_id),
            });
        }
        let live_vm_ids_owned: HashSet<String> =
            live_vm_ids.into_iter().map(str::to_owned).collect();
        self.credentials
            .reconcile_tabs(GuestService::Clipboard, kept_tabs, live_vm_ids_owned)
            .await;
    }

    async fn adopt_host_file(&self, tab_id: &TabId) {
        if lock_unpoison(&self.tokens)
            .token_by_tab
            .contains_key(tab_id)
        {
            return;
        }
        let loaded = match self
            .credentials
            .read_host_file(
                GuestService::Clipboard,
                CredentialOwner::Tab(tab_id.clone()),
            )
            .await
        {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return,
            Err(err) => {
                warn!(tab = %tab_id, error = &err as &dyn Error, "failed to adopt clipboard credential file");
                return;
            }
        };
        let token = match decode_clipboard_token(&loaded.bytes) {
            Ok(Some(token)) => token,
            Ok(None) => return,
            Err(err) => {
                warn!(tab = %tab_id, error = &err as &dyn Error, "failed to decode clipboard credential file");
                return;
            }
        };
        lock_unpoison(&self.tokens).bind_host_file(tab_id, token, loaded.write_seq);
    }

    pub fn token_for_tab(&self, tab_id: &TabId) -> Option<String> {
        let reg = lock_unpoison(&self.tokens);
        reg.token_by_tab.get(tab_id).cloned()
    }

    pub fn token_for_vm(&self, vm_id: &str) -> Option<String> {
        let reg = lock_unpoison(&self.tokens);
        reg.token_by_vm.get(vm_id).cloned()
    }

    pub fn is_valid_token(&self, token: &str) -> bool {
        let reg = lock_unpoison(&self.tokens);
        reg.by_token
            .keys()
            .any(|stored| tokens_equal(stored, token))
    }

    fn resolve_token(&self, token: &str) -> Option<TabId> {
        let reg = lock_unpoison(&self.tokens);
        reg.by_token.iter().find_map(|(stored, binding)| {
            tokens_equal(stored, token).then(|| binding.active_tab.clone())
        })
    }

    fn insert_pending(&self, request_id: String, tab_id: TabId, entry: PendingRendezvous) {
        if lock_unpoison(&self.pending)
            .insert(
                request_id,
                PendingEntry {
                    tab_id,
                    kind: entry,
                },
            )
            .is_some()
        {
            warn!("replaced existing pending clipboard request");
        }
    }

    fn pending_tab_id(&self, request_id: &str) -> Option<TabId> {
        lock_unpoison(&self.pending)
            .get(request_id)
            .map(|entry| entry.tab_id.clone())
    }

    fn remove_pending(&self, request_id: &str) -> Option<PendingRendezvous> {
        lock_unpoison(&self.pending)
            .remove(request_id)
            .map(|entry| entry.kind)
    }

    fn claim_browser_read(
        &self,
        request_id: &str,
    ) -> Option<oneshot::Sender<Result<StreamHead, ClipboardFailure>>> {
        let mut map = lock_unpoison(&self.pending);
        if !matches!(
            map.get(request_id).map(|entry| &entry.kind),
            Some(PendingRendezvous::BrowserToVm { .. })
        ) {
            return None;
        }
        match map.remove(request_id).map(|entry| entry.kind) {
            Some(PendingRendezvous::BrowserToVm { head_tx, .. }) => Some(head_tx),
            _ => None,
        }
    }

    fn record_expected_respondents(&self, request_id: &str, respondents: usize) {
        if !self.update_open_declines(request_id, |declines| {
            declines.expect_respondents(respondents);
        }) {
            debug!("clipboard rendezvous was answered before its respondents were counted");
        }
    }

    fn record_decline(&self, request_id: &str) -> bool {
        self.update_open_declines(request_id, DeclineTracker::record_decline)
    }

    fn update_open_declines(
        &self,
        request_id: &str,
        update: impl FnOnce(&mut DeclineTracker),
    ) -> bool {
        let mut map = lock_unpoison(&self.pending);
        let Some(declines) = map
            .get_mut(request_id)
            .and_then(|entry| entry.kind.open_declines())
        else {
            return false;
        };
        update(declines);
        if declines.all_declined()
            && let Some(pending) = map.remove(request_id)
            && !pending.kind.fail(ClipboardFailure::AllRespondentsDeclined)
        {
            debug!("clipboard requester left before every browser declined");
        }
        true
    }

    fn take_vm_stream_head(&self, request_id: &str) -> Option<StreamHead> {
        let mut map = lock_unpoison(&self.pending);
        match map.get_mut(request_id).map(|entry| &mut entry.kind) {
            Some(PendingRendezvous::VmToBrowser { head, .. }) => head.take(),
            _ => None,
        }
    }

    fn finish_pending_ack(&self, request_id: &str, outcome: Result<(), ClipboardFailure>) -> bool {
        let mut map = lock_unpoison(&self.pending);
        if !matches!(
            map.get(request_id).map(|entry| &entry.kind),
            Some(PendingRendezvous::VmToBrowser { .. } | PendingRendezvous::ClearOnly { .. })
        ) {
            return false;
        }
        match map.remove(request_id).map(|entry| entry.kind) {
            Some(
                PendingRendezvous::VmToBrowser { done_tx, .. }
                | PendingRendezvous::ClearOnly { done_tx, .. },
            ) => done_tx.send(outcome).is_ok(),
            _ => false,
        }
    }
    pub async fn provision_tab(&self, tab_id: &TabId) -> Option<PathBuf> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let Ok(payload) = serde_json::to_vec(&ClipboardBridgeConfig {
            url: self.base_url.clone(),
            token: token.clone(),
        }) else {
            warn!(tab = %tab_id, "failed to encode clipboard credential file");
            return None;
        };

        let provisioned = match self
            .credentials
            .provision_host_file(
                GuestService::Clipboard,
                CredentialOwner::Tab(tab_id.clone()),
                payload,
            )
            .await
        {
            Ok(provisioned) => provisioned,
            Err(err) => {
                warn!(tab = %tab_id, error = &err as &dyn Error, "failed to write clipboard credential file");
                return None;
            }
        };
        lock_unpoison(&self.tokens).bind_host_file(tab_id, token, provisioned.write_seq);
        Some(provisioned.path)
    }

    pub async fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        self.credentials
            .bind_vm(GuestService::Clipboard, tab_id.clone(), vm_id.to_owned())
            .await;

        let already_bound = {
            let mut reg = lock_unpoison(&self.tokens);
            if let Some(token) = reg.token_by_tab.get(tab_id).cloned() {
                if let Some(binding) = reg.by_token.get_mut(&token) {
                    binding.vm_id = Some(vm_id.to_owned());
                }
                if reg.token_by_vm.insert(vm_id.to_owned(), token).is_some() {
                    debug!(tab = %tab_id, %vm_id, "replaced VM clipboard token mapping");
                }
                migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
                true
            } else if let Some(token) = reg.token_by_vm.get(vm_id).cloned() {
                if let Some(binding) = reg.by_token.get_mut(&token) {
                    binding.active_tab = tab_id.clone();
                }
                if reg.token_by_tab.insert(tab_id.clone(), token).is_some() {
                    debug!(tab = %tab_id, %vm_id, "replaced tab clipboard token mapping");
                }
                migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
                true
            } else {
                false
            }
        };
        if already_bound {
            return;
        }

        let loaded = match self
            .credentials
            .read_vm_file(GuestService::Clipboard, vm_id.to_owned())
            .await
        {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return,
            Err(err) => {
                warn!(
                    tab = %tab_id,
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to read clipboard credential file from VM runtime directory"
                );
                return;
            }
        };
        let token = match decode_clipboard_token(&loaded.bytes) {
            Ok(Some(token)) => token,
            Ok(None) => {
                debug!(
                    tab = %tab_id,
                    %vm_id,
                    "clipboard credential file in VM runtime directory had an empty token"
                );
                return;
            }
            Err(err) => {
                warn!(
                    tab = %tab_id,
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to decode clipboard credential file from VM runtime directory"
                );
                return;
            }
        };
        if lock_unpoison(&self.tokens).bind_reloaded_vm_token(
            tab_id,
            vm_id,
            token,
            loaded.write_seq,
        ) {
            migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
            debug!(tab = %tab_id, %vm_id, "reloaded clipboard token from VM runtime directory");
        }
    }

    pub async fn release_tab(&self, tab_id: &TabId) {
        {
            let mut reg = lock_unpoison(&self.tokens);
            let vm_id = reg.vm_id_for_tab(tab_id);
            let token = reg.token_by_tab.remove(tab_id);
            {
                let mut staged = lock_unpoison(&self.staged);
                remove_staged_key(&mut staged, &StagedKey::Tab(tab_id.clone()), None, tab_id);
                if let Some(vm_id) = vm_id {
                    remove_staged_key(&mut staged, &StagedKey::Vm(vm_id), None, tab_id);
                }
            }
            if let Some(token) = token {
                let keep_for_vm = reg
                    .by_token
                    .get(&token)
                    .is_some_and(|binding| binding.vm_id.is_some());
                if !keep_for_vm && reg.by_token.remove(&token).is_none() {
                    debug!(tab = %tab_id, "clipboard token already removed on tab release");
                }
            }
        }
        self.credentials
            .release_tab_host_file(GuestService::Clipboard, tab_id.clone())
            .await;
    }
}

struct PendingGuard {
    broker: Arc<ClipboardBroker>,
    request_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let _removed = self.broker.remove_pending(&self.request_id);
    }
}

pub async fn list_types(headers: HeaderMap, State(context): State<Arc<ServerContext>>) -> Response {
    handle_browser_to_vm(headers, context, ClipboardOp::ListTypes).await
}

pub async fn paste(
    headers: HeaderMap,
    Query(query): Query<PasteQuery>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let mime = query
        .mime_type
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    handle_browser_to_vm(headers, context, ClipboardOp::Read { mime }).await
}

async fn handle_browser_to_vm(
    headers: HeaderMap,
    context: Arc<ServerContext>,
    op: ClipboardOp,
) -> Response {
    let Some(tab_id) = authenticate_vm_request(&headers, &context.clipboard) else {
        return text_error(StatusCode::UNAUTHORIZED, "Invalid clipboard token");
    };

    if let Some(response) = serve_staged_clipboard(&context.clipboard, &tab_id, &op) {
        return response;
    }

    let request_id = Uuid::new_v4().to_string();
    let (head_tx, head_rx) = oneshot::channel();
    context.clipboard.insert_pending(
        request_id.clone(),
        tab_id.clone(),
        PendingRendezvous::BrowserToVm {
            head_tx,
            declines: DeclineTracker::default(),
        },
    );
    let _guard = PendingGuard {
        broker: Arc::clone(&context.clipboard),
        request_id: request_id.clone(),
    };

    if let Err(failure) = dispatch_to_browsers(&context, &tab_id, &request_id, op).await {
        return failure.into_response();
    }

    match timeout(RENDEZVOUS_TIMEOUT, head_rx).await {
        Ok(Ok(Ok(head))) => {
            let body_stream = stream::unfold(head.chunks, |mut rx| async move {
                rx.recv().await.map(|chunk| (chunk, rx))
            });
            build_clipboard_response(&head.content_type, Body::from_stream(body_stream))
        }
        Ok(Ok(Err(failure))) => failure.into_response(),
        Ok(Err(_)) => text_error(
            StatusCode::BAD_GATEWAY,
            "Browser disconnected before streaming clipboard data",
        ),
        Err(_) => text_error(
            StatusCode::GATEWAY_TIMEOUT,
            "Timed out waiting for browser clipboard stream",
        ),
    }
}

async fn authorize_tab_id(
    context: &ServerContext,
    session: &AuthenticatedSession,
    tab_id: &TabId,
) -> Option<Response> {
    let tab = match context.daemon.get_tab(tab_id).await {
        Ok(Some(tab)) => tab,
        Ok(None) => {
            return Some(ApiError::not_found("tab_not_found", "Tab not found.").into_response());
        }
        Err(_) => return Some(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    if session.require_tab_access(&tab).is_err() {
        return Some(ApiError::not_found("tab_not_found", "Tab not found.").into_response());
    }
    None
}

async fn authorize_clipboard_stream(
    context: &ServerContext,
    session: &AuthenticatedSession,
    request_id: &str,
) -> Option<Response> {
    let Some(tab_id) = context.clipboard.pending_tab_id(request_id) else {
        return Some(ApiError::not_found("not_found", "Resource not found.").into_response());
    };
    let tab = match context.daemon.get_tab(&tab_id).await {
        Ok(Some(tab)) => tab,
        Ok(None) => {
            return Some(ApiError::not_found("not_found", "Resource not found.").into_response());
        }
        Err(_) => return Some(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    let authorized = match &tab.owner {
        TabOwner::Project(project_id) if project_id.is_implicit_home() => {
            session.allows_untargeted(Permission::HostShellUse)
        }
        TabOwner::Project(project_id) => {
            session.allows_project(Permission::ProjectVmUse, project_id)
        }
        TabOwner::Scratch(_) => session.allows_untargeted(Permission::HostScratchUse),
        TabOwner::HostLogin { .. } => session.allows_untargeted(Permission::HostHarnessesManage),
    };
    if !authorized {
        return Some(ApiError::not_found("not_found", "Resource not found.").into_response());
    }
    None
}

#[derive(Debug)]
enum StagedEntryError {
    TooLarge(Box<LengthLimitError>),
    Receive(Box<dyn Error + Send + Sync>),
}

impl fmt::Display for StagedEntryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TooLarge(_) => "clipboard content is larger than 64 MiB",
            Self::Receive(_) => "clipboard content was not received completely",
        })
    }
}

impl Error for StagedEntryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TooLarge(source) => Some(source.as_ref()),
            Self::Receive(source) => Some(source.as_ref()),
        }
    }
}

impl IntoResponse for StagedEntryError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge(_) => text_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Clipboard content is larger than 64 MiB",
            ),
            Self::Receive(_) => StatusCode::BAD_REQUEST.into_response(),
        }
    }
}

async fn read_staged_entry(body: Body) -> Result<Bytes, StagedEntryError> {
    match Limited::new(body, MAX_STAGED_ENTRY_BYTES).collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(err) => Err(match err.downcast::<LengthLimitError>() {
            Ok(too_large) => StagedEntryError::TooLarge(too_large),
            Err(other) => StagedEntryError::Receive(other),
        }),
    }
}

pub async fn stage_browser_clipboard(
    session: AuthenticatedSession,
    AxumPath(tab_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
    request: Request,
) -> Response {
    let tab_id = TabId::new(tab_id);
    if let Some(response) = authorize_tab_id(&context, &session, &tab_id).await {
        return response;
    }
    let Ok(mode) = parse_stage_mode(request.headers()) else {
        return text_error(
            StatusCode::BAD_REQUEST,
            "Invalid clipboard stage mode header",
        );
    };
    let Some(stage_id) = header_str(request.headers(), CLIPBOARD_STAGE_ID_HEADER) else {
        return text_error(StatusCode::BAD_REQUEST, "Missing clipboard stage id header");
    };
    if !context.clipboard.has_live_tab(&tab_id) {
        return StatusCode::GONE.into_response();
    }
    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map_or_else(|| String::from("application/octet-stream"), str::to_owned);
    let body = match read_staged_entry(request.into_body()).await {
        Ok(body) => body,
        Err(err) => {
            warn!(
                tab = %tab_id,
                error = &err as &dyn Error,
                "failed to read staged clipboard payload"
            );
            return err.into_response();
        }
    };
    match context
        .clipboard
        .stage_entry(&tab_id, stage_id, content_type, body, mode)
    {
        StageEntryOutcome::Staged => StatusCode::NO_CONTENT.into_response(),
        StageEntryOutcome::TabGone => StatusCode::GONE.into_response(),
        StageEntryOutcome::StageMismatch => StatusCode::CONFLICT.into_response(),
    }
}

pub async fn clear_staged_clipboard(
    session: AuthenticatedSession,
    AxumPath(tab_id): AxumPath<String>,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let tab_id = TabId::new(tab_id);
    if let Some(response) = authorize_tab_id(&context, &session, &tab_id).await {
        return response;
    }
    let expected_stage_id = header_str(&headers, CLIPBOARD_STAGE_ID_HEADER);
    context
        .clipboard
        .clear_staged(&tab_id, expected_stage_id.as_deref());
    StatusCode::NO_CONTENT.into_response()
}

pub async fn browser_upload_stream(
    session: AuthenticatedSession,
    AxumPath(request_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
    request: Request,
) -> Response {
    if let Some(response) = authorize_clipboard_stream(&context, &session, &request_id).await {
        return response;
    }
    let headers = request.headers();
    let error_hint = header_str(headers, HEADER_CLIPBOARD_ERROR);
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|val| val.to_str().ok())
        .map_or_else(|| String::from("application/octet-stream"), str::to_owned);

    let failure = match reply_status(headers) {
        Some(ClipboardReplyStatus::Declined) => {
            return decline_response(&context.clipboard, &request_id);
        }
        Some(ClipboardReplyStatus::Empty) => Some(ClipboardFailure::Empty),
        None => error_hint.map(ClipboardFailure::Message),
    };

    let Some(head_tx) = context.clipboard.claim_browser_read(&request_id) else {
        return StatusCode::CONFLICT.into_response();
    };

    if let Some(failure) = failure {
        return if head_tx.send(Err(failure)).is_err() {
            StatusCode::GONE.into_response()
        } else {
            StatusCode::NO_CONTENT.into_response()
        };
    }

    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_PIPE_CAPACITY);
    if head_tx
        .send(Ok(StreamHead {
            content_type,
            chunks: chunk_rx,
        }))
        .is_err()
    {
        return StatusCode::GONE.into_response();
    }

    let mut incoming = request.into_body().into_data_stream();
    while let Some(next_chunk) = incoming.next().await {
        match next_chunk {
            Ok(bytes) => {
                if !bytes.is_empty() && chunk_tx.send(Ok(bytes)).await.is_err() {
                    break;
                }
            }
            Err(err) => {
                if chunk_tx
                    .send(Err(io::Error::other(err.to_string())))
                    .await
                    .is_err()
                {
                    debug!("clipboard reader left before the browser upload failed");
                }
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
    }

    StatusCode::NO_CONTENT.into_response()
}

pub async fn copy_from_vm(State(context): State<Arc<ServerContext>>, request: Request) -> Response {
    let Some(tab_id) = authenticate_vm_request(request.headers(), &context.clipboard) else {
        return text_error(StatusCode::UNAUTHORIZED, "Invalid clipboard token");
    };
    context.clipboard.clear_staged(&tab_id, None);

    let content_type = request
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|val| val.to_str().ok())
        .map_or_else(|| String::from("text/plain; charset=utf-8"), str::to_owned);

    let request_id = Uuid::new_v4().to_string();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_PIPE_CAPACITY);
    let (done_tx, done_rx) = oneshot::channel();
    context.clipboard.insert_pending(
        request_id.clone(),
        tab_id.clone(),
        PendingRendezvous::VmToBrowser {
            head: Some(StreamHead {
                content_type: content_type.clone(),
                chunks: chunk_rx,
            }),
            done_tx,
            declines: DeclineTracker::default(),
        },
    );
    let _guard = PendingGuard {
        broker: Arc::clone(&context.clipboard),
        request_id: request_id.clone(),
    };

    if let Err(failure) = dispatch_to_browsers(
        &context,
        &tab_id,
        &request_id,
        ClipboardOp::Write { mime: content_type },
    )
    .await
    {
        return failure.into_response();
    }

    let pump_future = async move {
        let mut incoming = request.into_body().into_data_stream();
        while let Some(next_chunk) = incoming.next().await {
            match next_chunk {
                Ok(bytes) => {
                    if !bytes.is_empty() && chunk_tx.send(Ok(bytes)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    if chunk_tx
                        .send(Err(io::Error::other(err.to_string())))
                        .await
                        .is_err()
                    {
                        debug!("browser left before the clipboard upload from the VM failed");
                    }
                    break;
                }
            }
        }
        drop(chunk_tx);
    };

    let wait_future = timeout(RENDEZVOUS_TIMEOUT, done_rx);
    let ((), ack_result) = tokio::join!(pump_future, wait_future);

    match ack_result {
        Ok(Ok(Ok(()))) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(Err(failure))) => failure.into_response(),
        Ok(Err(_)) => text_error(
            StatusCode::BAD_GATEWAY,
            "Browser disconnected before completing clipboard write",
        ),
        Err(_) => text_error(
            StatusCode::GATEWAY_TIMEOUT,
            "Timed out waiting for browser clipboard write",
        ),
    }
}

pub async fn clear_from_vm(
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let Some(tab_id) = authenticate_vm_request(&headers, &context.clipboard) else {
        return text_error(StatusCode::UNAUTHORIZED, "Invalid clipboard token");
    };
    context.clipboard.clear_staged(&tab_id, None);

    let request_id = Uuid::new_v4().to_string();
    let (done_tx, done_rx) = oneshot::channel();
    context.clipboard.insert_pending(
        request_id.clone(),
        tab_id.clone(),
        PendingRendezvous::ClearOnly {
            done_tx,
            declines: DeclineTracker::default(),
        },
    );
    let _guard = PendingGuard {
        broker: Arc::clone(&context.clipboard),
        request_id: request_id.clone(),
    };

    if let Err(failure) =
        dispatch_to_browsers(&context, &tab_id, &request_id, ClipboardOp::Clear).await
    {
        return failure.into_response();
    }

    match timeout(RENDEZVOUS_TIMEOUT, done_rx).await {
        Ok(Ok(Ok(()))) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(Err(failure))) => failure.into_response(),
        Ok(Err(_)) => text_error(
            StatusCode::BAD_GATEWAY,
            "Browser disconnected before clearing clipboard",
        ),
        Err(_) => text_error(
            StatusCode::GATEWAY_TIMEOUT,
            "Timed out waiting for browser clipboard clear",
        ),
    }
}

pub async fn browser_download_stream(
    session: AuthenticatedSession,
    AxumPath(request_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if let Some(response) = authorize_clipboard_stream(&context, &session, &request_id).await {
        return response;
    }
    let Some(head) = context.clipboard.take_vm_stream_head(&request_id) else {
        return StatusCode::CONFLICT.into_response();
    };
    let body_stream = stream::unfold(head.chunks, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Ok(ct) = HeaderValue::from_str(&head.content_type) {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    builder
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn browser_stream_done(
    session: AuthenticatedSession,
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if let Some(response) = authorize_clipboard_stream(&context, &session, &request_id).await {
        return response;
    }
    if reply_status(&headers) == Some(ClipboardReplyStatus::Declined) {
        return decline_response(&context.clipboard, &request_id);
    }
    let outcome = match header_str(&headers, HEADER_CLIPBOARD_ERROR) {
        Some(msg) => Err(ClipboardFailure::Message(msg)),
        None => Ok(()),
    };
    if context.clipboard.finish_pending_ack(&request_id, outcome) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CONFLICT.into_response()
    }
}

enum BrowserDispatchFailure {
    NoBrowserConnected,
    TabUnavailable,
}

impl IntoResponse for BrowserDispatchFailure {
    fn into_response(self) -> Response {
        match self {
            Self::NoBrowserConnected => text_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "No browser connected to this terminal tab",
            ),
            Self::TabUnavailable => {
                text_error(StatusCode::GONE, "Terminal tab is no longer active")
            }
        }
    }
}

async fn dispatch_to_browsers(
    context: &ServerContext,
    tab_id: &TabId,
    request_id: &str,
    op: ClipboardOp,
) -> Result<(), BrowserDispatchFailure> {
    match context
        .daemon
        .send_clipboard_request(tab_id, request_id.to_owned(), op)
        .await
    {
        Ok(0) => Err(BrowserDispatchFailure::NoBrowserConnected),
        Ok(respondents) => {
            context
                .clipboard
                .record_expected_respondents(request_id, respondents);
            Ok(())
        }
        Err(err) => {
            debug!(tab = %tab_id, %err, "clipboard request failed because tab is unavailable");
            Err(BrowserDispatchFailure::TabUnavailable)
        }
    }
}

fn decline_response(broker: &ClipboardBroker, request_id: &str) -> Response {
    if broker.record_decline(request_id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CONFLICT.into_response()
    }
}

fn authenticate_vm_request(headers: &HeaderMap, broker: &ClipboardBroker) -> Option<TabId> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?;
    if token.is_empty() {
        return None;
    }
    broker.resolve_token(token)
}

fn serve_staged_clipboard(
    broker: &ClipboardBroker,
    tab_id: &TabId,
    op: &ClipboardOp,
) -> Option<Response> {
    match op {
        ClipboardOp::ListTypes => {
            let types = broker.staged_types(tab_id)?;
            let body = format!("{}\n", types.join("\n"));
            Some(build_clipboard_response(
                "text/plain; charset=utf-8",
                Body::from(body),
            ))
        }
        ClipboardOp::Read { mime } => match broker.read_staged_entry(tab_id, mime.as_deref()) {
            StagedReadOutcome::NoStagedClipboard => None,
            StagedReadOutcome::Empty => Some(StatusCode::NO_CONTENT.into_response()),
            StagedReadOutcome::Hit { content_type, body } => {
                Some(build_clipboard_response(&content_type, Body::from(body)))
            }
        },
        ClipboardOp::Write { .. } | ClipboardOp::Clear | ClipboardOp::Unknown => None,
    }
}

fn migrate_tab_staged_to_vm(
    staged: &mut HashMap<StagedKey, StagedClipboard>,
    tab_id: &TabId,
    vm_id: &str,
) {
    if let Some(entry) = staged.remove(&StagedKey::Tab(tab_id.clone()))
        && staged
            .insert(StagedKey::Vm(vm_id.to_owned()), entry)
            .is_some()
    {
        debug!(tab = %tab_id, %vm_id, "replaced staged clipboard when binding VM");
    }
}

fn remove_staged_key(
    staged: &mut HashMap<StagedKey, StagedClipboard>,
    key: &StagedKey,
    expected_stage_id: Option<&str>,
    tab_id: &TabId,
) {
    let should_remove = match (staged.get(key), expected_stage_id) {
        (Some(_), None) => true,
        (Some(entry), Some(stage_id)) => entry.stage_id == stage_id,
        (None, _) => false,
    };
    if should_remove && staged.remove(key).is_some() {
        debug!(tab = %tab_id, "cleared staged clipboard");
    }
}

fn build_clipboard_response(content_type: &str, body: Body) -> Response {
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_stage_mode(headers: &HeaderMap) -> Result<ClipboardStageMode, UnknownClipboardStageMode> {
    let Some(raw) = header_str(headers, CLIPBOARD_STAGE_MODE_HEADER) else {
        return Ok(ClipboardStageMode::Replace);
    };
    raw.parse()
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn reply_status(headers: &HeaderMap) -> Option<ClipboardReplyStatus> {
    let raw = header_str(headers, HEADER_CLIPBOARD_STATUS)?;
    match raw.parse() {
        Ok(status) => Some(status),
        Err(err) => {
            debug!(status = %raw, error = &err as &dyn Error, "ignoring clipboard reply status");
            None
        }
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_owned)
}

fn text_error(status: StatusCode, message: &str) -> Response {
    (status, message.to_owned()).into_response()
}

fn decode_clipboard_token(bytes: &[u8]) -> Result<Option<String>, serde_json::Error> {
    let parsed = serde_json::from_slice::<ClipboardBridgeConfig>(bytes)?;
    let token = parsed.token.trim();
    Ok((!token.is_empty()).then(|| token.to_owned()))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;

    use axum::body::{Body, Bytes};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use beamshift_core::terminal::TabId;
    use futures_util::stream;

    use super::{MAX_STAGED_ENTRY_BYTES, TokenRegistry, read_staged_entry};

    #[tokio::test]
    async fn staged_entry_is_limited_and_interrupted_uploads_are_rejected()
    -> Result<(), Box<dyn Error>> {
        const CHUNK: Bytes = Bytes::from_static(&[7; 1024 * 1024]);
        let chunks =
            |count: usize| stream::iter(std::iter::repeat_n(CHUNK, count).map(Ok::<_, io::Error>));
        let largest = MAX_STAGED_ENTRY_BYTES / CHUNK.len();

        let accepted = read_staged_entry(Body::from_stream(chunks(largest))).await?;
        assert_eq!(accepted.len(), MAX_STAGED_ENTRY_BYTES);
        let oversized = read_staged_entry(Body::from_stream(chunks(largest + 1)))
            .await
            .err()
            .ok_or("oversized clipboard entry was accepted")?;
        assert_eq!(
            oversized.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let interrupted = stream::iter([Ok(CHUNK), Err(io::Error::other("client left"))]);
        let interrupted = read_staged_entry(Body::from_stream(interrupted))
            .await
            .err()
            .ok_or("interrupted clipboard entry was accepted")?;
        assert_eq!(
            interrupted.into_response().status(),
            StatusCode::BAD_REQUEST
        );
        Ok(())
    }

    #[test]
    fn stale_write_seq_does_not_clobber_newer_clipboard_token() {
        let mut registry = TokenRegistry::default();
        let tab_id = TabId::new("tab-clip-race");

        registry.bind_host_file(&tab_id, String::from("clip-newer"), 9);
        registry.bind_host_file(&tab_id, String::from("clip-stale"), 5);

        assert_eq!(
            registry.token_by_tab.get(&tab_id).map(String::as_str),
            Some("clip-newer")
        );
        assert!(registry.by_token.contains_key("clip-newer"));
        assert!(!registry.by_token.contains_key("clip-stale"));

        assert!(!registry.bind_reloaded_vm_token(
            &tab_id,
            "vm-clip-race",
            String::from("clip-vm-stale"),
            6,
        ));
        assert_eq!(
            registry.token_by_tab.get(&tab_id).map(String::as_str),
            Some("clip-newer")
        );
    }
}
