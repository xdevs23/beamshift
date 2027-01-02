// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::HarnessId;
use beamshift_contracts::llm::{
    ModelPricing, ProviderInstanceId, ReasoningOrigin, SessionContextUsageDto, SessionSpendDto,
};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, ConversationId, LedgerStore, RequestUsageStore,
};
use beamshift_core::llm::ProviderInstanceStore;
use beamshift_core::manager_catalog::CatalogModelMetadataStore;
use beamshift_ledger::accounting::{
    SessionAccountingSnapshot, SideRequestKind, SideRequestUsageEntry, UsageAccountingEntry,
    fold_session_accounting,
};
use beamshift_store::{SqliteStore, StoreError};

use super::frontier::history_character_count;
use super::projection::fold_native_history;
use super::registry::ProviderRegistry;

struct BlockAccountingClassification {
    provider_by_block: HashMap<BlockId, (Option<ProviderInstanceId>, Option<String>)>,
    side_kind_by_block: HashMap<BlockId, SideRequestKind>,
    active_provider: Option<ProviderInstanceId>,
    active_model: Option<String>,
    latest_capability_window: Option<u64>,
}

fn classify_conversation_blocks(blocks: &[Block]) -> BlockAccountingClassification {
    let mut provider_by_block = HashMap::with_capacity(blocks.len());
    let mut side_kind_by_block = HashMap::new();
    let mut active_provider: Option<ProviderInstanceId> = None;
    let mut active_model: Option<String> = None;
    let mut latest_capability_window: Option<u64> = None;

    for block in blocks {
        match &block.payload {
            BlockPayload::ConversationConfig { harness, model, .. } => {
                active_provider = ProviderInstanceId::parse(harness).ok();
                active_model = Some(model.clone());
            }
            BlockPayload::ModelCapability(cap) => {
                if let Some(provider_id) = cap.provider_instance_id.as_ref() {
                    active_provider = Some(provider_id.clone());
                }
                active_model = Some(cap.model_id.clone());
                latest_capability_window = cap
                    .learned_limits
                    .context_window
                    .or(cap.capabilities.context_window);
            }
            BlockPayload::ContextCompaction(_) => {
                side_kind_by_block.extend([(block.id, SideRequestKind::CompactionSummary)]);
            }
            BlockPayload::Title { .. } => {
                side_kind_by_block.extend([(block.id, SideRequestKind::TitleGeneration)]);
            }
            _ => {}
        }
        provider_by_block.extend([(block.id, (active_provider.clone(), active_model.clone()))]);
    }

    BlockAccountingClassification {
        provider_by_block,
        side_kind_by_block,
        active_provider,
        active_model,
        latest_capability_window,
    }
}

#[must_use]
pub fn load_conversational_usages_from_blocks(
    blocks: &[Block],
    usage_rows: &[beamshift_core::ledger::BlockRequestUsageRecord],
) -> Vec<UsageAccountingEntry> {
    let classified = classify_conversation_blocks(blocks);
    let mut out = Vec::new();
    for row in usage_rows {
        if classified.side_kind_by_block.contains_key(&row.block_id) {
            continue;
        }
        let (provider_instance_id, model_id) = classified
            .provider_by_block
            .get(&row.block_id)
            .cloned()
            .unwrap_or((None, None));
        out.push(UsageAccountingEntry {
            provider_instance_id,
            model_id,
            usage: row.usage.clone(),
        });
    }
    out
}

fn lookup_catalog_pricing(
    store: &SqliteStore,
    provider_id: &ProviderInstanceId,
    model_id: &str,
) -> Option<ModelPricing> {
    let harness = HarnessId::parse(provider_id.as_str()).ok()?;
    store
        .get_catalog_model_metadata(&harness, model_id)
        .ok()
        .flatten()
        .and_then(|meta| meta.pricing)
}

fn resolve_active_window_and_boundary(
    store: &SqliteStore,
    classified: &BlockAccountingClassification,
) -> (Option<u64>, Option<u64>) {
    let mut window = classified.latest_capability_window;
    let mut long_context_boundary = None;
    if let (Some(provider_id), Some(model_id)) = (
        classified.active_provider.as_ref(),
        classified.active_model.as_deref(),
    ) && let Ok(harness) = HarnessId::parse(provider_id.as_str())
        && let Ok(Some(meta)) = store.get_catalog_model_metadata(&harness, model_id)
    {
        if window.is_none() {
            window = meta.capabilities.context_window;
        }
        long_context_boundary = meta
            .pricing
            .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens));
    }
    (window, long_context_boundary)
}

