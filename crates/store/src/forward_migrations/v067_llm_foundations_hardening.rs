// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::store::{Migration, SchemaVersion};

pub const V067_LLM_FOUNDATIONS_HARDENING: Migration = Migration {
    version: SchemaVersion::new(67),
    name: "harden_llm_foundations_tables",
    sql: "ALTER TABLE provider_instances ADD COLUMN api_key_preview TEXT CHECK (api_key_preview IS NULL OR length(trim(api_key_preview)) > 0);
    UPDATE provider_instances
    SET api_key_preview = (
        SELECT CASE
            WHEN length(s.api_key) <= 12 THEN '****'
            ELSE substr(s.api_key, 1, 3) || '...' || substr(s.api_key, -4)
        END
        FROM provider_instance_secrets AS s
        WHERE s.provider_instance_id = provider_instances.id
    )
    WHERE EXISTS (
        SELECT 1 FROM provider_instance_secrets AS s
        WHERE s.provider_instance_id = provider_instances.id
    );
    ALTER TABLE provider_instance_declared_capabilities ADD COLUMN has_input_modalities INTEGER NOT NULL DEFAULT 0 CHECK (has_input_modalities IN (0, 1));
    ALTER TABLE provider_instance_declared_capabilities ADD COLUMN has_output_modalities INTEGER NOT NULL DEFAULT 0 CHECK (has_output_modalities IN (0, 1));
    ALTER TABLE provider_instance_declared_capabilities ADD COLUMN has_request_kinds INTEGER NOT NULL DEFAULT 0 CHECK (has_request_kinds IN (0, 1));
    ALTER TABLE provider_instance_declared_capabilities ADD COLUMN has_supported_wire_formats INTEGER NOT NULL DEFAULT 0 CHECK (has_supported_wire_formats IN (0, 1));
    ALTER TABLE provider_instance_declared_capabilities ADD COLUMN has_specializations INTEGER NOT NULL DEFAULT 0 CHECK (has_specializations IN (0, 1));
    CREATE TABLE provider_instance_declared_sets (
        provider_instance_id TEXT NOT NULL REFERENCES provider_instance_declared_capabilities(provider_instance_id) ON DELETE CASCADE,
        set_kind TEXT NOT NULL CHECK (set_kind IN (
            'input_modality',
            'output_modality',
            'request_kind',
            'wire_format',
            'specialization'
        )),
        value TEXT NOT NULL CHECK (length(trim(value)) > 0),
        PRIMARY KEY (provider_instance_id, set_kind, value),
        CHECK (
            (set_kind IN ('input_modality', 'output_modality') AND value IN ('text', 'image', 'document', 'audio', 'video', 'vector'))
            OR (set_kind = 'request_kind' AND value IN ('chat', 'decision', 'embedding', 'speech', 'transcription', 'voice_call'))
            OR (set_kind = 'wire_format' AND value IN ('chat_completions', 'responses', 'decisions'))
            OR (set_kind = 'specialization' AND value IN ('general', 'coding', 'reasoning', 'fast', 'embedding', 'audio', 'decision'))
        )
    ) STRICT;",
    disables_foreign_keys: false,
};
