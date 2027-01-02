// SPDX-License-Identifier: AGPL-3.0-only

use crate::chat_role::ChatSurfaceRole;
use crate::markdown::{
    MarkdownFileScope, MdNode, decode_preview_relative_path, parse_markdown, safe_project_file_href,
};

const SAMPLE_AGY_CONV_ID: &str = "00000000-0000-4000-8000-000000000001";
const SAMPLE_ROOT_PNG: &str = "/root/.gemini/antigravity-cli/brain/00000000-0000-4000-8000-000000000001/scratch/capture/04-preview.png";
const SAMPLE_HOME_PNG: &str = "/home/user/.gemini/antigravity-cli/brain/00000000-0000-4000-8000-000000000001/scratch/capture/04-preview.png";

#[test]
fn resolves_agy_brain_markdown_autolink_and_inline_code_links() {
    let coding_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj 1",
        "/repo",
        None,
        Some(77),
    );
    let expected = format!(
        "/api/projects/proj%201/sessions/conversations/77/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
    );

    let md = format!(
        "Look at {SAMPLE_ROOT_PNG}, `{SAMPLE_ROOT_PNG}`, and [shot]({SAMPLE_ROOT_PNG}#preview)."
    );
    let nodes = parse_markdown(&md, coding_scope);
    assert_eq!(
        nodes,
        vec![MdNode::Paragraph(vec![
            MdNode::Text(String::from("Look at ")),
            MdNode::Link {
                href: Some(expected.clone()),
                children: vec![MdNode::Text(SAMPLE_ROOT_PNG.to_owned())],
            },
            MdNode::Text(String::from(", ")),
            MdNode::Link {
                href: Some(expected.clone()),
                children: vec![MdNode::Code(SAMPLE_ROOT_PNG.to_owned())],
            },
            MdNode::Text(String::from(", and ")),
            MdNode::Link {
                href: Some(format!("{expected}#preview")),
                children: vec![MdNode::Text(String::from("shot"))],
            },
            MdNode::Text(String::from(".")),
        ])]
    );

    let pm_scope =
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(12));
    assert_eq!(
        safe_project_file_href(SAMPLE_HOME_PNG, pm_scope),
        Some(format!(
            "/api/projects/proj-1/manager/conversations/12/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
        ))
    );

    let scratch_scope = MarkdownFileScope::scratch(9, "/tmp/beamshift-scratch/demo");
    let scratch_href = format!(
        "/api/scratch/conversations/9/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
    );
    assert_eq!(
        safe_project_file_href(SAMPLE_ROOT_PNG, scratch_scope),
        Some(scratch_href.clone())
    );
    assert_eq!(
        decode_preview_relative_path(&scratch_href, "04-preview.png"),
        "scratch/capture/04-preview.png"
    );
}

#[test]
fn decodes_agy_brain_relative_paths_containing_files_segment() {
    let href_one = format!(
        "/api/projects/proj-1/sessions/conversations/77/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/one/files/a.png"
    );
    let href_two = format!(
        "/api/projects/proj-1/sessions/conversations/77/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/two/files/a.png#zoom"
    );
    assert_eq!(
        decode_preview_relative_path(&href_one, "a.png"),
        "scratch/one/files/a.png"
    );
    assert_eq!(
        decode_preview_relative_path(&href_two, "a.png"),
        "scratch/two/files/a.png"
    );
    assert_eq!(
        decode_preview_relative_path("/api/projects/proj-1/files/docs/a.png", "a.png"),
        "docs/a.png"
    );
}

#[test]
fn rejects_system_generated_traversal_invalid_session_ids_and_missing_scope() {
    let coding_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo",
        None,
        Some(301),
    );

    let rejected_paths = [
        format!(
            "/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/.system_generated/logs/transcript.jsonl"
        ),
        format!(
            "/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/.system_generated/shot.png"
        ),
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/../secret.png"),
        format!("/root/.gemini/antigravity-cli/brain/../{SAMPLE_AGY_CONV_ID}/shot.png"),
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}\\shot.png"),
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/shot\n.png"),
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}"),
        String::from("/root/.gemini/antigravity-cli/brain/-bad-id/shot.png"),
        String::from("/root/.gemini/antigravity-cli/brain/bad.id/shot.png"),
        String::from("/root/.gemini/antigravity-cli/brain/bad id/shot.png"),
        format!(
            "/root/.gemini/antigravity-cli/brain/{}/shot.png",
            "a".repeat(257)
        ),
    ];

    for bad in rejected_paths {
        assert_eq!(
            safe_project_file_href(&bad, coding_scope),
            None,
            "expected None for {bad}"
        );
    }

    let missing_conv = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo",
        None,
        None,
    );
    let zero_conv =
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(0));
    let empty_project =
        MarkdownFileScope::for_chat(ChatSurfaceRole::CodingSession, "", "/repo", None, Some(301));
    let no_role = MarkdownFileScope::chat("proj-1", "/repo", None);

    for bad_scope in [
        missing_conv,
        zero_conv,
        empty_project,
        no_role,
        MarkdownFileScope::none(),
    ] {
        assert_eq!(safe_project_file_href(SAMPLE_ROOT_PNG, bad_scope), None);
    }
}
