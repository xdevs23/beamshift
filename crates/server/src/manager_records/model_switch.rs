// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerCompactionReason,
    is_turn_trigger_payload,
};
use beamshift_core::ledger::{BlockId, ModelSwitchSeed};
use beamshift_core::manager_catalog::CatalogModel;

use crate::manager_catalog::{ConversationConfig, find_model};
use crate::manager_records::stored_config_to_conversation_config;

struct PendingModelSwitch {
    block_id: BlockId,
    created_at: i64,
    config: ConversationConfig,
}

struct ExternalHandoffTarget {
    block_id: BlockId,
    created_at: i64,
    previous: Option<ConversationConfig>,
    next: ConversationConfig,
}

#[derive(Default)]
pub(super) struct ModelSwitchTracker {
    committed: Option<ConversationConfig>,
    pending: Option<PendingModelSwitch>,
    saw_visible_block: bool,
    handoff_fold_index: Option<usize>,
    external_handoff_target: Option<ExternalHandoffTarget>,
}

impl ModelSwitchTracker {
    pub(super) fn from_seed(seed: &ModelSwitchSeed, allow_external_handoff_fold: bool) -> Self {
        let committed = seed
            .committed
            .as_ref()
            .and_then(|cfg| stored_config_to_conversation_config(cfg.clone()));
        let pending = seed.pending.as_ref().and_then(|entry| {
            stored_config_to_conversation_config(entry.config.clone()).map(|config| {
                PendingModelSwitch {
                    block_id: entry.block_id,
                    created_at: entry.created_at,
                    config,
                }
            })
        });
        let external_handoff_target = if allow_external_handoff_fold {
            seed.handoff_fold_target.as_ref().and_then(|target| {
                let next =
                    stored_config_to_conversation_config(target.switch_block.config.clone())?;
                let previous = target
                    .previous_config
                    .as_ref()
                    .and_then(|cfg| stored_config_to_conversation_config(cfg.clone()));
                Some(ExternalHandoffTarget {
                    block_id: target.switch_block.block_id,
                    created_at: target.switch_block.created_at,
                    previous,
                    next,
                })
            })
        } else {
            None
        };
        Self {
            committed,
            pending,
            saw_visible_block: seed.saw_visible_block,
            handoff_fold_index: None,
            external_handoff_target,
        }
    }

    pub(super) fn observe_config(
        &mut self,
        block_id: BlockId,
        created_at: i64,
        config: ConversationConfig,
    ) {
        if !self.saw_visible_block {
            self.committed = Some(config);
            return;
        }
        self.pending = Some(PendingModelSwitch {
            block_id,
            created_at,
            config,
        });
    }

    pub(super) fn on_turn_retry(
        &mut self,
        catalog_models: &[CatalogModel],
        out: &mut Vec<ManagerBlockDto>,
    ) {
        self.external_handoff_target = None;
        if self.saw_visible_block {
            self.flush_pending(catalog_models, out);
        }
    }

    pub(super) fn before_visible_dto(
        &mut self,
        payload: &ManagerBlockPayloadDto,
        catalog_models: &[CatalogModel],
        out: &mut Vec<ManagerBlockDto>,
        updated_out: &mut Vec<ManagerBlockDto>,
    ) -> bool {
        self.saw_visible_block = true;
        if is_turn_trigger_payload(payload) {
            self.external_handoff_target = None;
            self.flush_pending(catalog_models, out);
            return false;
        }
        if matches!(
            payload,
            ManagerBlockPayloadDto::Compacted {
                reason: ManagerCompactionReason::Handoff { .. },
            }
        ) {
            let fold_target = self.handoff_fold_index.take();
            if let Some(index) = fold_target
                && let Some(ManagerBlockDto {
                    payload: ManagerBlockPayloadDto::ModelSwitch { compacted, .. },
                    ..
                }) = out.get_mut(index)
            {
                *compacted = true;
                self.external_handoff_target = None;
                return true;
            }
            if let Some(external) = self.external_handoff_target.take() {
                updated_out.push(build_model_switch_dto(
                    external.block_id,
                    external.created_at,
                    external.previous.as_ref(),
                    &external.next,
                    true,
                    catalog_models,
                ));
                return true;
            }
            return false;
        }
        self.handoff_fold_index = None;
        self.external_handoff_target = None;
        false
    }

