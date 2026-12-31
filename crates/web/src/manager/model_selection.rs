// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, HarnessId, ManagerCatalogResponse, ManagerConversationResponse,
    ManagerConversationSettingsDto, ReasoningEffortLevel, normalize_custom_model_slug,
};

use super::ThreadTarget;
use super::pickers::derive_harness_efforts;
use crate::chat_role::ChatScope;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SnapshotSelectionPlan {
    pub selection: Option<ManagerConversationSettingsDto>,
    pub persist_to_project: bool,
    pub clear_selection: bool,
}

fn resolve_effort_for_supported(
    preferred: ReasoningEffortLevel,
    default_effort: ReasoningEffortLevel,
    supported_efforts: &[ReasoningEffortLevel],
) -> ReasoningEffortLevel {
    if preferred != ReasoningEffortLevel::Unknown
        && (supported_efforts.is_empty() || supported_efforts.contains(&preferred))
    {
        preferred
    } else {
        default_effort
    }
}

pub(super) fn is_harness_allowed(
    catalog: Option<&ManagerCatalogResponse>,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
    harness: &HarnessId,
) -> bool {
    let live_consent = consent_allows(harness);
    match catalog {
        Some(loaded) if !loaded.harnesses.is_empty() => loaded
            .harnesses
            .iter()
            .find(|entry| entry.id == *harness)
            .is_some_and(|entry| !entry.nonfree || live_consent.unwrap_or(entry.allowed)),
        Some(loaded) => {
            live_consent.unwrap_or(true)
                && loaded.models.iter().any(|model| model.harness == *harness)
        }
        None => live_consent.unwrap_or(true),
    }
}

pub(super) fn resolve_candidate_selection(
    candidate: &ManagerConversationSettingsDto,
    catalog: Option<&ManagerCatalogResponse>,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
) -> Option<ManagerConversationSettingsDto> {
    if !is_harness_allowed(catalog, &consent_allows, &candidate.harness) {
        return None;
    }
    if let Some(loaded) = catalog {
        if let Some(matched) = loaded
            .models
            .iter()
            .find(|model| model.harness == candidate.harness && model.id == candidate.model)
        {
            let reasoning_effort = resolve_effort_for_supported(
                candidate.reasoning_effort,
                matched.default_effort,
                &matched.supported_efforts,
            );
            return Some(ManagerConversationSettingsDto {
                harness: matched.harness.clone(),
                model: matched.id.clone(),
                reasoning_effort,
            });
        }
        let slug = normalize_custom_model_slug(&candidate.model)?;
        if loaded.enforce_allowlist || loaded.is_model_disabled(&candidate.harness, slug) {
            return None;
        }
        let (default_effort, supported_efforts) =
            derive_harness_efforts(Some(loaded), &candidate.harness);
        let reasoning_effort = resolve_effort_for_supported(
            candidate.reasoning_effort,
            default_effort,
            &supported_efforts,
        );
        Some(ManagerConversationSettingsDto {
            harness: candidate.harness.clone(),
            model: slug.to_owned(),
            reasoning_effort,
        })
    } else {
        let slug = normalize_custom_model_slug(&candidate.model)?;
        let reasoning_effort = if candidate.reasoning_effort == ReasoningEffortLevel::Unknown {
            CUSTOM_MODEL_DEFAULT_EFFORT
        } else {
            candidate.reasoning_effort
        };
        Some(ManagerConversationSettingsDto {
            harness: candidate.harness.clone(),
            model: slug.to_owned(),
            reasoning_effort,
        })
    }
}

pub(super) fn pick_allowed_catalog_fallback(
    loaded: &ManagerCatalogResponse,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
    preferred_effort: Option<ReasoningEffortLevel>,
) -> Option<ManagerConversationSettingsDto> {
    let first = loaded
        .models
        .iter()
        .find(|model| is_harness_allowed(Some(loaded), &consent_allows, &model.harness))?;
    let reasoning_effort = preferred_effort.map_or(first.default_effort, |effort| {
        resolve_effort_for_supported(effort, first.default_effort, &first.supported_efforts)
    });
    Some(ManagerConversationSettingsDto {
        harness: first.harness.clone(),
        model: first.id.clone(),
        reasoning_effort,
    })
}

