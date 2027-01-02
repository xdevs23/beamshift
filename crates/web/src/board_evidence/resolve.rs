// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    TaskEvidenceKindWire, TaskEvidenceRecord, is_safe_inline_image, is_text_preview_file_name,
};

use crate::api::board_evidence_content_url;
use crate::links::{LinkTarget, is_safe_http_url};
use crate::markdown::{MarkdownFileScope, safe_project_file_href, split_file_location};

const EXPAND_REFERENCE_CHAR_THRESHOLD: usize = 72;
const EXPAND_SUMMARY_CHAR_THRESHOLD: usize = 220;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvidencePreviewKind {
    Image,
    SandboxedFrame,
    PdfFrame,
    Text,
    Binary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedFileEvidence {
    pub(crate) inline_url: String,
    pub(crate) download_url: String,
    pub(crate) filename: String,
    pub(crate) preview_kind: EvidencePreviewKind,
    pub(crate) is_markdown: bool,
    pub(crate) size_bytes: Option<u64>,
    pub(crate) mime_type: Option<String>,
    pub(crate) is_stored_snapshot: bool,
}

impl ResolvedFileEvidence {
    #[must_use]
    pub(crate) const fn supports_in_app_preview(&self) -> bool {
        match self.preview_kind {
            EvidencePreviewKind::Image
            | EvidencePreviewKind::SandboxedFrame
            | EvidencePreviewKind::Text => true,
            EvidencePreviewKind::PdfFrame => self.is_stored_snapshot,
            EvidencePreviewKind::Binary => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolvedLinkEvidence {
    External(String),
    ProjectFile(ResolvedFileEvidence),
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvidenceScopeOwned {
    pub(crate) project_id: String,
    pub(crate) project_root: String,
    pub(crate) worktree_id: Option<String>,
}

impl EvidenceScopeOwned {
    #[must_use]
    pub(crate) fn as_markdown_scope(&self) -> MarkdownFileScope<'_> {
        evidence_markdown_scope(
            &self.project_id,
            &self.project_root,
            self.worktree_id.as_deref(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EvidenceModalTarget {
    File {
        title: String,
        summary: String,
        reference: String,
        resolved: ResolvedFileEvidence,
        scope: EvidenceScopeOwned,
    },
    Detail {
        kind: TaskEvidenceKindWire,
        title: String,
        summary: String,
        reference: String,
        scope: EvidenceScopeOwned,
    },
}

#[must_use]
pub(crate) fn evidence_markdown_scope<'a>(
    project_id: &'a str,
    project_root: &'a str,
    worktree_id: Option<&'a str>,
) -> MarkdownFileScope<'a> {
    MarkdownFileScope {
        project_id,
        project_root,
        worktree_id: worktree_id.filter(|id| !id.is_empty()),
        role: None,
        conversation_id: None,
        allow_vm_mount: true,
    }
}

#[must_use]
pub(crate) fn resolve_file_evidence(
    item: &TaskEvidenceRecord,
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
) -> Option<ResolvedFileEvidence> {
    if item.has_content && !project_id.is_empty() {
        let filename = item
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(|| basename_of(&item.reference), str::to_owned);
        let mime_type = item.mime_type.clone();
        let preview_kind = classify_preview_kind(item.is_image, mime_type.as_deref(), &filename);
        let is_markdown = is_markdown_file(mime_type.as_deref(), &filename);
        return Some(ResolvedFileEvidence {
            inline_url: board_evidence_content_url(project_id, item.id, false),
            download_url: board_evidence_content_url(project_id, item.id, true),
            filename,
            preview_kind,
            is_markdown,
            size_bytes: item.size_bytes,
            mime_type,
            is_stored_snapshot: true,
        });
    }

    let reference = item.reference.trim();
    if reference.is_empty() {
        return None;
    }
    resolve_project_file_reference(reference, project_id, project_root, worktree_id)
}

#[must_use]
pub(crate) fn resolve_link_evidence(
    reference: &str,
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
) -> ResolvedLinkEvidence {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return ResolvedLinkEvidence::Plain;
    }
    if is_safe_http_url(trimmed) {
        return ResolvedLinkEvidence::External(trimmed.to_owned());
    }
    if let Some(resolved) =
        resolve_project_file_reference(trimmed, project_id, project_root, worktree_id)
    {
        return ResolvedLinkEvidence::ProjectFile(resolved);
    }
    ResolvedLinkEvidence::Plain
}

#[must_use]
pub(crate) fn resolve_project_file_reference(
    reference: &str,
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
) -> Option<ResolvedFileEvidence> {
    if project_id.is_empty() {
        return None;
    }
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scope = evidence_markdown_scope(project_id, project_root, worktree_id);
    let candidate_path = match LinkTarget::parse_uri(trimmed) {
        Some(LinkTarget::ExternalUrl(_)) => return None,
        Some(LinkTarget::LocalFile { path, fragment }) => match fragment {
            Some(frag) => format!("{path}#{frag}"),
            None => path,
        },
        None => trimmed.to_owned(),
    };

    let file_url = safe_project_file_href(&candidate_path, scope)?;
    let download_url = append_download_query(&file_url);
    let (path, _) = split_file_location(&candidate_path);
    let filename = basename_of(path);
    let preview_kind = classify_preview_kind(false, None, &filename);
    let inline_url = if preview_kind == EvidencePreviewKind::Text {
        append_inline_query(&file_url)
    } else {
        file_url
    };
    let is_markdown = is_markdown_file(None, &filename);
    Some(ResolvedFileEvidence {
        inline_url,
        download_url,
        filename,
        preview_kind,
        is_markdown,
        size_bytes: None,
        mime_type: None,
        is_stored_snapshot: false,
    })
}

#[must_use]
pub(crate) fn classify_preview_kind(
    is_image: bool,
    mime_type: Option<&str>,
    filename: &str,
) -> EvidencePreviewKind {
    if is_image {
        return EvidencePreviewKind::Image;
    }
    if let Some(mime) = mime_type.map(str::trim).filter(|value| !value.is_empty()) {
        if is_safe_inline_image(mime) {
            return EvidencePreviewKind::Image;
        }
        let lower = mime.to_ascii_lowercase();
        let essence = lower.split(';').next().unwrap_or("").trim();
        if essence == "text/html" || essence == "image/svg+xml" {
            return EvidencePreviewKind::SandboxedFrame;
        }
        if essence == "application/pdf" {
            return EvidencePreviewKind::PdfFrame;
        }
        if essence.starts_with("text/") || essence == "application/json" {
            return EvidencePreviewKind::Text;
        }
        if essence == "application/octet-stream" {
            return EvidencePreviewKind::Binary;
        }
    }
    classify_preview_kind_from_extension(filename)
}

fn classify_preview_kind_from_extension(filename: &str) -> EvidencePreviewKind {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "avif") => EvidencePreviewKind::Image,
        Some("html" | "htm" | "svg") => EvidencePreviewKind::SandboxedFrame,
        Some("pdf") => EvidencePreviewKind::PdfFrame,
        _ if is_text_preview_file_name(filename) => EvidencePreviewKind::Text,
        _ => EvidencePreviewKind::Binary,
    }
}

#[must_use]
pub(crate) fn is_markdown_file(mime_type: Option<&str>, filename: &str) -> bool {
    if let Some(mime) = mime_type
        && mime.trim().eq_ignore_ascii_case("text/markdown")
    {
        return true;
    }
    let ext = filename
        .rsplit_once('.')
        .map(|(_, suffix)| suffix.to_ascii_lowercase());
    matches!(ext.as_deref(), Some("md" | "markdown"))
}

#[must_use]
pub(crate) fn append_download_query(url: &str) -> String {
    let (base, _) = split_url_fragment(url);
    append_query_flag(base, "download")
}

#[must_use]
pub(crate) fn append_inline_query(url: &str) -> String {
    let (base, fragment) = split_url_fragment(url);
    let with_query = append_query_flag(base, "inline");
    match fragment {
        Some(fragment) => format!("{with_query}#{fragment}"),
        None => with_query,
    }
}

fn split_url_fragment(url: &str) -> (&str, Option<&str>) {
    url.split_once('#')
        .map_or((url, None), |(base, fragment)| (base, Some(fragment)))
}

fn append_query_flag(base: &str, flag: &str) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}{flag}=1")
}

#[must_use]
pub(crate) fn basename_of(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    let without_frag = trimmed.split_once('#').map_or(trimmed, |(left, _)| left);
    let candidate = without_frag
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .unwrap_or("evidence");
    candidate.to_owned()
}

#[must_use]
pub(crate) fn should_offer_expand(item: &TaskEvidenceRecord) -> bool {
    if !matches!(
        item.kind,
        TaskEvidenceKindWire::Command | TaskEvidenceKindWire::Note
    ) {
        return false;
    }
    let reference = item.reference.trim();
    let summary = item.summary.trim();
    if reference.contains('\n') || reference.chars().count() > EXPAND_REFERENCE_CHAR_THRESHOLD {
        return true;
    }
    if summary.contains('\n') || summary.chars().count() > EXPAND_SUMMARY_CHAR_THRESHOLD {
        return true;
    }
    !reference.is_empty() && !summary.is_empty()
}
