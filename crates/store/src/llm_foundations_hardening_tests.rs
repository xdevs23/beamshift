// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use beamshift_core::HarnessId;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, BlockRef, BlockRequestUsageRecord, CompactionCause, CompactionOutcome,
    CompactionStructuredState, ContextCompactionBlock, LedgerStore, ModelCapabilityBlock, NewBlock,
    ReasoningEffort, RequestUsageStore, Role,
};
use beamshift_core::llm::{
    CapabilityFeature, CapabilitySource, CapabilitySources, CatalogModelMetadata,
    DeclaredCapabilities, LearnedCapabilityLimits, Modality, ModelCapabilities,
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceId,
    ProviderInstanceStore, ProviderKind, RequestKind, RequestUsage, SecretString, WireFormat,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataStore, CatalogWriteGate, ManagerCatalogStore,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::Connection;

use crate::forward_migrations::all_migrations;
use crate::{
    LedgerError, RowAction, SqliteStore, StoreError, TableChange, apply_migrations,
    configure_connection,
};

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
        drop(fs::remove_dir_all(&self.path));
    }
}

#[test]
fn v67_migration_backfills_api_key_preview_and_round_trips_declared_sets()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-migration-v67")?;
    let db_path = dir.path.join("state.db");
    {
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        let up_to_v66: Vec<_> = all_migrations()
            .into_iter()
            .filter(|m| m.version <= SchemaVersion::new(66))
            .collect();
        apply_migrations(
            &mut connection,
            &up_to_v66,
            &crate::build_permission_registry()?,
        )?;
        assert_eq!(
            connection.execute(
                "INSERT INTO provider_instances (id, kind, display_name, enabled, base_url, created_at, updated_at)
                 VALUES ('p-long', 'openrouter', 'Long Key', 1, 'https://openrouter.ai/api/v1', 100, 100),
                        ('p-short', 'openai_compatible', 'Short Key', 1, 'https://api.example.com/v1', 100, 100);",
                [],
            )?,
            2
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO provider_instance_secrets (provider_instance_id, api_key, updated_at)
                 VALUES ('p-long', 'sk-or-v1-secret9876', 100),
                        ('p-short', 'short-key-12', 100);",
                [],
            )?,
            2
        );
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(67));

    let long_rec = store
        .get_provider_instance(&ProviderInstanceId::parse("p-long")?)?
        .ok_or("missing p-long")?;
    assert!(long_rec.has_api_key);
    assert_eq!(long_rec.api_key_preview.as_deref(), Some("sk-...9876"));

    let short_rec = store
        .get_provider_instance(&ProviderInstanceId::parse("p-short")?)?
        .ok_or("missing p-short")?;
    assert!(short_rec.has_api_key);
    assert_eq!(short_rec.api_key_preview.as_deref(), Some("****"));

    let declared_id = ProviderInstanceId::parse("p-sets")?;
    let declared = DeclaredCapabilities {
        input_modalities: Some(BTreeSet::from([Modality::Text, Modality::Image])),
        output_modalities: Some(BTreeSet::from([Modality::Text])),
        request_kinds: Some(BTreeSet::from([RequestKind::Chat, RequestKind::Decision])),
        supported_wire_formats: Some(BTreeSet::from([
            WireFormat::Responses,
            WireFormat::Decisions,
        ])),
        specializations: Some(BTreeSet::new()),
        supports_reasoning: Some(true),
        ..DeclaredCapabilities::default()
    };
    let saved = store.upsert_provider_instance(&NewProviderInstance {
        id: declared_id.clone(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: String::from("Declared Sets"),
        enabled: true,
        config: ProviderInstanceConfig {
            base_url: NormalizedBaseUrl::parse("https://api.example.com/v1")?,
            custom_headers: Vec::new(),
            default_wire_format: Some(WireFormat::Responses),
            declared_capabilities: Some(declared.clone()),
        },
        api_key: Some(SecretString::new("sk-1234567890abcd")),
    })?;
    assert_eq!(saved.config.declared_capabilities, Some(declared));
    assert_eq!(saved.api_key_preview.as_deref(), Some("sk-...abcd"));

    assert!(store.set_provider_instance_secret(&declared_id, None)?);
    let cleared = store
        .get_provider_instance(&declared_id)?
        .ok_or("missing p-sets")?;
    assert!(!cleared.has_api_key);
    assert_eq!(cleared.api_key_preview, None);
    Ok(())
}

