// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    CLIPBOARD_STAGE_ID_HEADER, CLIPBOARD_STAGE_MODE_HEADER, ClipboardOp, ClipboardReplyStatus,
    ClipboardStageMode, UnknownClipboardStageMode,
};
use beamshift_core::terminal::{TabId, TabMeta};
use beamshift_pty::ClipboardLifecycle;
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::private_files::{create_private_dir, write_private_file};
use crate::routes::ServerContext;

const STREAM_PIPE_CAPACITY: usize = 32;
const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(12);
const HEADER_CLIPBOARD_STATUS: &str = "x-beamshift-clipboard-status";
const HEADER_CLIPBOARD_ERROR: &str = "x-beamshift-clipboard-error";
const HOST_FILE_PREFIX: &str = "tab-";
const HOST_FILE_SUFFIX: &str = ".json";

#[derive(Debug, Deserialize)]
pub struct PasteQuery {
    #[serde(rename = "type")]
    pub mime_type: Option<String>,
}

struct TokenBinding {
    active_tab: TabId,
    vm_id: Option<String>,
    host_file: Option<PathBuf>,
}

#[derive(Default)]
struct TokenRegistry {
    by_token: HashMap<String, TokenBinding>,
    token_by_tab: HashMap<TabId, String>,
    token_by_vm: HashMap<String, String>,
}

