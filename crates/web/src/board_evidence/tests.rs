// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{AuthorKindWire, TaskEvidenceKindWire, TaskEvidenceRecord};

use crate::api::board_evidence_content_url;
use crate::markdown::{MdNode, SoftBreakBehavior, parse_markdown_with_soft_breaks};

use super::resolve::{
    EvidenceModalTarget, EvidencePreviewKind, EvidenceScopeOwned, ResolvedLinkEvidence,
    append_download_query, classify_preview_kind, evidence_markdown_scope, is_markdown_file,
    resolve_file_evidence, resolve_link_evidence, should_offer_expand,
};

fn sample_record(kind: TaskEvidenceKindWire, reference: &str, summary: &str) -> TaskEvidenceRecord {
    TaskEvidenceRecord {
        id: 42,
        task_id: 7,
        kind,
        title: String::from("Verification artifact"),
        summary: summary.to_owned(),
        reference: reference.to_owned(),
        author_kind: AuthorKindWire::Agent,
        author_label: String::from("Agent"),
        created_at: 1_700_000_000,
        updated_at: 1_700_000_000,
        has_content: false,
        filename: None,
        size_bytes: None,
        is_image: false,
        mime_type: None,
    }
}

fn collect_link_hrefs(nodes: &[MdNode], out: &mut Vec<String>) {
    for node in nodes {
        match node {
            MdNode::Link { href, children } => {
                if let Some(url) = href {
                    out.push(url.clone());
                }
                collect_link_hrefs(children, out);
            }
            MdNode::Heading { children, .. }
            | MdNode::Paragraph(children)
            | MdNode::BlockQuote(children)
            | MdNode::Strong(children)
            | MdNode::Emphasis(children)
            | MdNode::Strikethrough(children) => collect_link_hrefs(children, out),
            MdNode::List { items, .. } => {
                for item in items {
                    collect_link_hrefs(item, out);
                }
            }
            MdNode::Table { head, rows } => {
                for cell in head {
                    collect_link_hrefs(cell, out);
                }
                for row in rows {
                    for cell in row {
                        collect_link_hrefs(cell, out);
                    }
                }
            }
            MdNode::CodeBlock { .. }
            | MdNode::Rule
            | MdNode::Text(_)
            | MdNode::PlainText(_)
            | MdNode::RawHtml(_)
            | MdNode::Code(_)
            | MdNode::InlineMath(_)
            | MdNode::DisplayMath(_)
            | MdNode::SoftBreak
            | MdNode::HardBreak => {}
        }
    }
}

#[test]
fn builds_stored_evidence_content_urls_with_encoding_and_download_flag() {
    assert_eq!(
        board_evidence_content_url("proj-1", 42, false),
        "/api/projects/proj-1/board/evidence/42/content"
    );
    assert_eq!(
        board_evidence_content_url("proj-1", 42, true),
        "/api/projects/proj-1/board/evidence/42/content?download=1"
    );
    assert_eq!(
        board_evidence_content_url("my proj/a", 9, true),
        "/api/projects/my%20proj%2Fa/board/evidence/9/content?download=1"
    );
}

