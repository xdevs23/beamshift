// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use beamshift_core::HarnessId;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, BlockRequestUsageRecord, CompactionCause, CompactionOutcome,
    CompactionStructuredState, ContextCompactionBlock, LedgerStore, ModelCapabilityBlock, NewBlock,
    ReasoningEffort, ReasoningRefusalBlock, RequestUsageStore, Role,
};
use beamshift_core::llm::{
    CapabilityFeature, CapabilitySource, CatalogCapabilityRecord, CatalogModelMetadata, Currency,
    DeclaredCapabilities, LearnedCapabilityLimits, LongContextPricing, MessageTextLimit, Modality,
    ModelCapabilities, ModelPricing, ModelSpecialization, MoneyAmount, NewProviderInstance,
    NormalizedBaseUrl, ProviderHeader, ProviderInstanceConfig, ProviderInstanceId,
    ProviderInstanceStore, ProviderKind, ReasoningOrigin, ReportedCost, RequestKind, RequestUsage,
    SecretString, TextUnit, WireFormat, resolve_capabilities,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::Connection;

use crate::{SqliteStore, apply_migrations, configure_connection, migrations::MIGRATIONS};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}")?;
        }
        let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _removed: Result<(), std::io::Error> = fs::remove_dir_all(&self.path);
    }
}

fn sample_catalog_metadata() -> Result<CatalogModelMetadata, Box<dyn Error>> {
    Ok(CatalogModelMetadata {
        capability_source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text, Modality::Image, Modality::Document]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat, RequestKind::Decision]),
            supported_wire_formats: BTreeSet::from([
                WireFormat::ChatCompletions,
                WireFormat::Responses,
                WireFormat::Decisions,
            ]),
            features: BTreeSet::from([
                CapabilityFeature::ToolCalls,
                CapabilityFeature::StructuredOutput,
                CapabilityFeature::Reasoning,
                CapabilityFeature::NativePdf,
                CapabilityFeature::PromptCaching,
            ]),
            priced: true,
            specializations: BTreeSet::from([
                ModelSpecialization::Coding,
                ModelSpecialization::Reasoning,
            ]),
            context_window: Some(200_000),
            max_output_tokens: Some(32_768),
            max_images_per_request: Some(16),
            max_images_and_documents_per_request: Some(20),
            max_image_bytes: Some(20_000_000),
            max_pdf_bytes: Some(32_000_000),
            max_pdf_pages: Some(100),
            max_request_media_bytes: Some(50_000_000),
            max_message_text: Some(MessageTextLimit {
                value: 500_000,
                unit: TextUnit::Characters,
            }),
        },
        pricing: Some(ModelPricing {
            currency: Currency::Usd,
            price_version: String::from("2027-01-01"),
            input_per_token: Some(MoneyAmount::from_decimal_str("0.000002")?),
            output_per_token: Some(MoneyAmount::from_decimal_str("0.00001")?),
            cached_input_per_token: Some(MoneyAmount::from_decimal_str("0.0000002")?),
            cache_write_per_token: Some(MoneyAmount::from_decimal_str("0.0000025")?),
            audio_input_per_token: Some(MoneyAmount::from_decimal_str("0.00002")?),
            image_input_per_token: Some(MoneyAmount::from_decimal_str("0.000005")?),
            cached_audio_input_per_token: Some(MoneyAmount::from_decimal_str("0.000002")?),
            cached_image_input_per_token: Some(MoneyAmount::from_decimal_str("0.0000005")?),
            audio_output_per_token: Some(MoneyAmount::from_decimal_str("0.00004")?),
            per_request: Some(MoneyAmount::from_decimal_str("0.001")?),
            long_context: Some(LongContextPricing {
                boundary_tokens: 128_000,
                input_per_token: Some(MoneyAmount::from_decimal_str("0.000004")?),
                output_per_token: Some(MoneyAmount::from_decimal_str("0.00002")?),
                cached_input_per_token: None,
                cache_write_per_token: None,
            }),
        }),
    })
}

#[test]
fn migration_v66_upgrades_v65_database_and_preserves_existing_rows() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-migration-v66")?;
    let db_path = dir.path.join("state.db");
    {
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        apply_migrations(
            &mut connection,
            MIGRATIONS,
            &crate::build_permission_registry()?,
        )?;
        let _inserted_project: usize = connection.execute(
            "INSERT INTO projects (id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at)
             VALUES ('p1', 'Demo', '/tmp/demo', 'local', NULL, 0, 1000, 1000);",
            [],
        )?;
        let _inserted_model: usize = connection.execute(
            "INSERT INTO manager_catalog_models
                (harness, model_id, name, provider, context, default_effort, sort_order, updated_at)
             VALUES ('cc', 'claude-sonnet', 'Claude Sonnet', 'anthropic', '200k', 'medium', 0, 1000);",
            [],
        )?;
        let _inserted_effort: usize = connection.execute(
            "INSERT INTO manager_catalog_model_efforts (harness, model_id, effort, sort_order)
             VALUES ('cc', 'claude-sonnet', 'medium', 0);",
            [],
        )?;
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(67));

    let models = store.list_catalog_models()?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "claude-sonnet");
    assert_eq!(models[0].supported_efforts, vec![ReasoningEffort::Medium]);

    let with_meta = store.list_catalog_models_with_metadata()?;
    assert_eq!(with_meta.len(), 1);
    assert_eq!(with_meta[0].metadata, None);
    Ok(())
}

