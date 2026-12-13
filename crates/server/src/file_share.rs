// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_contracts::{ApiErrorResponse, CreateFileShareLinkRequest, FileShareLinkResponse};
use beamshift_core::project::{ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::{error, warn};

use crate::files_api::{
    RedirectTarget, RegisteredFile, canonicalize_regular_file, encode_segment, path_basename,
    resolve_file_under_root, resolve_project_file_path, resolve_registered_file, resolve_tab_cwd,
    resolve_worktree_file_path, stream_from_vm_token, stream_local_file, text_response,
};
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

const SHARE_LINK_TTL: Duration = Duration::from_secs(600);
const MAX_ACTIVE_GRANTS: usize = 512;
const TOKEN_BYTES: usize = 32;
const MAX_TOKEN_LEN: usize = 128;
const FALLBACK_FILENAME: &str = "download";
const MAX_FILENAME_BYTES: usize = 200;
const MAX_KEPT_EXTENSION_BYTES: usize = 16;
const SHARE_SCOPE_ERROR: &str =
    "Only files inside registered Beamshift projects or active sessions can be shared.";

type ShareError = (StatusCode, &'static str, &'static str);

#[derive(Debug)]
pub enum FileShareMintError {
    Randomness(getrandom::Error),
    ClockOverflow,
}

impl fmt::Display for FileShareMintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Randomness(err) => write!(f, "failed to generate share token: {err}"),
            Self::ClockOverflow => f.write_str("monotonic clock overflowed share link expiry"),
        }
    }
}

impl Error for FileShareMintError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Randomness(err) => Some(err),
            Self::ClockOverflow => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedLocalTarget {
    LocalFile {
        canonical_root: PathBuf,
        rel_path: PathBuf,
    },
    Project {
        project_id: String,
        rel_path: String,
    },
    Worktree {
        project_id: String,
        worktree_id: String,
        rel_path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedFileTarget {
    Local(SharedLocalTarget),
    Vm { vm_token: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFileGrant {
    pub target: SharedFileTarget,
    pub filename: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintedShareLink {
    pub token: String,
    pub filename: String,
    pub expires_in_secs: u64,
}

#[derive(Default)]
pub struct FileShareBroker {
    grants: Mutex<HashMap<String, SharedFileGrant>>,
}

impl FileShareBroker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// # Errors
    pub fn mint(
        &self,
        target: SharedFileTarget,
        raw_filename: &str,
    ) -> Result<MintedShareLink, FileShareMintError> {
        let token = generate_token().map_err(FileShareMintError::Randomness)?;
        let filename = sanitize_share_filename(raw_filename);
        let now = Instant::now();
        let expires_at = now
            .checked_add(SHARE_LINK_TTL)
            .ok_or(FileShareMintError::ClockOverflow)?;

        let grant = SharedFileGrant {
            target,
            filename: filename.clone(),
            expires_at,
        };

        let mut grants = lock_unpoison(&self.grants);
        prune_expired(&mut grants, now);
        while grants.len() >= MAX_ACTIVE_GRANTS {
            let Some(oldest_key) = grants
                .iter()
                .min_by(|(key_a, grant_a), (key_b, grant_b)| {
                    grant_a
                        .expires_at
                        .cmp(&grant_b.expires_at)
                        .then_with(|| key_a.cmp(key_b))
                })
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if grants.remove(&oldest_key).is_none() {
                break;
            }
        }
        if grants.insert(token.clone(), grant).is_some() {
            warn!("replaced an existing file share token");
        }
        drop(grants);

        Ok(MintedShareLink {
            token,
            filename,
            expires_in_secs: SHARE_LINK_TTL.as_secs(),
        })
    }

    #[must_use]
    pub fn lookup(&self, token: &str) -> Option<SharedFileGrant> {
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return None;
        }
        let now = Instant::now();
        let mut grants = lock_unpoison(&self.grants);
        prune_expired(&mut grants, now);
        grants.get(token).cloned()
    }
}

pub async fn create_file_share_link(
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateFileShareLinkRequest>,
) -> Response {
    let trimmed = payload.path.trim();
    if trimmed.is_empty() {
        return share_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "File path cannot be empty.",
        );
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return share_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "File path contains invalid characters.",
        );
    }
    if !Path::new(trimmed).is_absolute() {
        return share_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "File path must be absolute.",
        );
    }

    let tab_meta = match resolve_optional_share_tab(&context, payload.tab.as_deref()).await {
        Ok(tab) => tab,
        Err((status, code, msg)) => return share_error_response(status, code, msg),
    };

    let (target, filename) = match resolve_share_target(&context, trimmed, tab_meta).await {
        Ok(resolved) => resolved,
        Err((status, code, msg)) => return share_error_response(status, code, msg),
    };

    match context.file_shares.mint(target, &filename) {
        Ok(minted) => {
            let encoded_name = encode_segment(&minted.filename);
            Json(FileShareLinkResponse {
                url: format!("/api/files/shared/{}/{encoded_name}", minted.token),
                expires_in_secs: minted.expires_in_secs,
            })
            .into_response()
        }
        Err(err) => {
            error!(%err, "failed to mint shared file download link");
            share_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "mint_failed",
                "Failed to create download link.",
            )
        }
    }
}

