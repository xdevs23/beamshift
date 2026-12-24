// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::time::Duration;

use beamshift_contracts::{
    AgentSessionStatusWire, HostCommandRecord, HostCommandSnapshotRecord, HostCommandStatusWire,
    SupervisionAgentDto, SupervisionAgentKindWire, SupervisionResponse, SupervisionSubagentDto,
};
use serde_json::{Value, json};

use crate::error::{HarnessError, HarnessResult};
use crate::measure::{boxes_of, check_no_horizontal_clipping, check_no_overlap};
use crate::receipt::{FIXED_CLOCK_START_MS, MeasurementRecord, PROJECTION_VERSION, VariantConfig};
use crate::runner::SceneRunContext;
use crate::scenes::shell::{
    PROJECT_ID, PROJECT_NAME, base_shell_fixtures, harness_id, project_stage_fixtures,
    standard_variants,
};
use crate::scenes::{SceneDefinition, SceneFuture};
use crate::server::{FixturePolicy, FixtureSet, ResponseFixture};

pub const SCENE: SceneDefinition = SceneDefinition {
    name: "supervision-stage",
    purpose: "Verify Supervision displays active Manager and Coding agents, nested running subagents (depths 0-2), pending host approval card, and accurate All/Active filter counts without overlap or clipping.",
    projection_version: PROJECTION_VERSION,
    source_files: &[
        "tools/visual-harness/src/scenes/supervision_stage.rs",
        "tools/visual-harness/src/scenes/shell.rs",
    ],
    variants: standard_variants,
    fixtures: build_fixtures,
    run: run_scene,
};

fn build_supervision_snapshot() -> HarnessResult<SupervisionResponse> {
    let agy = harness_id("agy")?;
    let cc = harness_id("cc")?;
    let codex = harness_id("codex")?;
    Ok(SupervisionResponse {
        agents: vec![
            SupervisionAgentDto {
                conversation_id: 201,
                project_id: Some(String::from(PROJECT_ID)),
                project_name: String::from(PROJECT_NAME),
                scratch: None,
                kind: SupervisionAgentKindWire::Manager,
                title: Some(String::from("Visual harness rollout")),
                harness: Some(agy.clone()),
                model: Some(String::from("gemini-neon")),
                worktree_branch: None,
                status: AgentSessionStatusWire::Running,
                updated_at: FIXED_CLOCK_START_MS - 12_000,
                running_subagents: vec![
                    SupervisionSubagentDto {
                        id: 11,
                        parent_subagent_id: None,
                        depth: 0,
                        role: String::from("rust-visual-harness-builder"),
                        harness: agy.clone(),
                        model: String::from("gemini-neon"),
                        started_at: FIXED_CLOCK_START_MS - 180_000,
                        latest_activity: Some(String::from("Compiling pure-Rust CDP runner")),
                    },
                    SupervisionSubagentDto {
                        id: 12,
                        parent_subagent_id: Some(11),
                        depth: 1,
                        role: String::from("reviewer-correctness"),
                        harness: cc,
                        model: String::from("claude-opus-5-5"),
                        started_at: FIXED_CLOCK_START_MS - 90_000,
                        latest_activity: Some(String::from("Auditing diff coloring edge cases")),
                    },
                    SupervisionSubagentDto {
                        id: 13,
                        parent_subagent_id: Some(12),
                        depth: 2,
                        role: String::from("fixture-verifier"),
                        harness: agy,
                        model: String::from("gemini-helium"),
                        started_at: FIXED_CLOCK_START_MS - 30_000,
                        latest_activity: Some(String::from("Checking contract DTO serialization")),
                    },
                ],
            },
            SupervisionAgentDto {
                conversation_id: 202,
                project_id: Some(String::from(PROJECT_ID)),
                project_name: String::from(PROJECT_NAME),
                scratch: None,
                kind: SupervisionAgentKindWire::Coding,
                title: Some(String::from("Popover clipping fix")),
                harness: Some(codex),
                model: Some(String::from("gpt-5-codex")),
                worktree_branch: Some(String::from("fix/rim-row-popover")),
                status: AgentSessionStatusWire::Running,
                updated_at: FIXED_CLOCK_START_MS - 8_000,
                running_subagents: Vec::new(),
            },
            SupervisionAgentDto {
                conversation_id: 203,
                project_id: Some(String::from(PROJECT_ID)),
                project_name: String::from(PROJECT_NAME),
                scratch: None,
                kind: SupervisionAgentKindWire::Coding,
                title: Some(String::from("Idle archive check")),
                harness: None,
                model: None,
                worktree_branch: Some(String::from("chore/cleanup")),
                status: AgentSessionStatusWire::Idle,
                updated_at: FIXED_CLOCK_START_MS - 600_000,
                running_subagents: Vec::new(),
            },
        ],
    })
}