#[test]
fn catalog_model_metadata_round_trips_and_cascades_on_model_replace() -> Result<(), Box<dyn Error>>
{
    let dir = TempDirGuard::new("beamshift-catalog-metadata")?;
    let store = SqliteStore::open(&dir.path)?;
    let harness = HarnessId::parse("openrouter")?;

    let model = CatalogModel {
        harness: harness.clone(),
        id: String::from("openai/gpt-5"),
        name: String::from("GPT-5"),
        provider: Some(String::from("openai")),
        context: Some(String::from("200k")),
        default_effort: ReasoningEffort::High,
        supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
    };
    let metadata = sample_catalog_metadata()?;

    let replaced = store.replace_harness_models_with_metadata_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[model.with_metadata(Some(metadata.clone()))],
    )?;
    assert!(replaced);
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/gpt-5")?,
        Some(metadata.clone())
    );
    assert_eq!(
        store.list_catalog_models_with_metadata()?[0].metadata,
        Some(metadata.clone())
    );

    let mut updated_meta = metadata;
    updated_meta.capabilities.max_images_per_request = Some(8);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness.clone(),
        model_id: String::from("openai/gpt-5"),
        metadata: updated_meta.clone(),
    })?;
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/gpt-5")?,
        Some(updated_meta)
    );

    let cleared =
        store.replace_harness_models_if_allowed(&harness, CatalogWriteGate::Unconditional, &[])?;
    assert!(cleared);
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/gpt-5")?,
        None
    );
    Ok(())
}

#[test]
fn provider_instances_and_protected_secrets_round_trip_and_cascade() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-provider-instances")?;
    let store = SqliteStore::open(&dir.path)?;

    let id = ProviderInstanceId::parse("openrouter-prod")?;
    let instance = NewProviderInstance {
        id: id.clone(),
        kind: ProviderKind::OpenRouter,
        display_name: String::from("OpenRouter Prod"),
        enabled: true,
        config: ProviderInstanceConfig {
            base_url: NormalizedBaseUrl::parse("https://openrouter.ai/api/v1/")?,
            custom_headers: vec![
                ProviderHeader::try_new("HTTP-Referer", "https://beamshift.local")?,
                ProviderHeader::try_new("X-Title", "Beamshift")?,
            ],
            default_wire_format: Some(WireFormat::Responses),
            declared_capabilities: Some(DeclaredCapabilities {
                supports_native_pdf: Some(true),
                max_images_per_request: Some(10),
                max_message_text: Some(MessageTextLimit {
                    value: 200_000,
                    unit: TextUnit::Bytes,
                }),
                ..DeclaredCapabilities::default()
            }),
        },
        api_key: Some(SecretString::new("sk-or-v1-secret9876")),
    };

    let saved = store.upsert_provider_instance(&instance)?;
    assert_eq!(saved.id, id);
    assert_eq!(saved.kind, ProviderKind::OpenRouter);
    assert_eq!(
        saved.config.base_url.as_str(),
        "https://openrouter.ai/api/v1"
    );
    assert_eq!(saved.config.custom_headers.len(), 2);
    assert!(saved.has_api_key);
    assert_eq!(saved.api_key_preview.as_deref(), Some("sk-...9876"));

    let secret = store.get_provider_instance_secret(&id)?;
    assert_eq!(
        secret.as_ref().map(SecretString::expose_secret),
        Some("sk-or-v1-secret9876")
    );

    assert!(store.set_provider_instance_secret(&id, None)?);
    let reloaded = store.get_provider_instance(&id)?;
    assert!(reloaded.as_ref().is_some_and(|rec| !rec.has_api_key));
    assert_eq!(store.get_provider_instance_secret(&id)?, None);

    assert!(store.delete_provider_instance(&id)?);
    assert_eq!(store.get_provider_instance(&id)?, None);
    assert_eq!(store.list_provider_instances()?.len(), 0);
    Ok(())
}