pub async fn serve_shared_file(
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath(token): AxumPath<String>,
) -> Response {
    serve_shared_token(&context, &method, &headers, &token, None).await
}

pub async fn serve_shared_file_with_name(
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((token, filename)): AxumPath<(String, String)>,
) -> Response {
    serve_shared_token(&context, &method, &headers, &token, Some(&filename)).await
}

async fn serve_shared_token(
    context: &ServerContext,
    method: &Method,
    headers: &HeaderMap,
    token: &str,
    expected_filename: Option<&str>,
) -> Response {
    let mut response = match context
        .file_shares
        .lookup(token)
        .filter(|grant| expected_filename.is_none_or(|name| name == grant.filename))
    {
        Some(grant) => stream_shared_target(context, method, headers, grant.target).await,
        None => text_response(
            StatusCode::NOT_FOUND,
            "Shared file link not found or expired.",
        ),
    };
    let resp_headers = response.headers_mut();
    set_header(
        resp_headers,
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    set_header(
        resp_headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    set_header(
        resp_headers,
        CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    set_header(
        resp_headers,
        REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

async fn stream_shared_target(
    context: &ServerContext,
    method: &Method,
    headers: &HeaderMap,
    target: SharedFileTarget,
) -> Response {
    match target {
        SharedFileTarget::Vm { vm_token, path } => {
            if !context.clipboard.is_valid_token(&vm_token)
                || !context.vm_files.has_connected_vm(&vm_token)
            {
                return text_response(
                    StatusCode::NOT_FOUND,
                    "Shared file link not found or expired.",
                );
            }
            stream_from_vm_token(context, method, headers, &vm_token, &path, true).await
        }
        SharedFileTarget::Local(local_target) => {
            let store = Arc::clone(&context.store);
            let resolved = task::spawn_blocking(move || {
                resolve_shared_local_path(store.as_ref(), local_target)
            })
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve shared file.",
            )));
            match resolved {
                Ok(canonical_target) => {
                    stream_local_file(canonical_target, true, method, headers).await
                }
                Err((status, msg)) => text_response(status, msg),
            }
        }
    }
}

fn resolve_shared_local_path(
    store: &SqliteStore,
    target: SharedLocalTarget,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    match target {
        SharedLocalTarget::LocalFile {
            canonical_root,
            rel_path,
        } => resolve_file_under_root(&canonical_root, &rel_path),
        SharedLocalTarget::Project {
            project_id,
            rel_path,
        } => resolve_project_file_path(store, &project_id, &rel_path),
        SharedLocalTarget::Worktree {
            project_id,
            worktree_id,
            rel_path,
        } => resolve_worktree_file_path(store, &project_id, &worktree_id, &rel_path),
    }
}

async fn resolve_optional_share_tab(
    context: &ServerContext,
    raw_tab: Option<&str>,
) -> Result<Option<TabMeta>, ShareError> {
    let Some(tab_id) = raw_tab.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    match context.daemon.get_tab(&TabId::new(tab_id.to_owned())).await {
        Ok(Some(tab)) => Ok(Some(tab)),
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            "tab_not_found",
            "Terminal tab not found.",
        )),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "tab_lookup_failed",
            "Failed to look up terminal tab.",
        )),
    }
}

