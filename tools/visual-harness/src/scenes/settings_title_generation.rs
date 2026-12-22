// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{HostCommandSnapshotRecord, TitleGenerationSettingsResponse};
use serde_json::{Value, json};

use crate::error::HarnessResult;
use crate::measure::check_popover_visible_and_hittable;
use crate::receipt::{MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    base_shell_fixtures, default_catalog, default_dashboard_snapshot, settings_access_fixtures,
    standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "settings-title-generation",
    purpose: "Verify Settings > Harnesses > Title generation harness and model dropdown popovers render unclipped and hittable above sibling rows.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/settings_title_generation.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let mut fixtures = base_shell_fixtures(&HostCommandSnapshotRecord::default(), &[])?;
    fixtures.extend(settings_access_fixtures()?);

    let dashboard = default_dashboard_snapshot();
    fixtures.push(ResponseFixture::get_json(
        "dashboard.snapshot",
        "/api/dashboard",
        FixturePolicy::Repeat,
        &dashboard,
    )?);
    fixtures.push(ResponseFixture::held_ws("dashboard.ws", "/ws/dashboard"));

    let catalog = default_catalog()?;
    fixtures.push(ResponseFixture::get_json(
        "title_gen.catalog",
        "/api/manager/catalog",
        FixturePolicy::Repeat,
        &catalog,
    )?);

    let initial_title = TitleGenerationSettingsResponse { target: None };
    fixtures.push(ResponseFixture::get_json(
        "title_gen.get",
        "/api/settings/title-generation",
        FixturePolicy::Repeat,
        &initial_title,
    )?);

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

async fn open_picker_and_capture(
    ctx: &mut SceneRunContext<'_>,
    trigger_index: usize,
    checkpoint: &str,
    predicate: &str,
) -> HarnessResult<()> {
    ctx.page
        .click_selector_at_index("button.bs-settings-picker-trigger", 2, trigger_index)
        .await?;

    ctx.page
        .wait_for_condition(
            &format!("{checkpoint} popover menu rendered"),
            "document.querySelectorAll('.bs-settings-popover[role=\"menu\"] button[role=\"menuitem\"]').length >= 2",
            Duration::from_secs(10),
        )
        .await?;

    let trigger_state = ctx
        .page
        .eval_json(&format!(
            r"(() => {{
                const triggers = Array.from(document.querySelectorAll('button.bs-settings-picker-trigger'));
                return {{
                    count: triggers.length,
                    expanded: triggers[{trigger_index}] ? triggers[{trigger_index}].getAttribute('aria-expanded') : null
                }};
            }})()"
        ))
        .await?;
    let count = trigger_state
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let expanded = trigger_state
        .get("expanded")
        .and_then(Value::as_str)
        .unwrap_or("");
    ctx.check(MeasurementRecord {
        predicate: format!(
            "{checkpoint}: exactly 2 picker triggers exist and opened trigger has aria-expanded=\"true\""
        ),
        passed: count == 2 && expanded == "true",
        actual: json!({ "triggerIndex": trigger_index, "count": count, "ariaExpanded": expanded }),
        diagnostic: false,
    });

    let check_rec = check_popover_visible_and_hittable(
        ctx.page,
        predicate,
        ".bs-settings-popover[role=\"menu\"]",
        "button[role=\"menuitem\"]",
        ctx.variant.width,
        ctx.variant.height,
    )
    .await?;
    ctx.check(check_rec);
    ctx.capture(checkpoint, None).await?;

    ctx.page
        .click_selector_at_index("button.bs-settings-picker-trigger", 2, trigger_index)
        .await?;
    ctx.page
        .wait_for_condition(
            "settings popover closed",
            "document.querySelectorAll('.bs-settings-popover[role=\"menu\"]').length === 0",
            Duration::from_secs(10),
        )
        .await
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        ctx.page.navigate(&ctx.url("/")).await?;

        ctx.page
            .wait_for_condition(
                "settings corner button ready",
                "Boolean(document.querySelector('button.settings-corner-btn'))",
                Duration::from_secs(15),
            )
            .await?;

        ctx.page
            .click_selector("button.settings-corner-btn")
            .await?;

        ctx.page
            .wait_for_condition(
                "settings modal dialog open",
                "Boolean(document.querySelector('aside[role=\"dialog\"][aria-label=\"Settings\"]'))",
                Duration::from_secs(10),
            )
            .await?;

        ctx.page
            .click_by_selector_and_text(
                "aside[role=\"dialog\"][aria-label=\"Settings\"] [aria-label=\"Settings sections\"] button",
                "Harnesses",
            )
            .await?;

        ctx.page
            .wait_for_condition(
                "Title generation section loaded",
                r#"(() => {
                    const text = (document.body && document.body.textContent) || '';
                    const radios = document.querySelectorAll('div[role="radiogroup"][aria-label="Title generation model source"] button[role="radio"]');
                    return text.includes('Title generation') && radios.length === 2;
                })()"#,
                Duration::from_secs(10),
            )
            .await?;

        ctx.page
            .click_by_selector_and_text(
                "div[role=\"radiogroup\"][aria-label=\"Title generation model source\"] button[role=\"radio\"]",
                "Specific model",
            )
            .await?;

        ctx.page
            .wait_for_condition(
                "Harness and Model picker triggers visible",
                "document.querySelectorAll('button.bs-settings-picker-trigger').length === 2",
                Duration::from_secs(10),
            )
            .await?;

        open_picker_and_capture(
            ctx,
            0,
            "harness-menu-open",
            "Harness dropdown popover has positive height, lies inside viewport, is unclipped by ancestors, and every menuitem hit-tests across center and inset corners",
        )
        .await?;

        open_picker_and_capture(
            ctx,
            1,
            "model-menu-open",
            "Model dropdown popover has positive height, lies inside viewport, is unclipped by ancestors, and every menuitem hit-tests across center and inset corners",
        )
        .await?;

        Ok(())
    })
}