pub fn compute_conversation_accounting(
    store: &SqliteStore,
    providers: &ProviderRegistry,
    conv_id: ConversationId,
) -> Result<SessionAccountingSnapshot, StoreError> {
    let blocks = store.list_blocks(conv_id)?;
    let usage_rows = store.list_conversation_request_usage(conv_id)?;
    let classified = classify_conversation_blocks(&blocks);

    let mut conversational = Vec::new();
    let mut side_requests = Vec::new();
    let mut persisted_blocks: HashSet<BlockId> = HashSet::with_capacity(usage_rows.len());

    for row in usage_rows {
        persisted_blocks.extend([row.block_id]);
        let (provider_instance_id, model_id) = classified
            .provider_by_block
            .get(&row.block_id)
            .cloned()
            .unwrap_or((None, None));
        if let Some(&kind) = classified.side_kind_by_block.get(&row.block_id) {
            side_requests.push(SideRequestUsageEntry {
                kind,
                provider_instance_id,
                model_id,
                usage: row.usage,
            });
        } else {
            conversational.push(UsageAccountingEntry {
                provider_instance_id,
                model_id,
                usage: row.usage,
            });
        }
    }

    let in_memory_side = providers.side_request_records(conv_id);
    let mut side_pricing_snapshots: HashMap<(ProviderInstanceId, String, String), ModelPricing> =
        HashMap::new();
    for rec in in_memory_side {
        if let Some(pricing) = rec.pricing_snapshot.clone() {
            side_pricing_snapshots.extend([(
                (
                    rec.provider_instance_id.clone(),
                    rec.model_id.clone(),
                    pricing.price_version.clone(),
                ),
                pricing,
            )]);
        }
        if rec
            .block_id
            .is_some_and(|block_id| persisted_blocks.contains(&block_id))
        {
            continue;
        }
        side_requests.push(SideRequestUsageEntry {
            kind: rec.kind,
            provider_instance_id: Some(rec.provider_instance_id),
            model_id: Some(rec.model_id),
            usage: rec.usage,
        });
    }

    let origin = match (
        classified.active_provider.as_ref(),
        classified.active_model.as_deref(),
    ) {
        (Some(provider_id), Some(model_id)) => {
            ReasoningOrigin::try_new(provider_id.as_str(), model_id).ok()
        }
        _ => None,
    }
    .or_else(|| ReasoningOrigin::try_new("accounting", "snapshot").ok());

    let empty_meta = HashMap::new();
    let empty_media = HashMap::new();
    let current_history_chars = origin.map_or(0, |active_origin| {
        let folded = fold_native_history(&blocks, &empty_meta, &empty_media, &active_origin);
        history_character_count(&folded)
    });

    let (context_window, long_context_boundary) =
        resolve_active_window_and_boundary(store, &classified);

    let snapshot = fold_session_accounting(
        current_history_chars,
        &conversational,
        &side_requests,
        |provider_id, model_id, price_version| {
            let provider = provider_id?;
            let model = model_id?;
            if let Some(version) = price_version
                && let Some(pinned) = side_pricing_snapshots.get(&(
                    provider.clone(),
                    model.to_owned(),
                    version.to_owned(),
                ))
            {
                return Some(pinned.clone());
            }
            lookup_catalog_pricing(store, provider, model)
        },
        context_window,
        long_context_boundary,
    );

    Ok(snapshot)
}

pub fn compute_conversation_accounting_dtos(
    store: &SqliteStore,
    providers: &ProviderRegistry,
    conv_id: ConversationId,
) -> Result<Option<(SessionContextUsageDto, SessionSpendDto)>, StoreError> {
    let is_native = store
        .latest_conversation_config(conv_id)?
        .and_then(|cfg| ProviderInstanceId::parse(&cfg.harness).ok())
        .is_some_and(|provider_id| {
            store
                .get_provider_instance(&provider_id)
                .ok()
                .flatten()
                .is_some()
        });
    let has_side = !providers.side_request_records(conv_id).is_empty();
    let has_stored_usage = !store.list_conversation_request_usage(conv_id)?.is_empty();
    if !is_native && !has_side && !has_stored_usage {
        return Ok(None);
    }
    let snapshot = compute_conversation_accounting(store, providers, conv_id)?;
    Ok(Some((
        snapshot.to_context_usage_dto(),
        snapshot.to_spend_dto(),
    )))
}