async fn resolve_share_target(
    context: &ServerContext,
    trimmed: &str,
    tab_meta: Option<TabMeta>,
) -> Result<(SharedFileTarget, String), ShareError> {
    if let Some(tab) = tab_meta {
        return match tab.kind {
            TabKind::Vm => resolve_vm_share_target(context, &tab.id, trimmed).await,
            TabKind::Local => resolve_local_or_registered_target(context, &tab, trimmed).await,
        };
    }
    resolve_registered_share_target(context, trimmed).await
}

async fn resolve_registered_share_target(
    context: &ServerContext,
    trimmed: &str,
) -> Result<(SharedFileTarget, String), ShareError> {
    let target_input = trimmed.to_owned();
    let store = Arc::clone(&context.store);
    let registered =
        task::spawn_blocking(move || resolve_registered_file(store.as_ref(), &target_input))
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve project file.",
            )));
    match registered {
        Ok(file) => registered_to_share_target(file),
        Err((StatusCode::FORBIDDEN, _)) => {
            Err((StatusCode::FORBIDDEN, "file_unavailable", SHARE_SCOPE_ERROR))
        }
        Err((status, msg)) => Err((status, "file_unavailable", msg)),
    }
}

async fn resolve_local_or_registered_target(
    context: &ServerContext,
    tab: &TabMeta,
    trimmed: &str,
) -> Result<(SharedFileTarget, String), ShareError> {
    match resolve_registered_share_target(context, trimmed).await {
        Ok(found) => Ok(found),
        Err((StatusCode::FORBIDDEN, _, _)) => {
            resolve_local_tab_share_target(context, tab, trimmed).await
        }
        Err(other) => Err(other),
    }
}

fn registered_to_share_target(
    file: RegisteredFile,
) -> Result<(SharedFileTarget, String), ShareError> {
    let filename = path_basename(&file.canonical_target).to_owned();
    let rel_str = file
        .rel_path
        .to_str()
        .ok_or((
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "File path contains non-UTF-8 characters.",
        ))?
        .to_owned();
    let local_target = match file.owner {
        RedirectTarget::Project(project_id) => SharedLocalTarget::Project {
            project_id,
            rel_path: rel_str,
        },
        RedirectTarget::Worktree {
            project_id,
            worktree_id,
        } => SharedLocalTarget::Worktree {
            project_id,
            worktree_id,
            rel_path: rel_str,
        },
    };
    Ok((SharedFileTarget::Local(local_target), filename))
}

async fn resolve_vm_share_target(
    context: &ServerContext,
    tab_id: &TabId,
    trimmed: &str,
) -> Result<(SharedFileTarget, String), ShareError> {
    let Some(vm_token) = context
        .clipboard
        .token_for_tab(tab_id)
        .filter(|token| context.vm_files.has_connected_vm(token))
    else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "vm_unavailable",
            "VM file access is unavailable.",
        ));
    };
    let entries = context
        .vm_files
        .stat_in_vm(&vm_token, None, vec![trimmed.to_owned()])
        .await
        .map_err(|failure| {
            let (status, msg) = failure.to_http();
            (status, "vm_file_error", msg)
        })?;
    let entry = entries
        .into_iter()
        .find(|item| item.raw == trimmed)
        .ok_or((StatusCode::NOT_FOUND, "not_found", "File not found."))?;
    let filename = path_basename(Path::new(&entry.resolved)).to_owned();
    Ok((
        SharedFileTarget::Vm {
            vm_token,
            path: entry.resolved,
        },
        filename,
    ))
}