#[test]
fn ordinary_catalog_refresh_preserves_metadata_for_retained_models() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-catalog-preserve")?;
    let store = SqliteStore::open(&dir.path)?;
    let harness = HarnessId::parse("openrouter")?;

    let keep_model = CatalogModel {
        harness: harness.clone(),
        id: String::from("openai/gpt-5"),
        name: String::from("GPT-5"),
        provider: Some(String::from("openai")),
        context: Some(String::from("200k")),
        default_effort: ReasoningEffort::High,
        supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
    };
    let drop_model = CatalogModel {
        harness: harness.clone(),
        id: String::from("openai/old-model"),
        name: String::from("Old"),
        provider: Some(String::from("openai")),
        context: None,
        default_effort: ReasoningEffort::Low,
        supported_efforts: vec![ReasoningEffort::Low],
    };
    let meta = CatalogModelMetadata {
        capability_source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            supported_wire_formats: BTreeSet::from([WireFormat::Responses]),
            features: BTreeSet::from([CapabilityFeature::ToolCalls]),
            context_window: Some(200_000),
            ..ModelCapabilities::default()
        },
        pricing: None,
    };

    assert!(store.replace_harness_models_with_metadata_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[
            keep_model.clone().with_metadata(Some(meta.clone())),
            drop_model.with_metadata(Some(meta.clone())),
        ],
    )?);

    let mut refreshed_keep = keep_model.clone();
    refreshed_keep.name = String::from("GPT-5 Updated");
    assert!(store.replace_harness_models_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[refreshed_keep.clone()],
    )?);
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/gpt-5")?,
        Some(meta.clone())
    );
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/old-model")?,
        None
    );

    assert!(store.replace_harness_models_with_metadata_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[refreshed_keep.with_metadata(None)],
    )?);
    assert_eq!(
        store.get_catalog_model_metadata(&harness, "openai/gpt-5")?,
        Some(meta)
    );
    Ok(())
}

#[test]
fn change_feed_hides_secrets_and_routes_catalog_tables() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-change-catalog")?;
    let store = SqliteStore::open(&dir.path)?;

    let secret_change = TableChange {
        action: RowAction::Insert,
        table: String::from("provider_instance_secrets"),
        rowid: 1,
    };
    assert_eq!(secret_change.topic(), None);
    assert!(
        store
            .resolve_table_change_signals(vec![secret_change])?
            .is_empty()
    );

    for table in [
        "catalog_model_metadata",
        "catalog_model_modalities",
        "catalog_model_request_kinds",
        "catalog_model_wire_formats",
        "catalog_model_specializations",
        "provider_instances",
        "provider_instance_headers",
        "provider_instance_declared_capabilities",
        "provider_instance_declared_sets",
    ] {
        let change = TableChange {
            action: RowAction::Insert,
            table: String::from(table),
            rowid: 1,
        };
        assert_eq!(change.topic(), Some(ChangeTopic::Catalog));
        assert_eq!(
            store.resolve_table_change_signals(vec![change])?,
            vec![ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog
            )]
        );
    }
    Ok(())
}

