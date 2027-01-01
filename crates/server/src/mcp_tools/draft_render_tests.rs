// SPDX-License-Identifier: AGPL-3.0-only

mod fixture;

use std::error::Error;
use std::sync::Arc;

use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{SubagentAttenuation, SubagentId};
use serde_json::{Value, json};

use crate::draft_renderer::{DraftHtmlRenderer, MAX_HTML_DRAFT_BYTES};

use super::{BoardTool, list_tools};
use fixture::{
    RawTextDraftPayload, RenderTestFixture, RenderedDraftPayload, StubDraftRenderer,
    assert_image_block, coding_principal, first_text, orch_principal, pm_principal, stub_png,
    tab_principal,
};

#[test]
fn board_get_draft_schema_exposes_closed_render_enums_and_no_arbitrary_dimensions()
-> Result<(), Box<dyn Error>> {
    let project_id = ProjectId::new("proj-schema");
    let tools = list_tools(&coding_principal(&project_id));
    let def = tools
        .iter()
        .find(|def| def.name == BoardTool::GetDraft.as_str())
        .ok_or("missing board_get_draft definition")?;
    let props = def
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or("missing schema properties")?;
    assert_eq!(
        props.get("layout"),
        Some(&json!({ "type": "string", "enum": ["desktop", "mobile"] }))
    );
    assert_eq!(
        props.get("theme"),
        Some(&json!({ "type": "string", "enum": ["dark", "light"] }))
    );
    assert_eq!(props.get("state"), Some(&json!({ "type": "string" })));
    assert!(!props.contains_key("width"));
    assert!(!props.contains_key("height"));
    assert!(!props.contains_key("raw"));
    Ok(())
}

#[tokio::test]
async fn pm_gets_raw_html_by_default_and_can_request_rendered_images() -> Result<(), Box<dyn Error>>
{
    let fx = RenderTestFixture::new("beamshift-pm-html-render")?;
    let html = b"<!doctype html><html><body><h1>PM Draft</h1></body></html>";
    let draft_id = fx.write_draft(fx.task_id, "drafts/screen.html", html)?;
    let pm = pm_principal(&fx.project_id);
    let stub = Arc::new(StubDraftRenderer::new(&["empty", "active"]));

    let raw_res = fx
        .call_get_draft(
            &pm,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": draft_id.as_i64() }),
        )
        .await?;
    assert_eq!(raw_res.is_error, None);
    assert_eq!(raw_res.content.len(), 1);
    let raw_payload: RawTextDraftPayload = serde_json::from_str(first_text(&raw_res)?)?;
    assert_eq!(raw_payload.id, draft_id.as_i64());
    assert_eq!(raw_payload.media_type, "text/html");
    assert_eq!(raw_payload.content, std::str::from_utf8(html)?);
    assert!(stub.calls().is_empty());

    let rendered_res = fx
        .call_get_draft(
            &pm,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({
                "draft_id": draft_id.as_i64(),
                "layout": "mobile",
                "theme": "light",
                "state": "empty"
            }),
        )
        .await?;
    assert_eq!(rendered_res.is_error, None);
    assert_eq!(rendered_res.content.len(), 2);
    let meta: RenderedDraftPayload = serde_json::from_str(first_text(&rendered_res)?)?;
    assert!(meta.rendered);
    assert_eq!(meta.media_type, "text/html");
    assert_eq!(meta.size_bytes, u64::try_from(html.len())?);
    assert_eq!(meta.available_layouts, vec!["desktop", "mobile"]);
    assert_eq!(meta.available_themes, vec!["dark", "light"]);
    assert_eq!(meta.available_states, vec!["empty", "active"]);
    assert_eq!(meta.renders.len(), 1);
    assert_eq!(meta.renders[0].layout, "mobile");
    assert_eq!(meta.renders[0].theme, "light");
    assert_eq!(meta.renders[0].state.as_deref(), Some("empty"));
    assert_eq!(meta.renders[0].width, 390);
    assert_eq!(meta.renders[0].height, 844);
    assert!(meta.renders[0].size_bytes > 0);
    assert_image_block(
        rendered_res.content.get(1),
        &stub_png(390, 844, "mobile:light:empty"),
    );

    let combined_err = fx
        .call_get_draft(
            &pm,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({
                "draft_id": draft_id.as_i64(),
                "layout": "desktop",
                "offset_bytes": 0
            }),
        )
        .await?;
    assert_eq!(combined_err.is_error, Some(true));
    assert!(first_text(&combined_err)?.contains("cannot be combined"));
    Ok(())
}