    pub(super) fn finish(
        &mut self,
        flush_trailing: bool,
        catalog_models: &[CatalogModel],
        out: &mut Vec<ManagerBlockDto>,
    ) {
        if flush_trailing {
            self.flush_pending(catalog_models, out);
        }
        self.handoff_fold_index = None;
        self.external_handoff_target = None;
    }

    fn flush_pending(&mut self, catalog_models: &[CatalogModel], out: &mut Vec<ManagerBlockDto>) {
        let Some(next) = self.pending.take() else {
            self.handoff_fold_index = None;
            return;
        };
        let changed = match &self.committed {
            Some(prev) => prev.harness != next.config.harness || prev.model != next.config.model,
            None => true,
        };
        self.handoff_fold_index = if changed {
            let index = out.len();
            out.push(build_model_switch_dto(
                next.block_id,
                next.created_at,
                self.committed.as_ref(),
                &next.config,
                false,
                catalog_models,
            ));
            Some(index)
        } else {
            None
        };
        self.committed = Some(next.config);
    }
}

fn build_model_switch_dto(
    block_id: BlockId,
    created_at: i64,
    previous: Option<&ConversationConfig>,
    next: &ConversationConfig,
    compacted: bool,
    catalog_models: &[CatalogModel],
) -> ManagerBlockDto {
    let (from_harness, from_model) = match previous {
        Some(prev) => (
            Some(prev.harness.clone()),
            Some(resolve_model_display_name(
                catalog_models,
                &prev.harness,
                &prev.model,
            )),
        ),
        None => (None, None),
    };
    let to_model = resolve_model_display_name(catalog_models, &next.harness, &next.model);
    ManagerBlockDto {
        id: block_id.as_i64(),
        created_at,
        payload: ManagerBlockPayloadDto::ModelSwitch {
            from_harness,
            from_model,
            to_harness: next.harness.clone(),
            to_model,
            compacted,
        },
    }
}