#[test]
fn change_feed_scopes_llm_child_tables_by_rowid() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-change-scope")?;
    let store = SqliteStore::open(&dir.path)?;

    let proj_a = store.create_project(&NewProject {
        id: ProjectId::new("proj-a"),
        name: String::from("Proj A"),
        root_path: dir.path.join("a").to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let proj_b = store.create_project(&NewProject {
        id: ProjectId::new("proj-b"),
        name: String::from("Proj B"),
        root_path: dir.path.join("b").to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;

    let conv_a = store.create_conversation(&proj_a.id)?;
    drop(store.append_blocks(
        conv_a.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("block 1 in proj-a"),
            queued_from: None,
        })],
    )?);

    let conv_b = store.create_conversation(&proj_b.id)?;
    let cap_block = ModelCapabilityBlock {
        provider_instance_id: None,
        model_id: String::from("openai/gpt-5"),
        wire_format: WireFormat::Responses,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text]),
            ..ModelCapabilities::default()
        },
        learned_limits: LearnedCapabilityLimits::default(),
        sources: CapabilitySources::uniform(CapabilitySource::Fetched),
    };
    drop(store.append_blocks(
        conv_b.id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("block in proj-b"),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::ModelCapability(Box::new(cap_block))),
            NewBlock::hidden(BlockPayload::ContextCompaction(ContextCompactionBlock {
                cut_block_id: BlockRef::InBatch(0),
                summary: String::from("Summary"),
                trigger: CompactionCause::Automatic,
                outcome: CompactionOutcome::Succeeded,
                structured_state: Some(CompactionStructuredState {
                    goal: Some(String::from("Goal")),
                    completed_steps: vec![String::from("Step 1")],
                    open_questions: Vec::new(),
                    key_files: Vec::new(),
                }),
            })),
        ],
    )?);

    for child_table in [
        "block_model_capability_sets",
        "block_model_capability_sources",
        "block_context_compaction_items",
    ] {
        let signals = store.resolve_table_change_signals(vec![TableChange {
            action: RowAction::Insert,
            table: String::from(child_table),
            rowid: 1,
        }])?;
        assert_eq!(
            signals,
            vec![ChangeSignal::scoped(
                ChangeTopic::Ledger,
                ChangeScope::Project(proj_b.id.clone()),
            )]
        );
    }
    Ok(())
}

#[test]
fn request_usage_is_append_only_and_scoped_to_conversation() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-usage-immutable")?;
    let store = SqliteStore::open(&dir.path)?;
    let project = store.create_project(&NewProject {
        id: ProjectId::new("usage-imm"),
        name: String::from("Usage Imm"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let conv = store.create_conversation(&project.id)?;
    let placed = store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Reply"),
            queued_from: None,
        })],
    )?;
    let forked = store.fork_conversation(conv.id)?;
    let unrelated = store.create_conversation(&project.id)?;

    let first = BlockRequestUsageRecord {
        block_id: placed[0],
        response_id: Some(String::from("resp_1")),
        usage: RequestUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..RequestUsage::default()
        },
    };
    store.attach_block_request_usage(conv.id, &first)?;

    assert_eq!(
        store.get_block_request_usage(conv.id, placed[0])?,
        Some(first.clone())
    );
    assert_eq!(
        store.get_block_request_usage(forked.id, placed[0])?,
        Some(first.clone())
    );
    assert_eq!(
        store.get_block_request_usage(unrelated.id, placed[0])?,
        None
    );

    let overwrite = BlockRequestUsageRecord {
        block_id: placed[0],
        response_id: Some(String::from("resp_2")),
        usage: RequestUsage {
            input_tokens: 999,
            output_tokens: 999,
            ..RequestUsage::default()
        },
    };
    let err = store
        .attach_block_request_usage(forked.id, &overwrite)
        .err()
        .ok_or("expected overwrite to fail")?;
    assert!(matches!(
        err,
        StoreError::Ledger(LedgerError::BlockRequestUsageAlreadyRecorded { block_id })
            if block_id == placed[0].as_i64()
    ));
    assert_eq!(
        store.get_block_request_usage(conv.id, placed[0])?,
        Some(first)
    );
    Ok(())
}