#[test]
fn llm_ledger_blocks_round_trip() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-llm-ledger-blocks")?;
    let store = SqliteStore::open(&dir.path)?;
    let project = store.create_project(&NewProject {
        id: ProjectId::new("llm-test"),
        name: String::from("LLM Test"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let conv = store.create_conversation(&project.id)?;

    let learned = LearnedCapabilityLimits {
        max_images_per_request: Some(4),
        disabled_features: BTreeSet::from([CapabilityFeature::PromptCaching]),
        excluded_input_modalities: BTreeSet::from([Modality::Audio]),
        ..LearnedCapabilityLimits::default()
    };
    let catalog = CatalogCapabilityRecord {
        source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text, Modality::Image, Modality::Audio]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            supported_wire_formats: BTreeSet::from([WireFormat::Responses]),
            features: BTreeSet::from([
                CapabilityFeature::ToolCalls,
                CapabilityFeature::PromptCaching,
                CapabilityFeature::NativePdf,
            ]),
            max_images_per_request: Some(12),
            context_window: Some(128_000),
            ..ModelCapabilities::default()
        },
    };
    let resolved =
        resolve_capabilities(WireFormat::Responses, None, Some(&catalog), Some(&learned));
    let cap_block = ModelCapabilityBlock {
        provider_instance_id: Some(ProviderInstanceId::parse("openrouter-prod")?),
        model_id: String::from("openai/gpt-5"),
        wire_format: resolved.wire_format,
        capabilities: resolved.capabilities,
        learned_limits: learned,
        sources: resolved.sources,
    };
    let refusal_block = ReasoningRefusalBlock {
        origin: ReasoningOrigin::try_new("openrouter", "openai/o3")?,
        reason: Some(String::from("encrypted reasoning token rejected")),
    };

    let placed = store.append_blocks(
        conv.id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Hello"),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::ModelCapability(Box::new(cap_block.clone()))),
            NewBlock::hidden(BlockPayload::ReasoningRefusal(refusal_block.clone())),
            NewBlock::hidden(BlockPayload::ContextCompaction(ContextCompactionBlock {
                cut_block_id: BlockRef::InBatch(0),
                summary: String::from("Compacted turn 1"),
                trigger: CompactionCause::Automatic,
                outcome: CompactionOutcome::Succeeded,
                structured_state: Some(CompactionStructuredState {
                    goal: Some(String::from("Ship #426")),
                    completed_steps: vec![String::from("Step 1"), String::from("Step 2")],
                    open_questions: vec![String::from("Check perf")],
                    key_files: vec![String::from("crates/ledger/src/projection/fold.rs")],
                }),
            })),
        ],
    )?;

    let blocks = store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 4);
    assert_eq!(
        blocks[1].payload,
        BlockPayload::ModelCapability(Box::new(cap_block))
    );
    assert_eq!(
        blocks[2].payload,
        BlockPayload::ReasoningRefusal(refusal_block)
    );
    assert_eq!(
        blocks[3].payload,
        BlockPayload::ContextCompaction(ContextCompactionBlock {
            cut_block_id: placed[0],
            summary: String::from("Compacted turn 1"),
            trigger: CompactionCause::Automatic,
            outcome: CompactionOutcome::Succeeded,
            structured_state: Some(CompactionStructuredState {
                goal: Some(String::from("Ship #426")),
                completed_steps: vec![String::from("Step 1"), String::from("Step 2")],
                open_questions: vec![String::from("Check perf")],
                key_files: vec![String::from("crates/ledger/src/projection/fold.rs")],
            }),
        })
    );
    Ok(())
}

#[test]
fn block_request_usage_round_trips_and_enforces_conversation_membership()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-request-usage")?;
    let store = SqliteStore::open(&dir.path)?;
    let project = store.create_project(&NewProject {
        id: ProjectId::new("usage-test"),
        name: String::from("Usage Test"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let conv = store.create_conversation(&project.id)?;
    let placed = store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Hello"),
            queued_from: None,
        })],
    )?;

    let usage_record = BlockRequestUsageRecord {
        block_id: placed[0],
        response_id: Some(String::from("resp_abc123")),
        usage: RequestUsage {
            input_tokens: 1000,
            output_tokens: 250,
            reasoning_tokens: Some(100),
            cached_input: Some(400),
            cache_write: Some(50),
            audio_input: Some(100),
            image_input: Some(200),
            cached_audio_input: Some(20),
            cached_image_input: Some(30),
            audio_output: Some(40),
            reported_cost: Some(ReportedCost {
                currency: Currency::Usd,
                amount: MoneyAmount::from_decimal_str("0.012345")?,
            }),
            history_characters: Some(9500),
            price_version: Some(String::from("2027-01-01")),
            input_modality_incomplete: false,
        },
    };
    store.attach_block_request_usage(conv.id, &usage_record)?;
    assert_eq!(
        store.get_block_request_usage(conv.id, placed[0])?,
        Some(usage_record.clone())
    );
    assert_eq!(
        store.list_conversation_request_usage(conv.id)?,
        vec![usage_record]
    );

    let other_conv = store.create_conversation(&project.id)?;
    assert_eq!(
        store.get_block_request_usage(other_conv.id, placed[0])?,
        None
    );
    let cross_conv_err = store.attach_block_request_usage(
        other_conv.id,
        &BlockRequestUsageRecord {
            block_id: placed[0],
            response_id: None,
            usage: RequestUsage::default(),
        },
    );
    assert!(cross_conv_err.is_err());
    assert_eq!(
        store.get_block_request_usage(conv.id, BlockId::new(999_999))?,
        None
    );
    Ok(())
}