fn resolve_model_display_name(
    catalog_models: &[CatalogModel],
    harness: &HarnessId,
    model_id: &str,
) -> String {
    find_model(catalog_models, Some(harness), model_id)
        .ok()
        .map(|entry| entry.name.as_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(model_id)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerBlockPayloadDto, ManagerCompactionReason,
    };
    use beamshift_core::ledger::{
        Block, BlockId, BlockPayload, CompactionCause, ReasoningEffort, RenderVersion, Role,
        StatusKind,
    };
    use beamshift_core::manager_catalog::CatalogModel;

    use crate::manager_records::blocks_to_dtos;

    fn make_block(id: i64, payload: BlockPayload) -> Block {
        Block {
            id: BlockId::new(id),
            payload,
            frontend_visible: true,
            created_at: id,
        }
    }

    fn make_hidden_config(
        id: i64,
        harness: &str,
        model: &str,
        reasoning_effort: ReasoningEffort,
    ) -> Block {
        Block {
            id: BlockId::new(id),
            payload: BlockPayload::ConversationConfig {
                harness: harness.to_owned(),
                model: model.to_owned(),
                reasoning_effort,
            },
            frontend_visible: false,
            created_at: id,
        }
    }

    fn make_catalog_model(harness: &HarnessId, id: &str, name: &str) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: name.to_owned(),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
        }
    }

    fn make_text(id: i64, role: Role, content: &str) -> Block {
        make_block(
            id,
            BlockPayload::Text {
                role,
                content: content.to_owned(),
                queued_from: None,
            },
        )
    }

    fn make_compacted(id: i64, cause: CompactionCause) -> Block {
        make_block(
            id,
            BlockPayload::Status {
                kind: StatusKind::Compacted { cause },
            },
        )
    }

    #[test]
    fn blocks_to_dtos_projects_model_switches_folds_handoff_and_keeps_standalone_compactions()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        let catalog = vec![
            make_catalog_model(&cc, "alpha-model", "Alpha Pro"),
            make_catalog_model(&agy, "beta-model", "Beta Fast"),
            make_catalog_model(&pi, "provider/gamma-model", "Gamma Coder"),
        ];
        let blocks = vec![
            make_hidden_config(1, "cc", "alpha-model", ReasoningEffort::Medium),
            make_hidden_config(2, "cc", "alpha-model", ReasoningEffort::High),
            make_text(3, Role::User, "hello"),
            make_text(4, Role::Assistant, "hi"),
            make_hidden_config(5, "cc", "alpha-model", ReasoningEffort::Medium),
            make_text(6, Role::User, "effort only"),
            make_hidden_config(7, "agy", "beta-model", ReasoningEffort::High),
            make_hidden_config(8, "pi", "provider/gamma-model", ReasoningEffort::Medium),
            make_text(9, Role::User, "continue on gamma"),
            make_compacted(
                10,
                CompactionCause::Handoff {
                    from_harness: cc.clone(),
                },
            ),
            make_text(11, Role::Assistant, "continued"),
            make_compacted(12, CompactionCause::Automatic),
            make_compacted(13, CompactionCause::Manual),
            make_hidden_config(14, "agy", "unlisted-model", ReasoningEffort::High),
        ];

        let dtos = blocks_to_dtos(blocks, &catalog, &[], false);
        assert_eq!(dtos.len(), 9);
        assert_eq!(
            dtos.iter().map(|dto| dto.id).collect::<Vec<_>>(),
            vec![3, 4, 6, 8, 9, 11, 12, 13, 14]
        );
        assert_eq!(
            dtos[3].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc),
                from_model: Some(String::from("Alpha Pro")),
                to_harness: pi.clone(),
                to_model: String::from("Gamma Coder"),
                compacted: true,
            }
        );
        assert_eq!(
            dtos[6].payload,
            ManagerBlockPayloadDto::Compacted {
                reason: ManagerCompactionReason::Automatic,
            }
        );
        assert_eq!(
            dtos[7].payload,
            ManagerBlockPayloadDto::Compacted {
                reason: ManagerCompactionReason::Manual,
            }
        );
        assert_eq!(
            dtos[8].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(pi),
                from_model: Some(String::from("Gamma Coder")),
                to_harness: agy,
                to_model: String::from("unlisted-model"),
                compacted: false,
            }
        );
        Ok(())
    }

    #[test]
    fn mid_turn_config_change_does_not_split_in_flight_assistant_reply()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let catalog = vec![
            make_catalog_model(&cc, "alpha-model", "Alpha Pro"),
            make_catalog_model(&agy, "beta-model", "Beta Fast"),
        ];
        let in_flight_blocks = vec![
            make_hidden_config(1, "cc", "alpha-model", ReasoningEffort::High),
            make_text(2, Role::User, "inspect workspace"),
            make_block(
                3,
                BlockPayload::ToolCall {
                    call_id: String::from("call-1"),
                    name: String::from("read_file"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_hidden_config(4, "agy", "beta-model", ReasoningEffort::High),
            make_block(
                5,
                BlockPayload::ToolResult {
                    call_id: String::from("call-1"),
                    source_block_id: BlockId::new(3),
                    content: String::from("ok"),
                    render_version: RenderVersion::new(1),
                },
            ),
            make_text(6, Role::Assistant, "done reading"),
        ];

        let running_dtos = blocks_to_dtos(in_flight_blocks.clone(), &catalog, &[], true);
        assert_eq!(
            running_dtos.iter().map(|dto| dto.id).collect::<Vec<_>>(),
            vec![2, 3, 5, 6]
        );

        let settled_dtos = blocks_to_dtos(in_flight_blocks.clone(), &catalog, &[], false);
        assert_eq!(
            settled_dtos.iter().map(|dto| dto.id).collect::<Vec<_>>(),
            vec![2, 3, 5, 6, 4]
        );
        assert_eq!(
            settled_dtos[4].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc.clone()),
                from_model: Some(String::from("Alpha Pro")),
                to_harness: agy.clone(),
                to_model: String::from("Beta Fast"),
                compacted: false,
            }
        );

        let mut next_turn_blocks = in_flight_blocks;
        next_turn_blocks.push(make_text(7, Role::User, "next question on beta"));
        next_turn_blocks.push(make_compacted(
            8,
            CompactionCause::Handoff {
                from_harness: cc.clone(),
            },
        ));
        next_turn_blocks.push(make_text(9, Role::Assistant, "beta answer"));

        let full_dtos = blocks_to_dtos(next_turn_blocks, &catalog, &[], false);
        assert_eq!(
            full_dtos.iter().map(|dto| dto.id).collect::<Vec<_>>(),
            vec![2, 3, 5, 6, 4, 7, 9]
        );
        assert_eq!(
            full_dtos[4].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc),
                from_model: Some(String::from("Alpha Pro")),
                to_harness: agy,
                to_model: String::from("Beta Fast"),
                compacted: true,
            }
        );
        Ok(())
    }

    #[test]
    fn blocks_to_dtos_omits_model_switch_when_round_tripped_back_or_before_first_message() {
        let blocks = vec![
            make_hidden_config(1, "cc", "alpha-model", ReasoningEffort::High),
            make_hidden_config(2, "agy", "beta-model", ReasoningEffort::High),
            make_block(
                3,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("first"),
                    queued_from: None,
                },
            ),
            make_hidden_config(4, "cc", "alpha-model", ReasoningEffort::High),
            make_hidden_config(5, "agy", "beta-model", ReasoningEffort::Medium),
            make_block(
                6,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("second"),
                    queued_from: None,
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &[], &[], false);
        assert_eq!(dtos.len(), 2);
        assert_eq!(dtos[0].id, 3);
        assert_eq!(dtos[1].id, 6);
    }

    #[test]
    fn blocks_to_dtos_flushes_pending_model_switch_before_scheduled_wake()
    -> Result<(), InvalidHarnessId> {
        use beamshift_core::schedule::ScheduleId;

        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let catalog = vec![
            make_catalog_model(&cc, "alpha-model", "Alpha Pro"),
            make_catalog_model(&agy, "beta-model", "Beta Fast"),
        ];
        let blocks = vec![
            make_hidden_config(1, "cc", "alpha-model", ReasoningEffort::High),
            make_text(2, Role::User, "start"),
            make_text(3, Role::Assistant, "ok"),
            make_hidden_config(4, "agy", "beta-model", ReasoningEffort::High),
            make_block(
                5,
                BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(12)),
                    label: Some(String::from("Check build")),
                    prompt: String::from("Inspect CI status"),
                    fired_at: 1_765_827_758_000,
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &catalog, &[], true);
        assert_eq!(
            dtos.iter().map(|dto| dto.id).collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        assert_eq!(
            dtos[2].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc),
                from_model: Some(String::from("Alpha Pro")),
                to_harness: agy,
                to_model: String::from("Beta Fast"),
                compacted: false,
            }
        );
        assert_eq!(
            dtos[3].payload,
            ManagerBlockPayloadDto::ScheduledWake {
                schedule_id: Some(12),
                label: Some(String::from("Check build")),
                prompt: String::from("Inspect CI status"),
                fired_at: 1_765_827_758_000,
            }
        );
        Ok(())
    }
}