fn build_fixtures(_: &VariantConfig) -> HarnessResult<FixtureSet> {
    let host_commands = HostCommandSnapshotRecord {
        open: vec![HostCommandRecord {
            id: String::from("hc-1"),
            vm_id: String::from("vm-975fff62"),
            project: String::from(PROJECT_NAME),
            cwd: String::from("/workspace/beamshift"),
            description: String::from("Push release tag to origin"),
            reason: String::from("Publish verified build after visual verification"),
            command: String::from("git push origin main"),
            detached: false,
            prompt_kind: None,
            prompt_text: String::new(),
            status: HostCommandStatusWire::Pending,
            deny_reason: String::new(),
            created_at: FIXED_CLOCK_START_MS - 45_000,
            updated_at: FIXED_CLOCK_START_MS - 45_000,
            decided_at: None,
        }],
        recent: Vec::new(),
    };

    let supervision = build_supervision_snapshot()?;
    let mut fixtures = base_shell_fixtures(&host_commands, &[])?;
    fixtures.extend(project_stage_fixtures(PROJECT_ID)?);
    fixtures.push(ResponseFixture::get_json(
        "supervision.snapshot",
        "/api/supervision",
        FixturePolicy::Repeat,
        &supervision,
    )?);

    Ok(FixtureSet {
        projection_version: PROJECTION_VERSION,
        provenance: String::from("synthetic"),
        fixtures,
        initial_state: BTreeMap::new(),
    })
}

const SUPERVISION_DETAILS_JS: &str = r#"(() => {
    const tabs = Array.from(document.querySelectorAll('div[role="tablist"][aria-label="Agent filter"] button[role="tab"]')).map(b => ({
        text: (b.textContent || '').replace(/\s+/g, ' ').trim(),
        selected: b.getAttribute('aria-selected'),
    }));
    const subRows = Array.from(document.querySelectorAll('section[aria-label="Live agents"] button.bs-rim-row')).map(b => ({
        text: (b.textContent || '').replace(/\s+/g, ' ').trim(),
        paddingLeftPx: parseFloat(getComputedStyle(b).paddingLeft),
    }));
    const approvalCards = Array.from(document.querySelectorAll('section[aria-label="Pending host approvals"] article[aria-label="Pending host command request"]')).map(a => ({
        text: (a.textContent || '').replace(/\s+/g, ' ').trim(),
        buttons: Array.from(a.querySelectorAll('button')).map(b => (b.textContent || '').trim()),
    }));
    return { tabs, subRows, approvalCards };
})()"#;

async fn check_supervision_details(ctx: &mut SceneRunContext<'_>) -> HarnessResult<()> {
    let details = ctx.page.eval_json(SUPERVISION_DETAILS_JS).await?;

    let tabs = details
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or_else(|| HarnessError::assertion("supervision details missing tabs"))?;
    let has_all_4 = tabs.iter().any(|t| {
        t.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("All") && s.contains('4'))
    });
    let has_active_2 = tabs.iter().any(|t| {
        t.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("Active") && s.contains('2'))
    });
    let has_approvals_1 = tabs.iter().any(|t| {
        t.get("text")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("Approvals") && s.contains('1'))
    });
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Supervision filter tabs display accurate counts: All=4 (3 agents + 1 approval), Active=2, Approvals=1",
        ),
        passed: has_all_4 && has_active_2 && has_approvals_1,
        actual: json!({ "tabs": tabs }),
        diagnostic: false,
    });

    let sub_rows = details
        .get("subRows")
        .and_then(Value::as_array)
        .ok_or_else(|| HarnessError::assertion("supervision details missing subRows"))?;
    let paddings: Vec<f64> = sub_rows
        .iter()
        .filter_map(|r| r.get("paddingLeftPx").and_then(Value::as_f64))
        .collect();
    let indent_strictly_increasing =
        paddings.len() == 3 && paddings[0] < paddings[1] && paddings[1] < paddings[2];
    let roles_in_order = sub_rows.len() == 3
        && sub_rows[0]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("rust-visual-harness-builder") && t.contains("#11"))
        && sub_rows[1]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("reviewer-correctness") && t.contains("#12"))
        && sub_rows[2]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| t.contains("fixture-verifier") && t.contains("#13"));
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Nested subagent rows render depths 0-2 in order with strictly increasing left indentation",
        ),
        passed: indent_strictly_increasing && roles_in_order,
        actual: json!({ "subRows": sub_rows }),
        diagnostic: false,
    });

    let approval_cards = details
        .get("approvalCards")
        .and_then(Value::as_array)
        .ok_or_else(|| HarnessError::assertion("supervision details missing approvalCards"))?;
    let approval_ok = approval_cards.len() == 1
        && approval_cards[0]
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| {
                t.contains("Push release tag to origin") && t.contains("git push origin main")
            })
        && approval_cards[0]
            .get("buttons")
            .and_then(Value::as_array)
            .is_some_and(|btns| !btns.is_empty());
    ctx.check(MeasurementRecord {
        predicate: String::from(
            "Pending host approval card renders description, command, and decision controls",
        ),
        passed: approval_ok,
        actual: json!({ "approvalCards": approval_cards }),
        diagnostic: false,
    });

    Ok(())
}