#[test]
fn resolves_stored_snapshot_and_legacy_project_or_worktree_file_evidence() {
    let mut stored = sample_record(TaskEvidenceKindWire::File, "shots/desktop.png", "");
    stored.has_content = true;
    stored.filename = Some(String::from("desktop.png"));
    stored.size_bytes = Some(4096);
    stored.is_image = true;
    stored.mime_type = Some(String::from("image/png"));

    let resolved = resolve_file_evidence(&stored, "proj-a", "/repo", Some("wt-438"))
        .unwrap_or_else(|| unreachable!("stored file must resolve"));
    assert!(resolved.is_stored_snapshot);
    assert_eq!(
        resolved.inline_url,
        "/api/projects/proj-a/board/evidence/42/content"
    );
    assert_eq!(
        resolved.download_url,
        "/api/projects/proj-a/board/evidence/42/content?download=1"
    );
    assert_eq!(resolved.filename, "desktop.png");
    assert_eq!(resolved.preview_kind, EvidencePreviewKind::Image);
    assert_eq!(resolved.size_bytes, Some(4096));

    let legacy = sample_record(TaskEvidenceKindWire::File, "crates/web/src/lib.rs#L12", "");
    let wt_resolved = resolve_file_evidence(&legacy, "proj-a", "/repo", Some("wt-438"))
        .unwrap_or_else(|| unreachable!("worktree file must resolve"));
    assert!(!wt_resolved.is_stored_snapshot);
    assert_eq!(
        wt_resolved.inline_url,
        "/api/projects/proj-a/worktrees/wt-438/files/crates/web/src/lib.rs?inline=1#L12"
    );
    assert_eq!(
        wt_resolved.download_url,
        "/api/projects/proj-a/worktrees/wt-438/files/crates/web/src/lib.rs?download=1"
    );
    assert_eq!(wt_resolved.preview_kind, EvidencePreviewKind::Text);

    let root_resolved = resolve_file_evidence(
        &sample_record(TaskEvidenceKindWire::File, "/repo/docs/spec.md", ""),
        "proj-a",
        "/repo",
        None,
    )
    .unwrap_or_else(|| unreachable!("project root path must resolve"));
    assert_eq!(
        root_resolved.inline_url,
        "/api/projects/proj-a/files/docs/spec.md?inline=1"
    );
    assert!(root_resolved.is_markdown);

    let vm_resolved = resolve_file_evidence(
        &sample_record(TaskEvidenceKindWire::File, "/project/out/report.html", ""),
        "proj-a",
        "/repo",
        None,
    )
    .unwrap_or_else(|| unreachable!("vm mount path must resolve"));
    assert_eq!(
        vm_resolved.inline_url,
        "/api/projects/proj-a/files/out/report.html"
    );
    assert_eq!(
        vm_resolved.preview_kind,
        EvidencePreviewKind::SandboxedFrame
    );

    assert_eq!(
        resolve_file_evidence(
            &sample_record(TaskEvidenceKindWire::File, "../etc/passwd", ""),
            "proj-a",
            "/repo",
            None,
        ),
        None
    );
}

#[test]
fn classifies_preview_kinds_and_markdown_accurately() {
    assert_eq!(
        classify_preview_kind(true, Some("image/png"), "shot.png"),
        EvidencePreviewKind::Image
    );
    assert_eq!(
        classify_preview_kind(false, Some("text/html"), "spoofed.png"),
        EvidencePreviewKind::SandboxedFrame
    );
    assert_eq!(
        classify_preview_kind(false, Some("image/svg+xml"), "diagram.svg"),
        EvidencePreviewKind::SandboxedFrame
    );
    assert_eq!(
        classify_preview_kind(false, Some("application/pdf"), "spec.pdf"),
        EvidencePreviewKind::PdfFrame
    );
    assert_eq!(
        classify_preview_kind(false, Some("application/json"), "out.json"),
        EvidencePreviewKind::Text
    );
    assert_eq!(
        classify_preview_kind(false, None, "changes.diff"),
        EvidencePreviewKind::Text
    );
    assert_eq!(
        classify_preview_kind(false, Some("application/octet-stream"), "archive.tar.gz"),
        EvidencePreviewKind::Binary
    );
    assert!(is_markdown_file(Some("text/markdown"), "notes.txt"));
    assert!(is_markdown_file(None, "README.md"));
    assert!(!is_markdown_file(Some("text/plain"), "build.log"));
    assert_eq!(
        append_download_query("/api/projects/p/files/a.txt?v=1#L3"),
        "/api/projects/p/files/a.txt?v=1&download=1"
    );
}