#[tokio::test]
async fn non_pm_and_subagent_principals_are_hard_blocked_from_raw_html()
-> Result<(), Box<dyn Error>> {
    let fx = RenderTestFixture::new("beamshift-blocked-html")?;
    let html = b"<!doctype html><html><body><h1>Secret CSS</h1></body></html>";
    let manual_draft = fx.write_draft(fx.task_id, "drafts/manual.html", html)?;
    let orch_draft = fx.write_draft(fx.orch_task_id, "drafts/orch.html", html)?;
    let disguised_txt = fx.write_draft(fx.task_id, "drafts/disguised.txt", html)?;
    let md_draft = fx.write_draft(fx.task_id, "drafts/notes.md", b"# Design Notes")?;

    let pm = pm_principal(&fx.project_id);
    let pm_subagent = pm.attenuate_for_subagent(
        String::from("jti-pm-sub"),
        SubagentId::new(10),
        "Reviewer Subagent",
        &SubagentAttenuation::default(),
    )?;
    let coding = coding_principal(&fx.project_id);
    let coding_subagent = coding.attenuate_for_subagent(
        String::from("jti-coding-sub"),
        SubagentId::new(11),
        "Implementer Subagent",
        &SubagentAttenuation::default(),
    )?;
    let manual_tab = tab_principal(&fx.project_id);
    let orch = orch_principal(&fx.project_id, fx.orch_task_id);

    for (actor, target_draft) in [
        (&coding, manual_draft),
        (&manual_tab, manual_draft),
        (&pm_subagent, manual_draft),
        (&coding_subagent, manual_draft),
        (&orch, orch_draft),
        (&coding, disguised_txt),
    ] {
        let stub = Arc::new(StubDraftRenderer::new(&["empty", "loading"]));
        let res = fx
            .call_get_draft(
                actor,
                Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
                json!({ "draft_id": target_draft.as_i64() }),
            )
            .await?;
        assert_eq!(res.is_error, None);
        assert_eq!(res.content.len(), 3);
        let meta_text = first_text(&res)?;
        assert!(!meta_text.contains("Secret CSS"));
        let meta: RenderedDraftPayload = serde_json::from_str(meta_text)?;
        assert_eq!(meta.id, target_draft.as_i64());
        assert_eq!(meta.media_type, "text/html");
        assert!(meta.rendered);
        assert_eq!(meta.renders.len(), 2);
        assert_eq!(meta.renders[0].layout, "desktop");
        assert_eq!(meta.renders[0].theme, "dark");
        assert_eq!(meta.renders[0].width, 1920);
        assert_eq!(meta.renders[0].height, 960);
        assert_eq!(meta.renders[1].layout, "mobile");
        assert_eq!(meta.renders[1].theme, "dark");
        assert_eq!(meta.renders[1].width, 390);
        assert_eq!(meta.renders[1].height, 844);
        assert_image_block(
            res.content.get(1),
            &stub_png(1920, 960, "desktop:dark:default"),
        );
        assert_image_block(
            res.content.get(2),
            &stub_png(390, 844, "mobile:dark:default"),
        );

        for pagination_args in [
            json!({ "draft_id": target_draft.as_i64(), "offset_bytes": 0 }),
            json!({ "draft_id": target_draft.as_i64(), "max_bytes": 100 }),
        ] {
            let err_res = fx
                .call_get_draft(
                    actor,
                    Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
                    pagination_args,
                )
                .await?;
            assert_eq!(err_res.is_error, Some(true));
            let err_text = first_text(&err_res)?;
            assert!(
                err_text.contains("offset_bytes and max_bytes are not allowed for HTML drafts")
            );
        }
    }

    let md_stub = Arc::new(StubDraftRenderer::new(&[]));
    let md_res = fx
        .call_get_draft(
            &coding,
            Arc::clone(&md_stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": md_draft.as_i64(), "offset_bytes": 0, "max_bytes": 64 }),
        )
        .await?;
    assert_eq!(md_res.is_error, None);
    let md_payload: RawTextDraftPayload = serde_json::from_str(first_text(&md_res)?)?;
    assert_eq!(md_payload.media_type, "text/markdown");
    assert_eq!(md_payload.content, "# Design Notes");
    Ok(())
}

#[tokio::test]
async fn board_get_draft_validates_render_enums_states_and_non_html_options()
-> Result<(), Box<dyn Error>> {
    let fx = RenderTestFixture::new("beamshift-render-validation")?;
    let html_id = fx.write_draft(fx.task_id, "drafts/app.html", b"<!doctype html><p>App</p>")?;
    let md_id = fx.write_draft(fx.task_id, "drafts/spec.md", b"# Spec")?;
    let coding = coding_principal(&fx.project_id);
    let stub = Arc::new(StubDraftRenderer::new(&["empty", "active"]));

    for (args, expected) in [
        (
            json!({ "draft_id": html_id.as_i64(), "layout": "tablet" }),
            "Layout must be one of: desktop, mobile.",
        ),
        (
            json!({ "draft_id": html_id.as_i64(), "theme": "sepia" }),
            "Theme must be one of: dark, light.",
        ),
        (
            json!({ "draft_id": html_id.as_i64(), "state": "   " }),
            "state cannot be blank",
        ),
        (
            json!({ "draft_id": html_id.as_i64(), "state": "missing" }),
            "Available states: empty, active.",
        ),
        (
            json!({ "draft_id": html_id.as_i64(), "width": 800 }),
            "unknown field `width`",
        ),
        (
            json!({ "draft_id": md_id.as_i64(), "layout": "desktop" }),
            "only supported for HTML drafts",
        ),
    ] {
        let res = fx
            .call_get_draft(
                &coding,
                Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
                args,
            )
            .await?;
        assert_eq!(res.is_error, Some(true));
        let msg = first_text(&res)?;
        assert!(msg.contains(expected), "expected '{expected}' in '{msg}'");
    }

    let single_desktop = fx
        .call_get_draft(
            &coding,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({
                "draft_id": html_id.as_i64(),
                "layout": "desktop",
                "theme": "light",
                "state": "active"
            }),
        )
        .await?;
    assert_eq!(single_desktop.is_error, None);
    assert_eq!(single_desktop.content.len(), 2);
    let meta: RenderedDraftPayload = serde_json::from_str(first_text(&single_desktop)?)?;
    assert_eq!(meta.renders.len(), 1);
    assert_eq!(meta.renders[0].layout, "desktop");
    assert_eq!(meta.renders[0].theme, "light");
    assert_eq!(meta.renders[0].state.as_deref(), Some("active"));
    assert_image_block(
        single_desktop.content.get(1),
        &stub_png(1920, 960, "desktop:light:active"),
    );
    Ok(())
}

#[tokio::test]
async fn board_get_draft_blocks_nul_and_comment_smuggled_html_while_preserving_svg()
-> Result<(), Box<dyn Error>> {
    let fx = RenderTestFixture::new("beamshift-html-sniff-hardening")?;
    let coding = coding_principal(&fx.project_id);

    let mut nul_smuggle = b"<html><body>Secret HTML</body></html>".to_vec();
    nul_smuggle.resize(128, b' ');
    nul_smuggle.push(0);
    nul_smuggle.extend_from_slice(b"tail");
    let nul_id = fx.write_draft(fx.task_id, "drafts/nul-smuggle.txt", &nul_smuggle)?;

    let stub = Arc::new(StubDraftRenderer::new(&[]));
    let nul_res = fx
        .call_get_draft(
            &coding,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": nul_id.as_i64(), "offset_bytes": 0, "max_bytes": 32 }),
        )
        .await?;
    assert_eq!(nul_res.is_error, None);
    let nul_text = first_text(&nul_res)?;
    assert!(!nul_text.contains("Secret HTML"));
    let nul_json: Value = serde_json::from_str(nul_text)?;
    assert_eq!(
        nul_json.get("reason").and_then(Value::as_str),
        Some("binary_not_inlineable")
    );

    let mut comment_smuggle = b"<!-- ".to_vec();
    comment_smuggle.extend(std::iter::repeat_n(b'x', 600));
    comment_smuggle.extend_from_slice(b" -->\n<section>Secret Fragment</section>");
    let comment_id = fx.write_draft(fx.task_id, "drafts/comment-smuggle.txt", &comment_smuggle)?;
    let comment_res = fx
        .call_get_draft(
            &coding,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": comment_id.as_i64() }),
        )
        .await?;
    assert_eq!(comment_res.is_error, None);
    let comment_meta: RenderedDraftPayload = serde_json::from_str(first_text(&comment_res)?)?;
    assert!(comment_meta.rendered);
    assert_eq!(comment_meta.media_type, "text/html");

    let svg_bytes =
        b"<?xml version=\"1.0\"?>\n<!DOCTYPE svg>\n<svg><style>rect{fill:red}</style></svg>";
    let svg_id = fx.write_draft(fx.task_id, "drafts/icon.svg", svg_bytes)?;
    let svg_res = fx
        .call_get_draft(
            &coding,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": svg_id.as_i64() }),
        )
        .await?;
    assert_eq!(svg_res.is_error, None);
    let svg_payload: RawTextDraftPayload = serde_json::from_str(first_text(&svg_res)?)?;
    assert_eq!(svg_payload.media_type, "image/svg+xml");
    assert_eq!(svg_payload.content, std::str::from_utf8(svg_bytes)?);
    Ok(())
}

#[tokio::test]
async fn board_get_draft_rejects_oversized_html_draft_before_rendering()
-> Result<(), Box<dyn Error>> {
    let fx = RenderTestFixture::new("beamshift-oversized-html")?;
    let coding = coding_principal(&fx.project_id);
    let oversized_len = usize::try_from(MAX_HTML_DRAFT_BYTES)? + 1;
    let mut oversized_html = b"<!doctype html><html><body>".to_vec();
    oversized_html.resize(oversized_len, b'a');
    let huge_id = fx.write_draft(fx.task_id, "drafts/huge.html", &oversized_html)?;

    let stub = Arc::new(StubDraftRenderer::new(&[]));
    let res = fx
        .call_get_draft(
            &coding,
            Arc::clone(&stub) as Arc<dyn DraftHtmlRenderer>,
            json!({ "draft_id": huge_id.as_i64() }),
        )
        .await?;
    assert_eq!(res.is_error, Some(true));
    assert!(first_text(&res)?.contains("exceeds the"));
    assert!(stub.calls().is_empty());
    Ok(())
}