async fn dismiss_mobile_approvals_overlay(ctx: &SceneRunContext<'_>) -> HarnessResult<()> {
    if ctx.variant.width >= 768 {
        return Ok(());
    }
    let has_mobile_overlay = ctx
        .page
        .eval_json(
            "Boolean(document.querySelector('button[aria-label=\"Close host command requests\"]'))",
        )
        .await?
        .as_bool()
        .ok_or_else(|| HarnessError::assertion("mobile overlay check did not return bool"))?;
    if has_mobile_overlay {
        ctx.page
            .click_selector("button[aria-label=\"Close host command requests\"]")
            .await?;
        ctx.page
            .wait_for_condition(
                "mobile host command requests overlay dismissed",
                "!document.querySelector('button[aria-label=\"Close host command requests\"]')",
                Duration::from_secs(10),
            )
            .await?;
    }
    Ok(())
}

fn run_scene<'b>(ctx: &'b mut SceneRunContext<'_>) -> SceneFuture<'b> {
    Box::pin(async move {
        ctx.page
            .navigate(&ctx.url(&format!("/p/{PROJECT_ID}/supervision")))
            .await?;

        ctx.page
            .wait_for_condition(
                "Supervision approvals, 3 agents, and 3 subagents mounted",
                r#"(() => {
                    const articles = document.querySelectorAll('section[aria-label="Live agents"] article.bs-rim-card');
                    const subRows = document.querySelectorAll('section[aria-label="Live agents"] button.bs-rim-row');
                    const approvalCard = document.querySelector('section[aria-label="Pending host approvals"] article[aria-label="Pending host command request"]');
                    return articles.length === 3 && subRows.length === 3 && Boolean(approvalCard);
                })()"#,
                Duration::from_secs(15),
            )
            .await?;

        dismiss_mobile_approvals_overlay(ctx).await?;

        let all_cards = boxes_of(
            ctx.page,
            "section[aria-label=\"Live agents\"] article.bs-rim-card",
        )
        .await?;
        let sub_rows = boxes_of(
            ctx.page,
            "section[aria-label=\"Live agents\"] button.bs-rim-row",
        )
        .await?;

        ctx.check(MeasurementRecord {
            predicate: String::from(
                "Supervision All view renders 3 agent cards and 3 nested subagent rows",
            ),
            passed: all_cards.len() == 3 && sub_rows.len() == 3,
            actual: json!({ "agentCards": all_cards.len(), "subagentRows": sub_rows.len() }),
            diagnostic: false,
        });
        check_supervision_details(ctx).await?;
        ctx.check(check_no_overlap(
            "Supervision agent cards do not overlap",
            &all_cards,
            0.5,
        ));
        ctx.check(check_no_overlap(
            "Supervision nested subagent rows do not overlap",
            &sub_rows,
            0.5,
        ));
        ctx.check(
            check_no_horizontal_clipping(
                ctx.page,
                "Supervision header has no horizontal clipping",
                "main header.bs-glass-chassis",
            )
            .await?,
        );

        ctx.capture("supervision-all", None).await?;

        ctx.page
            .click_by_selector_and_text(
                "div[role=\"tablist\"][aria-label=\"Agent filter\"] button[role=\"tab\"]",
                "Active",
            )
            .await?;

        ctx.page
            .wait_for_condition(
                "Supervision Active filter applied (2 active agents)",
                r#"(() => {
                    const activeTab = Array.from(document.querySelectorAll('div[role="tablist"][aria-label="Agent filter"] button[role="tab"]'))
                        .find(b => (b.textContent || '').includes('Active'));
                    const articles = document.querySelectorAll('section[aria-label="Live agents"] article.bs-rim-card');
                    return Boolean(activeTab && activeTab.getAttribute('aria-selected') === 'true' && articles.length === 2);
                })()"#,
                Duration::from_secs(10),
            )
            .await?;

        let active_cards = boxes_of(
            ctx.page,
            "section[aria-label=\"Live agents\"] article.bs-rim-card",
        )
        .await?;
        let has_idle = ctx
            .page
            .eval_json("((document.body && document.body.textContent) || '').includes('Idle archive check')")
            .await?
            .as_bool()
            .ok_or_else(|| HarnessError::assertion("has_idle check did not return bool"))?;

        ctx.check(MeasurementRecord {
            predicate: String::from(
                "Supervision Active filter displays exactly 2 active agents and hides idle agent",
            ),
            passed: active_cards.len() == 2 && !has_idle,
            actual: json!({ "activeCards": active_cards.len(), "idleVisible": has_idle }),
            diagnostic: false,
        });
        ctx.check(check_no_overlap(
            "Supervision Active agent cards do not overlap",
            &active_cards,
            0.5,
        ));

        ctx.capture("supervision-active", None).await?;
        Ok(())
    })
}
