// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::store::{Migration, SchemaVersion};

pub const V066_LLM_FOUNDATIONS: Migration = Migration {
    version: SchemaVersion::new(66),
    name: "create_llm_foundations_tables",
    sql: "CREATE TABLE catalog_model_metadata (
        harness TEXT NOT NULL,
        model_id TEXT NOT NULL,
        capability_source TEXT NOT NULL CHECK (capability_source IN ('fetched', 'inferred', 'declared', 'learned', 'wire_format')),
        supports_tool_calls INTEGER NOT NULL DEFAULT 0 CHECK (supports_tool_calls IN (0, 1)),
        supports_structured_output INTEGER NOT NULL DEFAULT 0 CHECK (supports_structured_output IN (0, 1)),
        supports_reasoning INTEGER NOT NULL DEFAULT 0 CHECK (supports_reasoning IN (0, 1)),
        supports_native_pdf INTEGER NOT NULL DEFAULT 0 CHECK (supports_native_pdf IN (0, 1)),
        supports_prompt_caching INTEGER NOT NULL DEFAULT 0 CHECK (supports_prompt_caching IN (0, 1)),
        priced INTEGER NOT NULL DEFAULT 0 CHECK (priced IN (0, 1)),
        context_window INTEGER CHECK (context_window IS NULL OR context_window > 0),
        max_output_tokens INTEGER CHECK (max_output_tokens IS NULL OR max_output_tokens > 0),
        max_images_per_request INTEGER CHECK (max_images_per_request IS NULL OR max_images_per_request >= 0),
        max_images_and_documents_per_request INTEGER CHECK (max_images_and_documents_per_request IS NULL OR max_images_and_documents_per_request >= 0),
        max_image_bytes INTEGER CHECK (max_image_bytes IS NULL OR max_image_bytes > 0),
        max_pdf_bytes INTEGER CHECK (max_pdf_bytes IS NULL OR max_pdf_bytes > 0),
        max_pdf_pages INTEGER CHECK (max_pdf_pages IS NULL OR max_pdf_pages > 0),
        max_request_media_bytes INTEGER CHECK (max_request_media_bytes IS NULL OR max_request_media_bytes > 0),
        max_message_text_value INTEGER CHECK (max_message_text_value IS NULL OR max_message_text_value > 0),
        max_message_text_unit TEXT CHECK (max_message_text_unit IS NULL OR max_message_text_unit IN ('characters', 'bytes', 'tokens')),
        pricing_currency TEXT CHECK (pricing_currency IS NULL OR pricing_currency IN ('usd', 'eur', 'gbp', 'jpy', 'credits')),
        price_version TEXT CHECK (price_version IS NULL OR length(trim(price_version)) > 0),
        price_input_picos INTEGER CHECK (price_input_picos IS NULL OR price_input_picos >= 0),
        price_output_picos INTEGER CHECK (price_output_picos IS NULL OR price_output_picos >= 0),
        price_cached_input_picos INTEGER CHECK (price_cached_input_picos IS NULL OR price_cached_input_picos >= 0),
        price_cache_write_picos INTEGER CHECK (price_cache_write_picos IS NULL OR price_cache_write_picos >= 0),
        price_audio_input_picos INTEGER CHECK (price_audio_input_picos IS NULL OR price_audio_input_picos >= 0),
        price_image_input_picos INTEGER CHECK (price_image_input_picos IS NULL OR price_image_input_picos >= 0),
        price_cached_audio_input_picos INTEGER CHECK (price_cached_audio_input_picos IS NULL OR price_cached_audio_input_picos >= 0),
        price_cached_image_input_picos INTEGER CHECK (price_cached_image_input_picos IS NULL OR price_cached_image_input_picos >= 0),
        price_audio_output_picos INTEGER CHECK (price_audio_output_picos IS NULL OR price_audio_output_picos >= 0),
        price_per_request_picos INTEGER CHECK (price_per_request_picos IS NULL OR price_per_request_picos >= 0),
        long_context_boundary INTEGER CHECK (long_context_boundary IS NULL OR long_context_boundary > 0),
        long_context_input_picos INTEGER CHECK (long_context_input_picos IS NULL OR long_context_input_picos >= 0),
        long_context_output_picos INTEGER CHECK (long_context_output_picos IS NULL OR long_context_output_picos >= 0),
        long_context_cached_input_picos INTEGER CHECK (long_context_cached_input_picos IS NULL OR long_context_cached_input_picos >= 0),
        long_context_cache_write_picos INTEGER CHECK (long_context_cache_write_picos IS NULL OR long_context_cache_write_picos >= 0),
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (harness, model_id),
        FOREIGN KEY (harness, model_id) REFERENCES manager_catalog_models(harness, model_id) ON DELETE CASCADE,
        CHECK ((max_message_text_value IS NULL) = (max_message_text_unit IS NULL)),
        CHECK ((pricing_currency IS NULL) = (price_version IS NULL)),
        CHECK (
            long_context_boundary IS NOT NULL
            OR (
                long_context_input_picos IS NULL
                AND long_context_output_picos IS NULL
                AND long_context_cached_input_picos IS NULL
                AND long_context_cache_write_picos IS NULL
            )
        )
    ) STRICT;
    CREATE TABLE catalog_model_modalities (
        harness TEXT NOT NULL,
        model_id TEXT NOT NULL,
        direction TEXT NOT NULL CHECK (direction IN ('input', 'output')),
        modality TEXT NOT NULL CHECK (modality IN ('text', 'image', 'document', 'audio', 'video', 'vector')),
        PRIMARY KEY (harness, model_id, direction, modality),
        FOREIGN KEY (harness, model_id) REFERENCES catalog_model_metadata(harness, model_id) ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE catalog_model_request_kinds (
        harness TEXT NOT NULL,
        model_id TEXT NOT NULL,
        request_kind TEXT NOT NULL CHECK (request_kind IN ('chat', 'decision', 'embedding', 'speech', 'transcription', 'voice_call')),
        PRIMARY KEY (harness, model_id, request_kind),
        FOREIGN KEY (harness, model_id) REFERENCES catalog_model_metadata(harness, model_id) ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE catalog_model_wire_formats (
        harness TEXT NOT NULL,
        model_id TEXT NOT NULL,
        wire_format TEXT NOT NULL CHECK (wire_format IN ('chat_completions', 'responses', 'decisions')),
        PRIMARY KEY (harness, model_id, wire_format),
        FOREIGN KEY (harness, model_id) REFERENCES catalog_model_metadata(harness, model_id) ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE catalog_model_specializations (
        harness TEXT NOT NULL,
        model_id TEXT NOT NULL,
        specialization TEXT NOT NULL CHECK (specialization IN ('general', 'coding', 'reasoning', 'fast', 'embedding', 'audio', 'decision')),
        PRIMARY KEY (harness, model_id, specialization),
        FOREIGN KEY (harness, model_id) REFERENCES catalog_model_metadata(harness, model_id) ON DELETE CASCADE
    ) STRICT;
    CREATE TABLE provider_instances (
        id TEXT PRIMARY KEY CHECK (length(trim(id)) > 0),
        kind TEXT NOT NULL CHECK (kind IN ('openai_compatible', 'openrouter')),
        display_name TEXT NOT NULL CHECK (length(trim(display_name)) > 0),
        enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
        base_url TEXT NOT NULL CHECK (length(trim(base_url)) > 0),
        default_wire_format TEXT CHECK (default_wire_format IS NULL OR default_wire_format IN ('chat_completions', 'responses', 'decisions')),
        created_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE provider_instance_headers (
        provider_instance_id TEXT NOT NULL REFERENCES provider_instances(id) ON DELETE CASCADE,
        sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
        header_name TEXT NOT NULL CHECK (length(trim(header_name)) > 0),
        header_value TEXT NOT NULL,
        PRIMARY KEY (provider_instance_id, sort_order),
        UNIQUE (provider_instance_id, header_name)
    ) STRICT;
    CREATE TABLE provider_instance_declared_capabilities (
        provider_instance_id TEXT PRIMARY KEY REFERENCES provider_instances(id) ON DELETE CASCADE,
        supports_tool_calls INTEGER CHECK (supports_tool_calls IS NULL OR supports_tool_calls IN (0, 1)),
        supports_structured_output INTEGER CHECK (supports_structured_output IS NULL OR supports_structured_output IN (0, 1)),
        supports_reasoning INTEGER CHECK (supports_reasoning IS NULL OR supports_reasoning IN (0, 1)),
        supports_native_pdf INTEGER CHECK (supports_native_pdf IS NULL OR supports_native_pdf IN (0, 1)),
        supports_prompt_caching INTEGER CHECK (supports_prompt_caching IS NULL OR supports_prompt_caching IN (0, 1)),
        priced INTEGER CHECK (priced IS NULL OR priced IN (0, 1)),
        context_window INTEGER CHECK (context_window IS NULL OR context_window > 0),
        max_output_tokens INTEGER CHECK (max_output_tokens IS NULL OR max_output_tokens > 0),
        max_images_per_request INTEGER CHECK (max_images_per_request IS NULL OR max_images_per_request >= 0),
        max_images_and_documents_per_request INTEGER CHECK (max_images_and_documents_per_request IS NULL OR max_images_and_documents_per_request >= 0),
        max_image_bytes INTEGER CHECK (max_image_bytes IS NULL OR max_image_bytes > 0),
        max_pdf_bytes INTEGER CHECK (max_pdf_bytes IS NULL OR max_pdf_bytes > 0),
        max_pdf_pages INTEGER CHECK (max_pdf_pages IS NULL OR max_pdf_pages > 0),
        max_request_media_bytes INTEGER CHECK (max_request_media_bytes IS NULL OR max_request_media_bytes > 0),
        max_message_text_value INTEGER CHECK (max_message_text_value IS NULL OR max_message_text_value > 0),
        max_message_text_unit TEXT CHECK (max_message_text_unit IS NULL OR max_message_text_unit IN ('characters', 'bytes', 'tokens')),
        CHECK ((max_message_text_value IS NULL) = (max_message_text_unit IS NULL))
    ) STRICT;
    CREATE TABLE provider_instance_secrets (
        provider_instance_id TEXT PRIMARY KEY REFERENCES provider_instances(id) ON DELETE CASCADE,
        api_key TEXT NOT NULL CHECK (length(api_key) > 0),
        updated_at INTEGER NOT NULL
    ) STRICT;
    CREATE TABLE block_model_capability (
        block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
        provider_instance_id TEXT CHECK (provider_instance_id IS NULL OR length(trim(provider_instance_id)) > 0),
        model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
        wire_format TEXT NOT NULL CHECK (wire_format IN ('chat_completions', 'responses', 'decisions')),
        supports_tool_calls INTEGER NOT NULL CHECK (supports_tool_calls IN (0, 1)),
        supports_structured_output INTEGER NOT NULL CHECK (supports_structured_output IN (0, 1)),
        supports_reasoning INTEGER NOT NULL CHECK (supports_reasoning IN (0, 1)),
        supports_native_pdf INTEGER NOT NULL CHECK (supports_native_pdf IN (0, 1)),
        supports_prompt_caching INTEGER NOT NULL CHECK (supports_prompt_caching IN (0, 1)),
        priced INTEGER NOT NULL CHECK (priced IN (0, 1)),
        context_window INTEGER CHECK (context_window IS NULL OR context_window > 0),
        max_output_tokens INTEGER CHECK (max_output_tokens IS NULL OR max_output_tokens > 0),
        max_images_per_request INTEGER CHECK (max_images_per_request IS NULL OR max_images_per_request >= 0),
        max_images_and_documents_per_request INTEGER CHECK (max_images_and_documents_per_request IS NULL OR max_images_and_documents_per_request >= 0),
        max_image_bytes INTEGER CHECK (max_image_bytes IS NULL OR max_image_bytes > 0),
        max_pdf_bytes INTEGER CHECK (max_pdf_bytes IS NULL OR max_pdf_bytes > 0),
        max_pdf_pages INTEGER CHECK (max_pdf_pages IS NULL OR max_pdf_pages > 0),
        max_request_media_bytes INTEGER CHECK (max_request_media_bytes IS NULL OR max_request_media_bytes > 0),
        max_message_text_value INTEGER CHECK (max_message_text_value IS NULL OR max_message_text_value > 0),
        max_message_text_unit TEXT CHECK (max_message_text_unit IS NULL OR max_message_text_unit IN ('characters', 'bytes', 'tokens')),
        learned_disable_tool_calls INTEGER NOT NULL DEFAULT 0 CHECK (learned_disable_tool_calls IN (0, 1)),
        learned_disable_structured_output INTEGER NOT NULL DEFAULT 0 CHECK (learned_disable_structured_output IN (0, 1)),
        learned_disable_reasoning INTEGER NOT NULL DEFAULT 0 CHECK (learned_disable_reasoning IN (0, 1)),
        learned_disable_native_pdf INTEGER NOT NULL DEFAULT 0 CHECK (learned_disable_native_pdf IN (0, 1)),
        learned_disable_prompt_caching INTEGER NOT NULL DEFAULT 0 CHECK (learned_disable_prompt_caching IN (0, 1)),
        learned_context_window INTEGER CHECK (learned_context_window IS NULL OR learned_context_window > 0),
        learned_max_output_tokens INTEGER CHECK (learned_max_output_tokens IS NULL OR learned_max_output_tokens > 0),
        learned_max_images_per_request INTEGER CHECK (learned_max_images_per_request IS NULL OR learned_max_images_per_request >= 0),
        learned_max_images_and_documents_per_request INTEGER CHECK (learned_max_images_and_documents_per_request IS NULL OR learned_max_images_and_documents_per_request >= 0),
        learned_max_image_bytes INTEGER CHECK (learned_max_image_bytes IS NULL OR learned_max_image_bytes > 0),
        learned_max_pdf_bytes INTEGER CHECK (learned_max_pdf_bytes IS NULL OR learned_max_pdf_bytes > 0),
        learned_max_pdf_pages INTEGER CHECK (learned_max_pdf_pages IS NULL OR learned_max_pdf_pages > 0),
        learned_max_request_media_bytes INTEGER CHECK (learned_max_request_media_bytes IS NULL OR learned_max_request_media_bytes > 0),
        learned_max_message_text_value INTEGER CHECK (learned_max_message_text_value IS NULL OR learned_max_message_text_value > 0),
        learned_max_message_text_unit TEXT CHECK (learned_max_message_text_unit IS NULL OR learned_max_message_text_unit IN ('characters', 'bytes', 'tokens')),
        CHECK ((max_message_text_value IS NULL) = (max_message_text_unit IS NULL)),
        CHECK ((learned_max_message_text_value IS NULL) = (learned_max_message_text_unit IS NULL))
    ) STRICT;
    CREATE TABLE block_model_capability_sets (
        block_id INTEGER NOT NULL REFERENCES block_model_capability(block_id) ON DELETE CASCADE,
        set_kind TEXT NOT NULL CHECK (set_kind IN (
            'input_modality',
            'output_modality',
            'excluded_input_modality',
            'excluded_output_modality',
            'request_kind',
            'wire_format',
            'specialization'
        )),
        value TEXT NOT NULL CHECK (length(trim(value)) > 0),
        PRIMARY KEY (block_id, set_kind, value)
    ) STRICT;
    CREATE TABLE block_model_capability_sources (
        block_id INTEGER NOT NULL REFERENCES block_model_capability(block_id) ON DELETE CASCADE,
        field_name TEXT NOT NULL CHECK (length(trim(field_name)) > 0),
        source TEXT NOT NULL CHECK (source IN ('fetched', 'inferred', 'declared', 'learned', 'wire_format')),
        PRIMARY KEY (block_id, field_name)
    ) STRICT;
    CREATE TABLE block_reasoning_refusal (
        block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
        origin_provider TEXT NOT NULL CHECK (length(trim(origin_provider)) > 0),
        origin_model TEXT NOT NULL CHECK (length(trim(origin_model)) > 0),
        reason TEXT CHECK (reason IS NULL OR length(trim(reason)) > 0)
    ) STRICT;
    CREATE TABLE block_context_compaction (
        block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
        cut_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
        summary TEXT NOT NULL CHECK (length(trim(summary)) > 0),
        trigger_kind TEXT,
        outcome TEXT NOT NULL CHECK (outcome IN ('succeeded', 'partial', 'fallback')),
        goal TEXT
    ) STRICT;
    CREATE TABLE block_context_compaction_items (
        block_id INTEGER NOT NULL REFERENCES block_context_compaction(block_id) ON DELETE CASCADE,
        section TEXT NOT NULL CHECK (section IN ('completed_step', 'open_question', 'key_file')),
        item_order INTEGER NOT NULL CHECK (item_order >= 0),
        value TEXT NOT NULL,
        PRIMARY KEY (block_id, section, item_order)
    ) STRICT;
    CREATE TABLE block_request_usage (
        block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
        response_id TEXT CHECK (response_id IS NULL OR length(trim(response_id)) > 0),
        input_tokens INTEGER NOT NULL CHECK (input_tokens >= 0),
        output_tokens INTEGER NOT NULL CHECK (output_tokens >= 0),
        reasoning_tokens INTEGER CHECK (reasoning_tokens IS NULL OR reasoning_tokens >= 0),
        cached_input INTEGER CHECK (cached_input IS NULL OR cached_input >= 0),
        cache_write INTEGER CHECK (cache_write IS NULL OR cache_write >= 0),
        audio_input INTEGER CHECK (audio_input IS NULL OR audio_input >= 0),
        image_input INTEGER CHECK (image_input IS NULL OR image_input >= 0),
        cached_audio_input INTEGER CHECK (cached_audio_input IS NULL OR cached_audio_input >= 0),
        cached_image_input INTEGER CHECK (cached_image_input IS NULL OR cached_image_input >= 0),
        audio_output INTEGER CHECK (audio_output IS NULL OR audio_output >= 0),
        reported_cost_currency TEXT CHECK (reported_cost_currency IS NULL OR reported_cost_currency IN ('usd', 'eur', 'gbp', 'jpy', 'credits')),
        reported_cost_picos INTEGER CHECK (reported_cost_picos IS NULL OR reported_cost_picos >= 0),
        history_characters INTEGER CHECK (history_characters IS NULL OR history_characters >= 0),
        price_version TEXT CHECK (price_version IS NULL OR length(trim(price_version)) > 0),
        input_modality_incomplete INTEGER NOT NULL DEFAULT 0 CHECK (input_modality_incomplete IN (0, 1)),
        CHECK ((reported_cost_currency IS NULL) = (reported_cost_picos IS NULL))
    ) STRICT;",
    disables_foreign_keys: false,
};