pub(super) fn resolve_new_chat_selection(
    stored: Option<&ManagerConversationSettingsDto>,
    snapshot_fallback: Option<&ManagerConversationSettingsDto>,
    catalog: Option<&ManagerCatalogResponse>,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
) -> Option<ManagerConversationSettingsDto> {
    stored
        .and_then(|candidate| resolve_candidate_selection(candidate, catalog, &consent_allows))
        .or_else(|| {
            snapshot_fallback.and_then(|candidate| {
                resolve_candidate_selection(candidate, catalog, &consent_allows)
            })
        })
        .or_else(|| {
            catalog.and_then(|loaded| pick_allowed_catalog_fallback(loaded, &consent_allows, None))
        })
}

pub(super) fn reconcile_catalog_selection(
    current_harness: Option<&HarnessId>,
    current_model: &str,
    current_effort: ReasoningEffortLevel,
    stored: Option<&ManagerConversationSettingsDto>,
    loaded: &ManagerCatalogResponse,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
) -> Option<ManagerConversationSettingsDto> {
    if let Some(harness) = current_harness {
        if !current_model.is_empty() {
            let candidate = ManagerConversationSettingsDto {
                harness: harness.clone(),
                model: current_model.to_owned(),
                reasoning_effort: current_effort,
            };
            if let Some(resolved) =
                resolve_candidate_selection(&candidate, Some(loaded), &consent_allows)
            {
                return Some(resolved);
            }
        }
        if is_harness_allowed(Some(loaded), &consent_allows, harness)
            && let Some(same_harness) = loaded.models.iter().find(|model| model.harness == *harness)
        {
            let reasoning_effort = resolve_effort_for_supported(
                current_effort,
                same_harness.default_effort,
                &same_harness.supported_efforts,
            );
            return Some(ManagerConversationSettingsDto {
                harness: same_harness.harness.clone(),
                model: same_harness.id.clone(),
                reasoning_effort,
            });
        }
    }
    if let Some(stored) = stored
        && let Some(resolved) = resolve_candidate_selection(stored, Some(loaded), &consent_allows)
    {
        return Some(resolved);
    }
    let preferred_effort = current_harness.map(|_| current_effort);
    pick_allowed_catalog_fallback(loaded, &consent_allows, preferred_effort)
}

pub(super) fn plan_snapshot_selection(
    target: ThreadTarget,
    resp: &ManagerConversationResponse,
    stored: Option<&ManagerConversationSettingsDto>,
    current_effort: ReasoningEffortLevel,
    catalog: Option<&ManagerCatalogResponse>,
    consent_allows: impl Fn(&HarnessId) -> Option<bool>,
) -> SnapshotSelectionPlan {
    if target != ThreadTarget::NewChat
        && let Some(settings) = resp.settings.as_ref()
    {
        let selection =
            resolve_candidate_selection(settings, catalog, &consent_allows).or_else(|| {
                catalog.and_then(|loaded| {
                    pick_allowed_catalog_fallback(loaded, &consent_allows, Some(current_effort))
                })
            });
        return SnapshotSelectionPlan {
            clear_selection: selection.is_none(),
            selection,
            persist_to_project: false,
        };
    }

    let stored_valid = stored.is_some_and(|candidate| {
        resolve_candidate_selection(candidate, catalog, &consent_allows).is_some()
    });
    if stored_valid {
        return SnapshotSelectionPlan {
            selection: None,
            persist_to_project: false,
            clear_selection: false,
        };
    }

    let server_fallback = resp
        .latest_project_settings
        .as_ref()
        .or(resp.settings.as_ref());
    match server_fallback
        .and_then(|candidate| resolve_candidate_selection(candidate, catalog, &consent_allows))
        .or_else(|| {
            catalog.and_then(|loaded| {
                stored
                    .is_some()
                    .then(|| pick_allowed_catalog_fallback(loaded, &consent_allows, None))
                    .flatten()
            })
        }) {
        Some(resolved) => SnapshotSelectionPlan {
            selection: Some(resolved),
            persist_to_project: stored.is_none(),
            clear_selection: false,
        },
        None => SnapshotSelectionPlan {
            selection: None,
            persist_to_project: false,
            clear_selection: stored.is_some() && catalog.is_some(),
        },
    }
}

