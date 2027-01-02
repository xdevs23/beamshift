// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerToolKind;

use crate::chat_role::ChatSurfaceRole;
use crate::manager::chain_summary::{ChainDisplayItem, CollapsibleTool, CollapsibleToolKind};
use crate::manager::tool_view::{
    ReadFileImagePreview, ToolExecution, ToolRunStatus, resolve_read_file_image_preview,
};
use crate::markdown::MarkdownFileScope;

use super::{
    CollapsedImageThumbItem, CollapsedImageThumbs, build_collapsed_image_thumbs,
    collect_chain_image_previews,
};

const SAMPLE_AGY_CONV_ID: &str = "00000000-0000-4000-8000-000000000001";
const SAMPLE_ROOT_PNG: &str = "/root/.gemini/antigravity-cli/brain/00000000-0000-4000-8000-000000000001/scratch/capture/04-preview.png";
const SAMPLE_HOME_PNG: &str = "/home/user/.gemini/antigravity-cli/brain/00000000-0000-4000-8000-000000000001/scratch/capture/04-preview.png";

fn agy_read_tool(block_id: i64, path: &str) -> ToolExecution {
    ToolExecution {
        block_id,
        call_id: String::new(),
        kind: ManagerToolKind::FileRead,
        name: String::from("read_file"),
        label: path.to_owned(),
        summary: path.to_owned(),
        input: format!(r#"{{"Path":"{path}"}}"#),
        output: Some(String::from("Showing binary file of type image/png")),
        status: ToolRunStatus::Done,
        task_id: None,
        draft_id: None,
        draft_kind: None,
        draft_path: None,
        status_label: None,
        description: None,
        quotes: Vec::new(),
    }
}

fn agy_read_item(block_id: i64, path: &str) -> ChainDisplayItem {
    ChainDisplayItem::Tool(Box::new(CollapsibleTool {
        kind: CollapsibleToolKind::FileRead,
        tool: agy_read_tool(block_id, path),
    }))
}

#[test]
fn resolves_agy_brain_read_file_image_previews_across_all_chat_scopes() {
    let coding_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo/.worktrees/wt-1",
        Some("wt-1"),
        Some(301),
    );
    let pm_scope =
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(12));
    let scratch_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::ScratchSession,
        "",
        "/tmp/beamshift-scratch/lab",
        None,
        Some(401),
    );

    let root_tool = agy_read_tool(1, SAMPLE_ROOT_PNG);
    assert_eq!(
        resolve_read_file_image_preview(&root_tool, coding_scope),
        Some(ReadFileImagePreview {
            href: format!(
                "/api/projects/proj-1/sessions/conversations/301/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        })
    );
    assert_eq!(
        resolve_read_file_image_preview(&root_tool, pm_scope),
        Some(ReadFileImagePreview {
            href: format!(
                "/api/projects/proj-1/manager/conversations/12/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        })
    );
    assert_eq!(
        resolve_read_file_image_preview(&root_tool, scratch_scope),
        Some(ReadFileImagePreview {
            href: format!(
                "/api/scratch/conversations/401/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        })
    );

    let home_tool = agy_read_tool(2, SAMPLE_HOME_PNG);
    assert_eq!(
        resolve_read_file_image_preview(&home_tool, coding_scope),
        Some(ReadFileImagePreview {
            href: format!(
                "/api/projects/proj-1/sessions/conversations/301/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        })
    );

    let sysgen_tool = agy_read_tool(
        3,
        &format!(
            "/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/.system_generated/shot.png"
        ),
    );
    assert_eq!(
        resolve_read_file_image_preview(&sysgen_tool, coding_scope),
        None
    );

    let missing_conv_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo",
        None,
        None,
    );
    assert_eq!(
        resolve_read_file_image_preview(&root_tool, missing_conv_scope),
        None
    );
}

#[test]
fn collects_and_disambiguates_agy_brain_chain_image_previews_across_scopes() {
    let shot_b = format!(
        "/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/capture-b/04-preview.png"
    );
    let rejected_sysgen = format!(
        "/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/.system_generated/shot.png"
    );
    let rejected_traversal =
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/../escape.png");

    let items = vec![
        agy_read_item(1, SAMPLE_ROOT_PNG),
        agy_read_item(2, &shot_b),
        agy_read_item(3, &rejected_sysgen),
        agy_read_item(4, &rejected_traversal),
    ];

    let coding_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo",
        None,
        Some(55),
    );
    let coding_previews = collect_chain_image_previews(&items, coding_scope);
    assert_eq!(
        coding_previews,
        vec![
            ReadFileImagePreview {
                href: format!(
                    "/api/projects/proj-1/sessions/conversations/55/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
                ),
                alt: String::from("04-preview.png"),
            },
            ReadFileImagePreview {
                href: format!(
                    "/api/projects/proj-1/sessions/conversations/55/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture-b/04-preview.png"
                ),
                alt: String::from("04-preview.png"),
            },
        ]
    );
    assert_eq!(
        build_collapsed_image_thumbs(&coding_previews, &HashSet::new()),
        Some(CollapsedImageThumbs {
            visible: vec![
                CollapsedImageThumbItem {
                    href: coding_previews[0].href.clone(),
                    title: String::from("capture/04-preview.png"),
                },
                CollapsedImageThumbItem {
                    href: coding_previews[1].href.clone(),
                    title: String::from("capture-b/04-preview.png"),
                },
            ],
            overflow_count: 0,
            overflow_tooltip: String::new(),
        })
    );

    let pm_scope =
        MarkdownFileScope::for_chat(ChatSurfaceRole::Manager, "proj-1", "/repo", None, Some(12));
    let pm_previews = collect_chain_image_previews(&items[..1], pm_scope);
    assert_eq!(
        pm_previews,
        vec![ReadFileImagePreview {
            href: format!(
                "/api/projects/proj-1/manager/conversations/12/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        }]
    );

    let scratch_scope = MarkdownFileScope::scratch(88, "/tmp/beamshift-scratch/lab");
    let scratch_previews = collect_chain_image_previews(&items[..1], scratch_scope);
    assert_eq!(
        scratch_previews,
        vec![ReadFileImagePreview {
            href: format!(
                "/api/scratch/conversations/88/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/capture/04-preview.png"
            ),
            alt: String::from("04-preview.png"),
        }]
    );
}

#[test]
fn disambiguates_agy_brain_chain_thumbs_whose_relative_paths_contain_files() {
    let shot_one =
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/one/files/a.png");
    let shot_two =
        format!("/root/.gemini/antigravity-cli/brain/{SAMPLE_AGY_CONV_ID}/scratch/two/files/a.png");
    let items = vec![agy_read_item(1, &shot_one), agy_read_item(2, &shot_two)];
    let coding_scope = MarkdownFileScope::for_chat(
        ChatSurfaceRole::CodingSession,
        "proj-1",
        "/repo",
        None,
        Some(55),
    );
    let previews = collect_chain_image_previews(&items, coding_scope);
    assert_eq!(
        build_collapsed_image_thumbs(&previews, &HashSet::new()),
        Some(CollapsedImageThumbs {
            visible: vec![
                CollapsedImageThumbItem {
                    href: previews[0].href.clone(),
                    title: String::from("one/files/a.png"),
                },
                CollapsedImageThumbItem {
                    href: previews[1].href.clone(),
                    title: String::from("two/files/a.png"),
                },
            ],
            overflow_count: 0,
            overflow_tooltip: String::new(),
        })
    );
}