async fn resolve_local_tab_share_target(
    context: &ServerContext,
    tab: &TabMeta,
    trimmed: &str,
) -> Result<(SharedFileTarget, String), ShareError> {
    let allowed_roots = resolve_local_tab_allowed_roots(context, tab).await?;
    if allowed_roots.is_empty() {
        return Err((StatusCode::FORBIDDEN, "file_unavailable", SHARE_SCOPE_ERROR));
    }
    let input = trimmed.to_owned();
    let resolved = task::spawn_blocking(move || confine_file_to_roots(&input, &allowed_roots))
        .await
        .unwrap_or(Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to inspect file.",
        )))
        .map_err(|(status, msg)| (status, "file_unavailable", msg))?;
    let (canonical_root, rel_path, filename) = resolved;
    Ok((
        SharedFileTarget::Local(SharedLocalTarget::LocalFile {
            canonical_root,
            rel_path,
        }),
        filename,
    ))
}

async fn resolve_local_tab_allowed_roots(
    context: &ServerContext,
    tab: &TabMeta,
) -> Result<Vec<PathBuf>, ShareError> {
    let mut roots = Vec::new();
    if let Some(cwd) = resolve_tab_cwd(context, tab)
        .await
        .map_err(|(status, msg)| (status, "tab_lookup_failed", msg))?
    {
        roots.push(PathBuf::from(cwd));
    }
    match &tab.owner {
        TabOwner::Project(project_id) => {
            let store = Arc::clone(&context.store);
            let id = project_id.clone();
            let project = task::spawn_blocking(move || store.get_project(&id))
                .await
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "project_lookup_failed",
                        "Failed to look up terminal project.",
                    )
                })?
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "project_lookup_failed",
                        "Failed to look up terminal project.",
                    )
                })?;
            if let Some(record) =
                project.filter(|record| record.source_kind == ProjectSourceKind::Local)
            {
                let root = PathBuf::from(record.root_path);
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
        TabOwner::Scratch(session) => {
            if !roots.contains(&session.dir) {
                roots.push(session.dir.clone());
            }
        }
    }
    Ok(roots)
}

fn confine_file_to_roots(
    raw_path: &str,
    allowed_roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf, String), (StatusCode, &'static str)> {
    let canonical_target = canonicalize_regular_file(raw_path)?;
    let mut best_match: Option<(usize, PathBuf, PathBuf)> = None;
    for root in allowed_roots {
        let Ok(canonical_root) = fs::canonicalize(root) else {
            continue;
        };
        if let Ok(rel) = canonical_target.strip_prefix(&canonical_root) {
            let depth = canonical_root.components().count();
            if best_match
                .as_ref()
                .is_none_or(|(best_depth, _, _)| depth > *best_depth)
            {
                best_match = Some((depth, canonical_root, rel.to_path_buf()));
            }
        }
    }
    let Some((_, canonical_root, rel_path)) = best_match else {
        return Err((StatusCode::FORBIDDEN, SHARE_SCOPE_ERROR));
    };
    let filename = path_basename(&canonical_target).to_owned();
    Ok((canonical_root, rel_path, filename))
}

fn share_error_response(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (
        status,
        Json(ApiErrorResponse {
            code: String::from(code),
            message: String::from(message),
        }),
    )
        .into_response()
}

pub(crate) fn generate_token() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn prune_expired(grants: &mut HashMap<String, SharedFileGrant>, now: Instant) {
    grants.retain(|_, grant| now <= grant.expires_at);
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sanitize_share_filename(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\'))
        .collect();
    let bounded = truncate_keeping_extension(cleaned);
    if bounded.trim_matches([' ', '.']).is_empty() {
        String::from(FALLBACK_FILENAME)
    } else {
        bounded
    }
}

fn truncate_keeping_extension(mut name: String) -> String {
    if name.len() <= MAX_FILENAME_BYTES {
        return name;
    }
    let extension = name
        .rfind('.')
        .filter(|&dot| dot > 0 && name.len() - dot <= MAX_KEPT_EXTENSION_BYTES)
        .map(|dot| name.split_off(dot))
        .unwrap_or_default();
    let max_stem = MAX_FILENAME_BYTES.saturating_sub(extension.len());
    let mut end = max_stem.min(name.len());
    while end > 0 && !name.is_char_boundary(end) {
        end -= 1;
    }
    name.truncate(end);
    name.push_str(&extension);
    name
}