pub(super) fn snapshot_fallback_for_scope<'a>(
    snapshot: Option<&'a ManagerConversationResponse>,
    scope: &ChatScope,
) -> Option<&'a ManagerConversationSettingsDto> {
    let resp = snapshot?;
    if resp
        .active_conversation
        .as_ref()
        .is_some_and(|conv| conv.project_id.as_deref() != scope.project_id())
        || resp
            .conversations
            .first()
            .is_some_and(|conv| conv.project_id.as_deref() != scope.project_id())
    {
        return None;
    }
    resp.latest_project_settings
        .as_ref()
        .or(resp.settings.as_ref())
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerCatalogResponse, ManagerConversationDto,
        ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHarnessDto,
        ManagerHistoryWindowDto, ManagerModelDto, ReasoningEffortLevel,
    };

    use super::{
        SnapshotSelectionPlan, plan_snapshot_selection, reconcile_catalog_selection,
        resolve_new_chat_selection, snapshot_fallback_for_scope,
    };
    use crate::chat_role::ChatScope;
    use crate::client_state::ProjectUiState;
    use crate::manager::ThreadTarget;

    fn sample_catalog(
        cc_allowed: bool,
        agy_allowed: bool,
    ) -> Result<ManagerCatalogResponse, InvalidHarnessId> {
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let mut models = vec![ManagerModelDto {
            id: String::from("kimi-k3"),
            name: String::from("Kimi K3"),
            harness: pi.clone(),
            provider: None,
            context: Some(String::from("256k")),
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: vec![
                ReasoningEffortLevel::Low,
                ReasoningEffortLevel::Medium,
                ReasoningEffortLevel::High,
            ],
        }];
        if cc_allowed {
            models.push(ManagerModelDto {
                id: String::from("claude-opus-4-6"),
                name: String::from("Claude Opus 4.6"),
                harness: cc.clone(),
                provider: None,
                context: Some(String::from("200k")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                ],
            });
        }
        if agy_allowed {
            models.push(ManagerModelDto {
                id: String::from("gemini-4-neon"),
                name: String::from("Gemini 4 Neon"),
                harness: agy.clone(),
                provider: None,
                context: Some(String::from("1M")),
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
            });
        }
        Ok(ManagerCatalogResponse {
            harnesses: vec![
                ManagerHarnessDto {
                    id: pi,
                    display_name: String::from("Pi"),
                    short_label: String::from("PI"),
                    vendor: None,
                    package_name: String::from("pi"),
                    accent_css_var: String::from("--pi"),
                    nonfree: false,
                    allowed: true,
                    commands: Vec::new(),
                },
                ManagerHarnessDto {
                    id: cc,
                    display_name: String::from("Claude Code"),
                    short_label: String::from("CC"),
                    vendor: None,
                    package_name: String::from("cc"),
                    accent_css_var: String::from("--cc"),
                    nonfree: true,
                    allowed: cc_allowed,
                    commands: Vec::new(),
                },
                ManagerHarnessDto {
                    id: agy,
                    display_name: String::from("Antigravity"),
                    short_label: String::from("AGY"),
                    vendor: None,
                    package_name: String::from("agy"),
                    accent_css_var: String::from("--agy"),
                    nonfree: true,
                    allowed: agy_allowed,
                    commands: Vec::new(),
                },
            ],
            models,
            discovering_harnesses: Vec::new(),
            discovery_statuses: Vec::new(),
            enforce_allowlist: false,
            disabled_models: Vec::new(),
        })
    }

    fn sample_snapshot(
        project_id: &str,
        settings: Option<ManagerConversationSettingsDto>,
        latest_project_settings: Option<ManagerConversationSettingsDto>,
    ) -> ManagerConversationResponse {
        let conv = ManagerConversationDto {
            id: 1,
            project_id: Some(project_id.to_owned()),
            scratch: None,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 100,
            board_notifications_enabled: false,
            title: None,
            preview: String::new(),
            last_activity_at: Some(100),
            is_running: false,
            worktree_id: None,
            worktree_branch: None,
            checkout_mode: beamshift_contracts::ConversationCheckoutMode::Worktree,
            checkout_pruned: false,
            task_id: None,
            task_key: None,
            imported_origin: None,
        };
        ManagerConversationResponse {
            conversations: vec![conv.clone()],
            active_conversation: Some(conv),
            blocks: Vec::new(),
            history: ManagerHistoryWindowDto::default(),
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings,
            latest_project_settings,
            available_commands: Vec::new(),
            is_running: false,
            has_background_work: false,
            background_tasks: Vec::new(),
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
        }
    }

    #[test]
    fn new_chat_keeps_project_selection_including_custom_model_slugs()
    -> Result<(), InvalidHarnessId> {
        let catalog = sample_catalog(true, true)?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let stored = ManagerConversationSettingsDto {
            harness: cc.clone(),
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffortLevel::XHigh,
        };
        let picked = resolve_new_chat_selection(Some(&stored), None, Some(&catalog), |_| None);
        assert_eq!(picked, Some(stored));

        let custom = ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("  deepseek/deepseek-v4.1-flash-1214  "),
            reasoning_effort: ReasoningEffortLevel::High,
        };
        let picked_custom =
            resolve_new_chat_selection(Some(&custom), None, Some(&catalog), |_| None);
        assert_eq!(
            picked_custom,
            Some(ManagerConversationSettingsDto {
                harness: agy,
                model: String::from("deepseek/deepseek-v4.1-flash-1214"),
                reasoning_effort: ReasoningEffortLevel::High,
            })
        );

        let before_catalog = resolve_new_chat_selection(
            Some(&ManagerConversationSettingsDto {
                harness: cc.clone(),
                model: String::from("custom/model-v1"),
                reasoning_effort: ReasoningEffortLevel::Low,
            }),
            None,
            None,
            |_| None,
        );
        assert_eq!(
            before_catalog,
            Some(ManagerConversationSettingsDto {
                harness: cc,
                model: String::from("custom/model-v1"),
                reasoning_effort: ReasoningEffortLevel::Low,
            })
        );
        Ok(())
    }

    #[test]
    fn projects_isolate_last_selected_models_independently() -> Result<(), InvalidHarnessId> {
        let catalog = sample_catalog(true, true)?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;

        let role = crate::chat_role::ChatSurfaceRole::Manager;
        let mut project_a = ProjectUiState::default();
        project_a.set_chat_selection(
            role,
            ManagerConversationSettingsDto {
                harness: cc.clone(),
                model: String::from("claude-opus-4-6"),
                reasoning_effort: ReasoningEffortLevel::XHigh,
            },
        );
        let mut project_b = ProjectUiState::default();
        project_b.set_chat_selection(
            role,
            ManagerConversationSettingsDto {
                harness: agy.clone(),
                model: String::from("gemini-4-neon"),
                reasoning_effort: ReasoningEffortLevel::Low,
            },
        );
        let project_fresh = ProjectUiState::default();

        assert_eq!(
            resolve_new_chat_selection(
                project_a.chat_selection(role),
                None,
                Some(&catalog),
                |_| { None }
            ),
            Some(ManagerConversationSettingsDto {
                harness: cc,
                model: String::from("claude-opus-4-6"),
                reasoning_effort: ReasoningEffortLevel::XHigh,
            })
        );
        assert_eq!(
            resolve_new_chat_selection(
                project_b.chat_selection(role),
                None,
                Some(&catalog),
                |_| { None }
            ),
            Some(ManagerConversationSettingsDto {
                harness: agy,
                model: String::from("gemini-4-neon"),
                reasoning_effort: ReasoningEffortLevel::Low,
            })
        );
        assert_eq!(
            resolve_new_chat_selection(
                project_fresh.chat_selection(role),
                None,
                Some(&catalog),
                |_| None
            ),
            Some(ManagerConversationSettingsDto {
                harness: pi,
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::Medium,
            })
        );
        Ok(())
    }

    #[test]
    fn revoked_or_unregistered_remembered_harness_falls_back_to_allowed_model()
    -> Result<(), InvalidHarnessId> {
        let catalog_with_cc = sample_catalog(true, true)?;
        let catalog_cc_revoked = sample_catalog(false, true)?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        let ghost = HarnessId::parse("ghost")?;

        let stored_cc = ManagerConversationSettingsDto {
            harness: cc.clone(),
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffortLevel::High,
        };
        let server_agy = ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffortLevel::High,
        };

        let revoked_live =
            resolve_new_chat_selection(Some(&stored_cc), None, Some(&catalog_with_cc), |harness| {
                Some(harness != &cc)
            });
        assert_eq!(
            revoked_live,
            Some(ManagerConversationSettingsDto {
                harness: pi.clone(),
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::Medium,
            })
        );

        let revoked_prefers_allowed_server_fallback = resolve_new_chat_selection(
            Some(&stored_cc),
            Some(&server_agy),
            Some(&catalog_cc_revoked),
            |_| None,
        );
        assert_eq!(revoked_prefers_allowed_server_fallback, Some(server_agy));

        let unregistered = ManagerConversationSettingsDto {
            harness: ghost,
            model: String::from("some-model"),
            reasoning_effort: ReasoningEffortLevel::High,
        };
        assert_eq!(
            resolve_new_chat_selection(Some(&unregistered), None, Some(&catalog_with_cc), |_| None),
            Some(ManagerConversationSettingsDto {
                harness: pi.clone(),
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::Medium,
            })
        );

        let reconciled_after_revoke = reconcile_catalog_selection(
            Some(&cc),
            "claude-opus-4-6",
            ReasoningEffortLevel::High,
            Some(&stored_cc),
            &catalog_with_cc,
            |harness| Some(harness != &cc),
        );
        assert_eq!(
            reconciled_after_revoke,
            Some(ManagerConversationSettingsDto {
                harness: pi,
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::High,
            })
        );
        Ok(())
    }

    #[test]
    fn fresh_browser_new_chat_adopts_server_latest_project_settings_without_overwriting_local()
    -> Result<(), InvalidHarnessId> {
        let catalog = sample_catalog(true, true)?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let server_latest = ManagerConversationSettingsDto {
            harness: agy,
            model: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffortLevel::High,
        };
        let snapshot = sample_snapshot("proj-a", None, Some(server_latest.clone()));

        let fresh_plan = plan_snapshot_selection(
            ThreadTarget::NewChat,
            &snapshot,
            None,
            ReasoningEffortLevel::Medium,
            Some(&catalog),
            |_| None,
        );
        assert_eq!(
            fresh_plan,
            SnapshotSelectionPlan {
                selection: Some(server_latest.clone()),
                persist_to_project: true,
                clear_selection: false,
            }
        );

        let local_choice = ManagerConversationSettingsDto {
            harness: cc,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffortLevel::XHigh,
        };
        let existing_local_plan = plan_snapshot_selection(
            ThreadTarget::NewChat,
            &snapshot,
            Some(&local_choice),
            ReasoningEffortLevel::XHigh,
            Some(&catalog),
            |_| None,
        );
        assert_eq!(
            existing_local_plan,
            SnapshotSelectionPlan {
                selection: None,
                persist_to_project: false,
                clear_selection: false,
            }
        );

        assert_eq!(
            snapshot_fallback_for_scope(
                Some(&snapshot),
                &ChatScope::Project(String::from("proj-a"))
            ),
            Some(&server_latest)
        );
        assert_eq!(
            snapshot_fallback_for_scope(
                Some(&snapshot),
                &ChatScope::Project(String::from("proj-b"))
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn viewing_older_conversation_does_not_overwrite_remembered_project_selection()
    -> Result<(), InvalidHarnessId> {
        let catalog = sample_catalog(true, true)?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let remembered_x = ManagerConversationSettingsDto {
            harness: cc,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffortLevel::XHigh,
        };
        let older_conv_y = ManagerConversationSettingsDto {
            harness: agy,
            model: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffortLevel::Low,
        };
        let older_snapshot = sample_snapshot(
            "proj-a",
            Some(older_conv_y.clone()),
            Some(remembered_x.clone()),
        );

        for (target, stored) in [
            (ThreadTarget::Selected(1), Some(&remembered_x)),
            (ThreadTarget::Latest, Some(&remembered_x)),
            (ThreadTarget::Selected(1), None),
        ] {
            let plan = plan_snapshot_selection(
                target,
                &older_snapshot,
                stored,
                ReasoningEffortLevel::XHigh,
                Some(&catalog),
                |_| None,
            );
            assert_eq!(
                plan,
                SnapshotSelectionPlan {
                    selection: Some(older_conv_y.clone()),
                    persist_to_project: false,
                    clear_selection: false,
                }
            );
        }

        let revoked_stored_new_chat = plan_snapshot_selection(
            ThreadTarget::NewChat,
            &sample_snapshot("proj-a", None, Some(remembered_x.clone())),
            Some(&ManagerConversationSettingsDto {
                harness: HarnessId::parse("ghost")?,
                model: String::from("removed-model"),
                reasoning_effort: ReasoningEffortLevel::High,
            }),
            ReasoningEffortLevel::Medium,
            Some(&catalog),
            |_| None,
        );
        assert_eq!(
            revoked_stored_new_chat,
            SnapshotSelectionPlan {
                selection: Some(remembered_x.clone()),
                persist_to_project: false,
                clear_selection: false,
            }
        );

        let fallback = snapshot_fallback_for_scope(
            Some(&older_snapshot),
            &ChatScope::Project(String::from("proj-a")),
        );
        assert_eq!(fallback, Some(&remembered_x));
        assert_eq!(
            resolve_new_chat_selection(Some(&remembered_x), fallback, Some(&catalog), |_| None),
            Some(remembered_x.clone())
        );
        assert_eq!(
            resolve_new_chat_selection(None, fallback, Some(&catalog), |_| None),
            Some(remembered_x)
        );
        Ok(())
    }

    #[test]
    fn reconcile_catalog_prefers_stored_selection_when_uninitialized_and_clamps_effort()
    -> Result<(), InvalidHarnessId> {
        let catalog = sample_catalog(true, true)?;
        let agy = HarnessId::parse("agy")?;
        let stored = ManagerConversationSettingsDto {
            harness: agy.clone(),
            model: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffortLevel::Maximum,
        };

        let reconciled = reconcile_catalog_selection(
            None,
            "",
            ReasoningEffortLevel::High,
            Some(&stored),
            &catalog,
            |_| None,
        );
        assert_eq!(
            reconciled,
            Some(ManagerConversationSettingsDto {
                harness: agy,
                model: String::from("gemini-4-neon"),
                reasoning_effort: ReasoningEffortLevel::Medium,
            })
        );
        Ok(())
    }

    #[test]
    fn allowlist_and_disabled_models_fall_back_instead_of_treating_absent_slug_as_custom()
    -> Result<(), InvalidHarnessId> {
        use beamshift_contracts::DisabledCatalogModelDto;

        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;

        let mut allowlist_catalog = sample_catalog(true, true)?;
        allowlist_catalog.enforce_allowlist = true;
        allowlist_catalog
            .models
            .retain(|model| model.id == "kimi-k3");

        let hidden_cc = ManagerConversationSettingsDto {
            harness: cc.clone(),
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffortLevel::High,
        };
        let fallback_new_chat =
            resolve_new_chat_selection(Some(&hidden_cc), None, Some(&allowlist_catalog), |_| None);
        assert_eq!(
            fallback_new_chat,
            Some(ManagerConversationSettingsDto {
                harness: pi.clone(),
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::Medium,
            })
        );

        let snapshot_plan = plan_snapshot_selection(
            ThreadTarget::Selected(1),
            &sample_snapshot("proj-a", Some(hidden_cc.clone()), None),
            None,
            ReasoningEffortLevel::High,
            Some(&allowlist_catalog),
            |_| None,
        );
        assert_eq!(
            snapshot_plan,
            SnapshotSelectionPlan {
                selection: Some(ManagerConversationSettingsDto {
                    harness: pi.clone(),
                    model: String::from("kimi-k3"),
                    reasoning_effort: ReasoningEffortLevel::High,
                }),
                persist_to_project: false,
                clear_selection: false,
            }
        );

        let mut empty_allowlist = allowlist_catalog.clone();
        empty_allowlist.models.clear();
        let empty_plan = plan_snapshot_selection(
            ThreadTarget::Selected(1),
            &sample_snapshot("proj-a", Some(hidden_cc.clone()), None),
            None,
            ReasoningEffortLevel::High,
            Some(&empty_allowlist),
            |_| None,
        );
        assert_eq!(
            empty_plan,
            SnapshotSelectionPlan {
                selection: None,
                persist_to_project: false,
                clear_selection: true,
            }
        );

        let mut open_disabled_catalog = sample_catalog(true, true)?;
        open_disabled_catalog
            .models
            .retain(|model| model.id != "claude-opus-4-6");
        open_disabled_catalog
            .disabled_models
            .push(DisabledCatalogModelDto {
                harness: cc,
                id: String::from("claude-opus-4-6"),
            });
        let open_reconciled = reconcile_catalog_selection(
            Some(&hidden_cc.harness),
            &hidden_cc.model,
            hidden_cc.reasoning_effort,
            Some(&hidden_cc),
            &open_disabled_catalog,
            |_| None,
        );
        assert_eq!(
            open_reconciled,
            Some(ManagerConversationSettingsDto {
                harness: pi,
                model: String::from("kimi-k3"),
                reasoning_effort: ReasoningEffortLevel::High,
            })
        );
        Ok(())
    }
}