impl TokenRegistry {
    fn bind_host_file(&mut self, tab_id: &TabId, token: String, host_file: PathBuf) {
        if let Some(replaced) = self.token_by_tab.insert(tab_id.clone(), token.clone())
            && replaced != token
            && self.by_token.remove(&replaced).is_some()
        {
            debug!(tab = %tab_id, "replaced the clipboard token of a tab");
        }
        let binding = TokenBinding {
            active_tab: tab_id.clone(),
            vm_id: None,
            host_file: Some(host_file),
        };
        if self.by_token.insert(token, binding).is_some() {
            warn!(tab = %tab_id, "replaced an existing clipboard token binding");
        }
    }
    fn unbind_host_file(&mut self, tab_id: &TabId, token: &str) {
        self.token_by_tab
            .retain(|bound_tab, bound_token| bound_tab != tab_id || bound_token != token);
        if self.by_token.remove(token).is_none() {
            debug!(tab = %tab_id, "clipboard token was already unbound");
        }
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
        for binding in self.by_token.values_mut() {
            if stale_tabs.contains(&binding.active_tab) {
                binding.host_file = None;
            }
        }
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
    runtime_dir: PathBuf,
    tokens: Mutex<TokenRegistry>,
    pending: Mutex<HashMap<String, PendingRendezvous>>,
    staged: Mutex<HashMap<StagedKey, StagedClipboard>>,
}

impl ClipboardBroker {
    #[must_use]
    pub fn new(base_url: String, runtime_dir: PathBuf) -> Self {
        ensure_private_dir(&runtime_dir);
        Self {
            base_url,
            runtime_dir,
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

    pub fn reconcile_live_tabs(&self, adopted_tabs: &[TabMeta], is_kept: impl Fn(&TabId) -> bool) {
        let bound_tabs = lock_unpoison(&self.tokens).bound_tabs();
        let stale_tabs: HashSet<TabId> = bound_tabs
            .into_iter()
            .filter(|tab_id| !is_kept(tab_id))
            .collect();
        let live_vm_ids: HashSet<&str> = adopted_tabs
            .iter()
            .filter_map(|tab| tab.vm_id.as_deref())
            .collect();
        {
            let mut reg = lock_unpoison(&self.tokens);
            reg.forget_tabs(&stale_tabs, &live_vm_ids);
            lock_unpoison(&self.staged).retain(|key, _| match key {
                StagedKey::Tab(tab_id) => is_kept(tab_id),
                StagedKey::Vm(vm_id) => live_vm_ids.contains(vm_id.as_str()),
            });
        }
        for tab in adopted_tabs {
            self.adopt_host_file(&tab.id);
            if let Some(vm_id) = tab.vm_id.as_deref() {
                self.bind_vm(&tab.id, vm_id);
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
        self.remove_host_files_of_other_tabs(is_kept);
    }

    fn host_file_path(&self, tab_id: &TabId) -> PathBuf {
        self.runtime_dir.join(format!(
            "{HOST_FILE_PREFIX}{}{HOST_FILE_SUFFIX}",
            tab_id.as_str()
        ))
    }

    fn adopt_host_file(&self, tab_id: &TabId) {
        if lock_unpoison(&self.tokens)
            .token_by_tab
            .contains_key(tab_id)
        {
            return;
        }
        let path = self.host_file_path(tab_id);
        let token = match read_clipboard_token(&path) {
            Ok(Some(token)) => token,
            Ok(None) => return,
            Err(err) => {
                warn!(path = %path.display(), error = &err as &dyn Error, "failed to adopt clipboard credential file");
                return;
            }
        };
        lock_unpoison(&self.tokens).bind_host_file(tab_id, token, path);
    }

    fn remove_host_files_of_other_tabs(&self, is_kept: impl Fn(&TabId) -> bool) {
        let entries = match fs::read_dir(&self.runtime_dir) {
            Ok(entries) => entries,
            Err(err) => {
                warn!(path = %self.runtime_dir.display(), %err, "failed to list clipboard credential files");
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    warn!(%err, "failed to read a clipboard credential file entry");
                    continue;
                }
            };
            let Some(tab_id) = host_file_tab_id(&entry.file_name()) else {
                continue;
            };
            if is_kept(&tab_id) {
                continue;
            }
            let path = entry.path();
            remove_host_file(&path);
        }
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
            .any(|stored| constant_time_eq(stored.as_bytes(), token.as_bytes()))
    }

    #[must_use]
    pub fn tokens_equal(left: &str, right: &str) -> bool {
        constant_time_eq(left.as_bytes(), right.as_bytes())
    }

    fn resolve_token(&self, token: &str) -> Option<TabId> {
        let reg = lock_unpoison(&self.tokens);
        reg.by_token.iter().find_map(|(stored, binding)| {
            constant_time_eq(stored.as_bytes(), token.as_bytes())
                .then(|| binding.active_tab.clone())
        })
    }

    fn insert_pending(&self, request_id: String, entry: PendingRendezvous) {
        let _prev = lock_unpoison(&self.pending).insert(request_id, entry);
    }

    fn remove_pending(&self, request_id: &str) -> Option<PendingRendezvous> {
        lock_unpoison(&self.pending).remove(request_id)
    }

    fn claim_browser_read(
        &self,
        request_id: &str,
    ) -> Option<oneshot::Sender<Result<StreamHead, ClipboardFailure>>> {
        let mut map = lock_unpoison(&self.pending);
        if !matches!(
            map.get(request_id),
            Some(PendingRendezvous::BrowserToVm { .. })
        ) {
            return None;
        }
        match map.remove(request_id) {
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
            .and_then(PendingRendezvous::open_declines)
        else {
            return false;
        };
        update(declines);
        if declines.all_declined()
            && let Some(pending) = map.remove(request_id)
            && !pending.fail(ClipboardFailure::AllRespondentsDeclined)
        {
            debug!("clipboard requester left before every browser declined");
        }
        true
    }

    fn take_vm_stream_head(&self, request_id: &str) -> Option<StreamHead> {
        let mut map = lock_unpoison(&self.pending);
        match map.get_mut(request_id) {
            Some(PendingRendezvous::VmToBrowser { head, .. }) => head.take(),
            _ => None,
        }
    }

    fn finish_pending_ack(&self, request_id: &str, outcome: Result<(), ClipboardFailure>) -> bool {
        let mut map = lock_unpoison(&self.pending);
        if !matches!(
            map.get(request_id),
            Some(PendingRendezvous::VmToBrowser { .. } | PendingRendezvous::ClearOnly { .. })
        ) {
            return false;
        }
        match map.remove(request_id) {
            Some(
                PendingRendezvous::VmToBrowser { done_tx, .. }
                | PendingRendezvous::ClearOnly { done_tx, .. },
            ) => done_tx.send(outcome).is_ok(),
            _ => false,
        }
    }
}

impl ClipboardLifecycle for ClipboardBroker {
    fn provision_tab(&self, tab_id: &TabId) -> Option<PathBuf> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let file_path = self.host_file_path(tab_id);
        let payload = json!({
            "url": self.base_url,
            "token": token,
        })
        .to_string();

        lock_unpoison(&self.tokens).bind_host_file(tab_id, token.clone(), file_path.clone());
        if let Err(err) = write_private_file(&file_path, payload.as_bytes()) {
            warn!(tab = %tab_id, %err, "failed to write clipboard credential file");
            lock_unpoison(&self.tokens).unbind_host_file(tab_id, &token);
            remove_host_file(&file_path);
            return None;
        }
        Some(file_path)
    }

    fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        let mut reg = lock_unpoison(&self.tokens);
        if let Some(token) = reg.token_by_tab.get(tab_id).cloned() {
            if let Some(binding) = reg.by_token.get_mut(&token) {
                binding.vm_id = Some(vm_id.to_owned());
            }
            if reg.token_by_vm.insert(vm_id.to_owned(), token).is_some() {
                debug!(tab = %tab_id, %vm_id, "replaced VM clipboard token mapping");
            }
            migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
            return;
        }
        if let Some(token) = reg.token_by_vm.get(vm_id).cloned() {
            if let Some(binding) = reg.by_token.get_mut(&token) {
                binding.active_tab = tab_id.clone();
            }
            if reg.token_by_tab.insert(tab_id.clone(), token).is_some() {
                debug!(tab = %tab_id, %vm_id, "replaced tab clipboard token mapping");
            }
            migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
            return;
        }
        drop(reg);

        if let Some(token) = load_vm_clipboard_token(vm_id) {
            let mut reg = lock_unpoison(&self.tokens);
            if reg
                .token_by_tab
                .insert(tab_id.clone(), token.clone())
                .is_some()
            {
                debug!(tab = %tab_id, %vm_id, "replaced tab clipboard token on reload");
            }
            if reg
                .token_by_vm
                .insert(vm_id.to_owned(), token.clone())
                .is_some()
            {
                debug!(tab = %tab_id, %vm_id, "replaced VM clipboard token on reload");
            }
            if reg
                .by_token
                .insert(
                    token,
                    TokenBinding {
                        active_tab: tab_id.clone(),
                        vm_id: Some(vm_id.to_owned()),
                        host_file: None,
                    },
                )
                .is_some()
            {
                debug!(tab = %tab_id, %vm_id, "replaced clipboard token binding on reload");
            }
            migrate_tab_staged_to_vm(&mut lock_unpoison(&self.staged), tab_id, vm_id);
            debug!(tab = %tab_id, %vm_id, "reloaded clipboard token from VM runtime directory");
        }
    }

    fn release_tab(&self, tab_id: &TabId) {
        let file_to_remove = {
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
            let Some(token) = token else {
                return;
            };
            let keep_for_vm = reg
                .by_token
                .get(&token)
                .is_some_and(|binding| binding.vm_id.is_some());
            if keep_for_vm {
                reg.by_token
                    .get_mut(&token)
                    .and_then(|binding| binding.host_file.take())
            } else {
                reg.by_token
                    .remove(&token)
                    .and_then(|mut binding| binding.host_file.take())
            }
        };
        if let Some(path) = file_to_remove {
            remove_host_file(&path);
        }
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

pub async fn stage_browser_clipboard(
    AxumPath(tab_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
    request: Request,
) -> Response {
    let tab_id = TabId::new(tab_id);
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
    let body = match axum::body::to_bytes(request.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(err) => {
            warn!(tab = %tab_id, %err, "failed to read staged clipboard payload");
            return StatusCode::BAD_REQUEST.into_response();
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
    AxumPath(tab_id): AxumPath<String>,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let tab_id = TabId::new(tab_id);
    let expected_stage_id = header_str(&headers, CLIPBOARD_STAGE_ID_HEADER);
    context
        .clipboard
        .clear_staged(&tab_id, expected_stage_id.as_deref());
    StatusCode::NO_CONTENT.into_response()
}

pub async fn browser_upload_stream(
    AxumPath(request_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
    request: Request,
) -> Response {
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
    AxumPath(request_id): AxumPath<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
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
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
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

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[derive(Deserialize)]
struct PersistedClipboardConfig {
    token: String,
}

fn load_vm_clipboard_token(vm_id: &str) -> Option<String> {
    let config_path = beamshift_pty::vm_data_dir(vm_id)?.join("beamshift-clipboard.json");
    read_clipboard_token(&config_path).ok().flatten()
}

fn read_clipboard_token(path: &Path) -> Result<Option<String>, ClipboardTokenReadError> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ClipboardTokenReadError::Read(err)),
    };
    let parsed = serde_json::from_str::<PersistedClipboardConfig>(&raw)
        .map_err(ClipboardTokenReadError::Decode)?;
    let token = parsed.token.trim();
    Ok((!token.is_empty()).then(|| token.to_owned()))
}

#[derive(Debug)]
enum ClipboardTokenReadError {
    Read(io::Error),
    Decode(serde_json::Error),
}

impl fmt::Display for ClipboardTokenReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(_) => formatter.write_str("failed to read clipboard credentials"),
            Self::Decode(_) => formatter.write_str("clipboard credentials are not valid JSON"),
        }
    }
}

impl Error for ClipboardTokenReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(source) => Some(source),
            Self::Decode(source) => Some(source),
        }
    }
}

fn host_file_tab_id(file_name: &OsStr) -> Option<TabId> {
    file_name
        .to_str()?
        .strip_prefix(HOST_FILE_PREFIX)?
        .strip_suffix(HOST_FILE_SUFFIX)
        .filter(|tab_id| !tab_id.is_empty())
        .map(TabId::new)
}

fn remove_host_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove clipboard credential file");
    }
}

fn ensure_private_dir(dir: &Path) {
    if let Err(err) = create_private_dir(dir) {
        warn!(path = %dir.display(), %err, "failed to create clipboard runtime dir");
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