#[test]
fn line_suffixed_references_keep_their_file_type_and_location_when_opened_inline() {
    for (reference, fragment) in [
        ("crates/web/src/lib.rs:42", "L42"),
        ("crates/web/src/lib.rs:42:10", "L42C10"),
        ("file:///repo/crates/web/src/lib.rs:42", "L42"),
    ] {
        let resolved = resolve_file_evidence(
            &sample_record(TaskEvidenceKindWire::File, reference, ""),
            "proj-a",
            "/repo",
            None,
        )
        .unwrap_or_else(|| unreachable!("{reference} must resolve"));
        assert_eq!(resolved.filename, "lib.rs", "{reference}");
        assert_eq!(resolved.preview_kind, EvidencePreviewKind::Text);
        assert_eq!(
            resolved.inline_url,
            format!("/api/projects/proj-a/files/crates/web/src/lib.rs?inline=1#{fragment}")
        );
        assert_eq!(
            resolved.download_url,
            "/api/projects/proj-a/files/crates/web/src/lib.rs?download=1"
        );
    }
}

#[test]
fn live_pdf_references_are_not_previewed_until_the_server_has_sniffed_a_snapshot() {
    let live = sample_record(TaskEvidenceKindWire::File, "docs/spec.pdf", "");
    let mut stored = live.clone();
    stored.has_content = true;
    stored.filename = Some(String::from("spec.pdf"));
    stored.mime_type = Some(String::from("application/pdf"));

    let previewable = |record: &TaskEvidenceRecord| {
        resolve_file_evidence(record, "proj-a", "/repo", None)
            .map(|resolved| (resolved.preview_kind, resolved.supports_in_app_preview()))
    };
    assert_eq!(
        previewable(&live),
        Some((EvidencePreviewKind::PdfFrame, false))
    );
    assert_eq!(
        previewable(&stored),
        Some((EvidencePreviewKind::PdfFrame, true))
    );
}

#[test]
fn resolves_link_command_note_affordances_and_summary_markdown() {
    assert_eq!(
        resolve_link_evidence("https://example.com/pr/438", "proj-a", "/repo", None),
        ResolvedLinkEvidence::External(String::from("https://example.com/pr/438"))
    );
    assert_eq!(
        resolve_link_evidence("javascript:alert(1)", "proj-a", "/repo", None),
        ResolvedLinkEvidence::Plain
    );
    assert!(matches!(
        resolve_link_evidence("file:///repo/shots/view.png", "proj-a", "/repo", None),
        ResolvedLinkEvidence::ProjectFile(ref file)
            if file.inline_url == "/api/projects/proj-a/files/shots/view.png"
                && file.preview_kind == EvidencePreviewKind::Image
    ));

    let short_cmd = sample_record(TaskEvidenceKindWire::Command, "cargo test", "");
    assert!(!should_offer_expand(&short_cmd));

    let long_cmd = sample_record(
        TaskEvidenceKindWire::Command,
        "cargo test --locked -p beamshift-server --bin beamshift board_evidence_api -- --nocapture",
        "All checks passed.",
    );
    assert!(should_offer_expand(&long_cmd));

    let multiline_note = sample_record(TaskEvidenceKindWire::Note, "", "Line 1\nLine 2");
    assert!(should_offer_expand(&multiline_note));

    let scope = evidence_markdown_scope("proj-a", "/repo", Some("wt-438"));
    let nodes = parse_markdown_with_soft_breaks(
        "See https://example.com/ci and `crates/web/src/board_evidence.rs` for details.",
        scope,
        SoftBreakBehavior::Space,
    );
    let mut hrefs = Vec::new();
    collect_link_hrefs(&nodes, &mut hrefs);
    assert!(hrefs.contains(&String::from("https://example.com/ci")));
    assert!(hrefs.contains(&String::from(
        "/api/projects/proj-a/worktrees/wt-438/files/crates/web/src/board_evidence.rs"
    )));
}

#[test]
fn constructs_file_and_detail_modal_targets() {
    let scope = EvidenceScopeOwned {
        project_id: String::from("proj-a"),
        project_root: String::from("/repo"),
        worktree_id: Some(String::from("wt-438")),
    };
    let target = EvidenceModalTarget::Detail {
        kind: TaskEvidenceKindWire::Command,
        title: String::from("Clippy run"),
        summary: String::from("Zero warnings."),
        reference: String::from("cargo clippy -- -D warnings"),
        scope,
    };
    assert!(matches!(target, EvidenceModalTarget::Detail { .. }));
}
