// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::store::{Migration, SchemaVersion};

pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: SchemaVersion::new(1),
        name: "init_schema_migrations",
        sql: "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(2),
        name: "create_projects_table",
        sql: "CREATE TABLE projects (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            root_path TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(3),
        name: "create_goals_tables",
        sql: "CREATE TABLE goals (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            number INTEGER NOT NULL,
            text TEXT NOT NULL,
            priority INTEGER,
            depends_on_id INTEGER REFERENCES goals(id) ON DELETE SET NULL,
            done_evidence TEXT,
            done_at INTEGER,
            cleared_at INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(project_id, number)
        ) STRICT;
        CREATE INDEX idx_goals_project ON goals(project_id);
        CREATE TABLE goal_todos (
            goal_id INTEGER NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
            entry_number TEXT NOT NULL,
            title TEXT NOT NULL,
            attached_at INTEGER NOT NULL,
            PRIMARY KEY(goal_id, entry_number)
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(4),
        name: "create_ideas_table",
        sql: "CREATE TABLE ideas (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            link_kind TEXT NOT NULL,
            entry_number TEXT,
            goal_id INTEGER REFERENCES goals(id) ON DELETE SET NULL,
            was_for_kind TEXT,
            was_for_label TEXT,
            words TEXT NOT NULL,
            recorded_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_ideas_project ON ideas(project_id);
        CREATE INDEX idx_ideas_goal ON ideas(goal_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(5),
        name: "create_ledger_tables",
        sql: "CREATE TABLE conversations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            parent_id INTEGER REFERENCES conversations(id) ON DELETE SET NULL,
            inherited_block_count INTEGER NOT NULL DEFAULT 0,
            last_processed_block_id INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_conversations_project ON conversations(project_id);
        CREATE INDEX idx_conversations_parent ON conversations(parent_id);
        CREATE TABLE blocks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            block_type TEXT NOT NULL,
            frontend_visible INTEGER NOT NULL DEFAULT 1 CHECK (frontend_visible IN (0, 1)),
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE conversation_blocks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            block_id INTEGER NOT NULL REFERENCES blocks(id) ON DELETE CASCADE,
            UNIQUE(conversation_id, block_id)
        ) STRICT;
        CREATE INDEX idx_conversation_blocks_block ON conversation_blocks(block_id);
        CREATE TABLE block_text (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            queued_from INTEGER REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED
        ) STRICT;
        CREATE TABLE block_thinking (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            content TEXT NOT NULL
        ) STRICT;
        CREATE TABLE block_tool_call (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            call_id TEXT NOT NULL,
            name TEXT NOT NULL,
            input TEXT NOT NULL,
            interactive INTEGER NOT NULL CHECK (interactive IN (0, 1))
        ) STRICT;
        CREATE TABLE block_tool_result (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            call_id TEXT NOT NULL,
            source_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
            content TEXT NOT NULL,
            render_version INTEGER NOT NULL CHECK (render_version >= 0)
        ) STRICT;
        CREATE INDEX idx_block_tool_result_source ON block_tool_result(source_block_id);
        CREATE TABLE block_tool_error (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            call_id TEXT NOT NULL,
            source_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
            message TEXT NOT NULL
        ) STRICT;
        CREATE INDEX idx_block_tool_error_source ON block_tool_error(source_block_id);
        CREATE TABLE block_gate_response (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            call_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
            outcome TEXT NOT NULL,
            reason TEXT
        ) STRICT;
        CREATE INDEX idx_block_gate_response_call ON block_gate_response(call_block_id);
        CREATE TABLE block_approval_request (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            call_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
            target TEXT NOT NULL,
            reason TEXT NOT NULL
        ) STRICT;
        CREATE TABLE block_approval_decision (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            for_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED,
            decision TEXT NOT NULL,
            user_reason TEXT,
            system_reason TEXT,
            auto INTEGER NOT NULL CHECK (auto IN (0, 1))
        ) STRICT;
        CREATE INDEX idx_block_approval_decision_for ON block_approval_decision(for_block_id);
        CREATE TABLE block_queued_user (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            content TEXT NOT NULL
        ) STRICT;
        CREATE TABLE block_queued_removed (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            queued_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED
        ) STRICT;
        CREATE TABLE block_status (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            detail TEXT
        ) STRICT;
        CREATE TABLE block_turn_error (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            message TEXT NOT NULL
        ) STRICT;
        CREATE TABLE block_turn_retry (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            for_error_block_id INTEGER NOT NULL REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED
        ) STRICT;
        CREATE TABLE standing_grants (
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            scope_key TEXT NOT NULL,
            mode TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY(project_id, scope_key)
        ) STRICT;
        CREATE TABLE block_streaming_text (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            stream_key TEXT NOT NULL,
            content TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(conversation_id, stream_key)
        ) STRICT;
        CREATE TABLE block_streaming_thinking (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            stream_key TEXT NOT NULL,
            content TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(conversation_id, stream_key)
        ) STRICT;
        CREATE TABLE block_streaming_tool_call (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            stream_key TEXT NOT NULL,
            tool_call_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            content TEXT NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(conversation_id, stream_key)
        ) STRICT;
        CREATE TRIGGER release_unshared_block
        AFTER DELETE ON conversation_blocks
        WHEN NOT EXISTS (SELECT 1 FROM conversation_blocks WHERE block_id = OLD.block_id)
        BEGIN
            DELETE FROM blocks WHERE id = OLD.block_id;
        END;
        CREATE TRIGGER gate_response_once_per_conversation
        BEFORE INSERT ON conversation_blocks
        WHEN EXISTS (
            SELECT 1
            FROM block_gate_response AS incoming
            JOIN block_gate_response AS earlier
                ON earlier.call_block_id = incoming.call_block_id
                AND earlier.block_id <> incoming.block_id
            JOIN conversation_blocks AS member
                ON member.block_id = earlier.block_id
                AND member.conversation_id = NEW.conversation_id
            WHERE incoming.block_id = NEW.block_id
        )
        BEGIN
            SELECT RAISE(ABORT, 'tool call already gated in this conversation');
        END;
        CREATE TRIGGER approval_decision_once_per_conversation
        BEFORE INSERT ON conversation_blocks
        WHEN EXISTS (
            SELECT 1
            FROM block_approval_decision AS incoming
            JOIN block_approval_decision AS earlier
                ON earlier.for_block_id = incoming.for_block_id
                AND earlier.block_id <> incoming.block_id
            JOIN conversation_blocks AS member
                ON member.block_id = earlier.block_id
                AND member.conversation_id = NEW.conversation_id
            WHERE incoming.block_id = NEW.block_id
        )
        BEGIN
            SELECT RAISE(ABORT, 'approval request already decided in this conversation');
        END;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(6),
        name: "replace_goals_and_ideas_with_board_tables",
        sql: "DROP TABLE IF EXISTS ideas;
        DROP TABLE IF EXISTS goal_todos;
        DROP TABLE IF EXISTS goals;
        CREATE TABLE milestones (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_milestones_project ON milestones(project_id);
        CREATE TABLE tasks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            parent_task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
            milestone_id INTEGER REFERENCES milestones(id) ON DELETE SET NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'recorded' CHECK (status IN ('recorded', 'ready', 'in_progress', 'done')),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (parent_task_id IS NULL OR parent_task_id <> id)
        ) STRICT;
        CREATE INDEX idx_tasks_project ON tasks(project_id);
        CREATE INDEX idx_tasks_milestone ON tasks(milestone_id);
        CREATE INDEX idx_tasks_parent ON tasks(parent_task_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(7),
        name: "create_auth_tables",
        sql: "CREATE TABLE auth_tokens (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            token_hash TEXT NOT NULL UNIQUE,
            expires_at INTEGER NOT NULL,
            used_at INTEGER,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_auth_tokens_expires ON auth_tokens(expires_at);
        CREATE TABLE auth_sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            token_hash TEXT NOT NULL UNIQUE,
            expires_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_auth_sessions_expires ON auth_sessions(expires_at);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(8),
        name: "create_task_relations_and_milestone_dependencies",
        sql: "CREATE TABLE task_relations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            from_task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            to_task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('depends_on', 'related_to', 'duplicates')),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (from_task_id <> to_task_id),
            UNIQUE(from_task_id, to_task_id, kind)
        ) STRICT;
        CREATE INDEX idx_task_relations_project ON task_relations(project_id);
        CREATE INDEX idx_task_relations_from ON task_relations(from_task_id);
        CREATE INDEX idx_task_relations_to ON task_relations(to_task_id);
        CREATE TABLE milestone_dependencies (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            milestone_id INTEGER NOT NULL REFERENCES milestones(id) ON DELETE CASCADE,
            depends_on_milestone_id INTEGER NOT NULL REFERENCES milestones(id) ON DELETE CASCADE,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (milestone_id <> depends_on_milestone_id),
            UNIQUE(milestone_id, depends_on_milestone_id)
        ) STRICT;
        CREATE INDEX idx_milestone_deps_project ON milestone_dependencies(project_id);
        CREATE INDEX idx_milestone_deps_milestone ON milestone_dependencies(milestone_id);
        CREATE INDEX idx_milestone_deps_target ON milestone_dependencies(depends_on_milestone_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(9),
        name: "create_task_snippets",
        sql: "CREATE TABLE task_snippets (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            content TEXT NOT NULL CHECK (length(trim(content)) > 0),
            source TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_task_snippets_project_task ON task_snippets(project_id, task_id, id);
        CREATE INDEX idx_task_snippets_task ON task_snippets(task_id, id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(10),
        name: "create_board_drafts",
        sql: "CREATE TABLE board_drafts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
            milestone_id INTEGER REFERENCES milestones(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('design', 'technical')),
            title TEXT NOT NULL CHECK (length(trim(title)) > 0),
            file_path TEXT NOT NULL CHECK (length(trim(file_path)) > 0),
            author TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'waiting' CHECK (status IN ('waiting', 'approved', 'rejected', 'dismissed')),
            feedback TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            decided_at INTEGER,
            CHECK ((task_id IS NOT NULL) <> (milestone_id IS NOT NULL)),
            CHECK (status <> 'rejected' OR length(trim(feedback)) > 0)
        ) STRICT;
        CREATE INDEX idx_board_drafts_project ON board_drafts(project_id, id);
        CREATE INDEX idx_board_drafts_task ON board_drafts(task_id, id);
        CREATE INDEX idx_board_drafts_milestone ON board_drafts(milestone_id, id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(11),
        name: "create_host_command_requests",
        sql: "CREATE TABLE host_command_requests (
            id TEXT PRIMARY KEY,
            vm_id TEXT NOT NULL DEFAULT '',
            project TEXT NOT NULL DEFAULT '',
            cwd TEXT NOT NULL DEFAULT '',
            description TEXT NOT NULL DEFAULT '',
            reason TEXT NOT NULL DEFAULT '',
            command TEXT NOT NULL DEFAULT '',
            detached INTEGER NOT NULL DEFAULT 0 CHECK (detached IN (0, 1)),
            prompt_kind TEXT CHECK (prompt_kind IS NULL OR prompt_kind IN ('input', 'notification')),
            prompt_text TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'denied', 'answered', 'cancelled', 'expired')),
            deny_reason TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            decided_at INTEGER
        ) STRICT;
        CREATE INDEX idx_host_commands_status_created ON host_command_requests(status, created_at DESC);
        CREATE INDEX idx_host_commands_decided ON host_command_requests(decided_at DESC);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(12),
        name: "create_block_conversation_config",
        sql: "CREATE TABLE block_conversation_config (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            model TEXT NOT NULL CHECK (length(trim(model)) > 0),
            reasoning_effort TEXT NOT NULL CHECK (reasoning_effort IN ('none', 'low', 'medium', 'high', 'maximum'))
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(13),
        name: "upgrade_board_level_two",
        sql: "CREATE TEMP TABLE _tasks_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _tasks_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'tasks'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM tasks), 0) AS seq
        );
        CREATE TABLE tasks_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            parent_task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
            milestone_id INTEGER REFERENCES milestones(id) ON DELETE SET NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'recorded' CHECK (status IN ('recorded', 'ready', 'in_progress', 'in_review', 'done')),
            track TEXT NOT NULL DEFAULT 'manual' CHECK (track IN ('manual', 'orchestrated')),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (parent_task_id IS NULL OR parent_task_id <> id)
        ) STRICT;
        INSERT INTO tasks_next (
            id, project_id, parent_task_id, milestone_id, title, description, status, track, created_at, updated_at
        )
        SELECT id, project_id, parent_task_id, milestone_id, title, description, status, 'manual', created_at, updated_at
        FROM tasks;
        DROP TABLE tasks;
        ALTER TABLE tasks_next RENAME TO tasks;
        DELETE FROM sqlite_sequence WHERE name = 'tasks';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'tasks', seq FROM _tasks_seq_backup WHERE seq > 0;
        DROP TABLE _tasks_seq_backup;
        CREATE INDEX idx_tasks_project ON tasks(project_id);
        CREATE INDEX idx_tasks_milestone ON tasks(milestone_id);
        CREATE INDEX idx_tasks_parent ON tasks(parent_task_id);
        CREATE TABLE task_comments (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            parent_comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL DEFAULT '',
            body TEXT NOT NULL CHECK (length(trim(body)) > 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (parent_comment_id IS NULL OR parent_comment_id <> id)
        ) STRICT;
        CREATE INDEX idx_task_comments_task ON task_comments(task_id, id);
        CREATE TABLE task_evidence (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('command', 'file', 'link', 'note')),
            title TEXT NOT NULL CHECK (length(trim(title)) > 0),
            summary TEXT NOT NULL DEFAULT '',
            reference TEXT NOT NULL DEFAULT '',
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_task_evidence_task ON task_evidence(task_id, id);
        CREATE TABLE task_requests (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            question TEXT NOT NULL CHECK (length(trim(question)) > 0),
            status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'answered', 'dismissed')),
            answer TEXT NOT NULL DEFAULT '',
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            resolved_at INTEGER,
            CHECK (status <> 'answered' OR length(trim(answer)) > 0),
            CHECK ((status = 'open' AND resolved_at IS NULL) OR (status <> 'open' AND resolved_at IS NOT NULL))
        ) STRICT;
        CREATE INDEX idx_task_requests_task ON task_requests(task_id, id);",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(14),
        name: "add_managed_git_projects_and_worktrees",
        sql: "ALTER TABLE projects ADD COLUMN source_kind TEXT NOT NULL DEFAULT 'local' CHECK (source_kind IN ('local', 'managed_git'));
        ALTER TABLE projects ADD COLUMN remote_url TEXT CHECK (remote_url IS NULL OR length(trim(remote_url)) > 0);
        CREATE TABLE project_worktrees (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            branch TEXT CHECK (branch IS NULL OR length(trim(branch)) > 0),
            path TEXT NOT NULL UNIQUE CHECK (length(trim(path)) > 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_project_worktrees_project ON project_worktrees(project_id, updated_at DESC);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(15),
        name: "add_board_draft_stored_file",
        sql: "ALTER TABLE board_drafts ADD COLUMN stored_file TEXT CHECK (stored_file IS NULL OR (length(trim(stored_file)) > 0 AND length(stored_file) <= 128 AND instr(stored_file, '/') = 0 AND instr(stored_file, '\\') = 0 AND instr(stored_file, '..') = 0));",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(16),
        name: "expand_reasoning_effort_levels",
        sql: "CREATE TABLE block_conversation_config_next (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            model TEXT NOT NULL CHECK (length(trim(model)) > 0),
            reasoning_effort TEXT NOT NULL CHECK (reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum'))
        ) STRICT;
        INSERT INTO block_conversation_config_next (block_id, harness, model, reasoning_effort)
        SELECT block_id, harness, model, reasoning_effort
        FROM block_conversation_config;
        DROP TABLE block_conversation_config;
        ALTER TABLE block_conversation_config_next RENAME TO block_conversation_config;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(17),
        name: "create_manager_catalog_tables",
        sql: "CREATE TABLE manager_catalog_models (
            harness TEXT NOT NULL CHECK (harness IN ('cc', 'agy', 'pi')),
            model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            context TEXT CHECK (context IS NULL OR length(trim(context)) > 0),
            default_effort TEXT NOT NULL CHECK (default_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (harness, model_id)
        ) STRICT;
        CREATE TABLE manager_catalog_model_efforts (
            harness TEXT NOT NULL,
            model_id TEXT NOT NULL,
            effort TEXT NOT NULL CHECK (effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            PRIMARY KEY (harness, model_id, effort),
            FOREIGN KEY (harness, model_id) REFERENCES manager_catalog_models(harness, model_id) ON DELETE CASCADE
        ) STRICT;
        CREATE INDEX idx_manager_catalog_models_order ON manager_catalog_models(harness, sort_order, model_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(18),
        name: "create_manager_sessions_table",
        sql: "CREATE TABLE manager_sessions (
            conversation_id INTEGER PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
            harness TEXT NOT NULL CHECK (harness IN ('cc', 'agy', 'pi')),
            harness_session_id TEXT CHECK (harness_session_id IS NULL OR length(trim(harness_session_id)) > 0),
            vm_id TEXT CHECK (vm_id IS NULL OR length(trim(vm_id)) > 0),
            updated_at INTEGER NOT NULL
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(19),
        name: "create_harness_consent_table",
        sql: "CREATE TABLE harness_consent (
            harness TEXT PRIMARY KEY CHECK (harness IN ('cc', 'agy', 'pi')),
            allowed INTEGER NOT NULL CHECK (allowed IN (0, 1)),
            updated_at INTEGER NOT NULL
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(20),
        name: "subtask_nullable_stored_status",
        sql: "CREATE TEMP TABLE _tasks_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _tasks_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'tasks'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM tasks), 0) AS seq
        );
        CREATE TABLE tasks_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            parent_task_id INTEGER REFERENCES tasks(id) ON DELETE CASCADE,
            milestone_id INTEGER REFERENCES milestones(id) ON DELETE SET NULL,
            title TEXT NOT NULL,
            description TEXT NOT NULL DEFAULT '',
            status TEXT,
            track TEXT NOT NULL DEFAULT 'manual' CHECK (track IN ('manual', 'orchestrated')),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (parent_task_id IS NULL OR parent_task_id <> id),
            CHECK (
                status IS NULL
                OR (parent_task_id IS NULL AND status IN ('recorded', 'ready', 'in_progress', 'in_review', 'done'))
                OR (parent_task_id IS NOT NULL AND status IN ('in_progress', 'in_review', 'done'))
            )
        ) STRICT;
        INSERT INTO tasks_next (
            id, project_id, parent_task_id, milestone_id, title, description, status, track, created_at, updated_at
        )
        SELECT
            id,
            project_id,
            parent_task_id,
            milestone_id,
            title,
            description,
            CASE
                WHEN parent_task_id IS NOT NULL AND status IN ('recorded', 'ready') THEN NULL
                ELSE status
            END,
            track,
            created_at,
            updated_at
        FROM tasks;
        DROP TABLE tasks;
        ALTER TABLE tasks_next RENAME TO tasks;
        DELETE FROM sqlite_sequence WHERE name = 'tasks';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'tasks', seq FROM _tasks_seq_backup WHERE seq > 0;
        DROP TABLE _tasks_seq_backup;
        CREATE INDEX idx_tasks_project ON tasks(project_id);
        CREATE INDEX idx_tasks_milestone ON tasks(milestone_id);
        CREATE INDEX idx_tasks_parent ON tasks(parent_task_id);",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(21),
        name: "board_events",
        sql: "CREATE TABLE IF NOT EXISTS board_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            task_id INTEGER,
            secondary_task_id INTEGER,
            parent_task_id INTEGER,
            previous_parent_task_id INTEGER,
            milestone_id INTEGER,
            track TEXT CHECK (track IS NULL OR track IN ('manual', 'orchestrated')),
            previous_track TEXT CHECK (previous_track IS NULL OR previous_track IN ('manual', 'orchestrated')),
            kind TEXT NOT NULL,
            actor_kind TEXT NOT NULL CHECK (actor_kind IN ('user', 'agent')),
            actor_label TEXT NOT NULL,
            actor_subject TEXT,
            summary TEXT NOT NULL,
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX IF NOT EXISTS idx_board_events_project_seq ON board_events(project_id, seq);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(22),
        name: "create_attachment_block_tables",
        sql: "CREATE TABLE block_attachment (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            role TEXT NOT NULL,
            storage_name TEXT NOT NULL CHECK (storage_name <> '' AND instr(storage_name, '/') = 0 AND instr(storage_name, char(92)) = 0 AND storage_name NOT IN ('.', '..')),
            display_name TEXT NOT NULL,
            media_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
            queued_from_block_id INTEGER REFERENCES blocks(id) DEFERRABLE INITIALLY DEFERRED
        ) STRICT;
        CREATE INDEX idx_block_attachment_storage_name ON block_attachment(storage_name);
        CREATE TABLE block_queued_attachment (
            block_id INTEGER NOT NULL REFERENCES block_queued_user(block_id) ON DELETE CASCADE,
            position INTEGER NOT NULL CHECK (position >= 0),
            storage_name TEXT NOT NULL CHECK (storage_name <> '' AND instr(storage_name, '/') = 0 AND instr(storage_name, char(92)) = 0 AND storage_name NOT IN ('.', '..')),
            display_name TEXT NOT NULL,
            media_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
            PRIMARY KEY (block_id, position)
        ) STRICT;
        CREATE INDEX idx_block_queued_attachment_storage_name ON block_queued_attachment(storage_name);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(23),
        name: "create_task_comment_block_tables",
        sql: "CREATE TEMP TABLE _task_comments_body_backup (
            comment_id INTEGER PRIMARY KEY,
            body TEXT NOT NULL
        ) STRICT;
        INSERT INTO _task_comments_body_backup (comment_id, body)
        SELECT id, body
        FROM task_comments
        WHERE length(trim(body)) > 0;
        CREATE TEMP TABLE _task_comments_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _task_comments_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'task_comments'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM task_comments), 0) AS seq
        );
        CREATE TABLE task_comments_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            parent_comment_id INTEGER REFERENCES task_comments(id) ON DELETE CASCADE,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (parent_comment_id IS NULL OR parent_comment_id <> id)
        ) STRICT;
        INSERT INTO task_comments_next (
            id, task_id, parent_comment_id, author_kind, author_label, created_at, updated_at
        )
        SELECT id, task_id, parent_comment_id, author_kind, author_label, created_at, updated_at
        FROM task_comments;
        DROP TABLE task_comments;
        ALTER TABLE task_comments_next RENAME TO task_comments;
        DELETE FROM sqlite_sequence WHERE name = 'task_comments';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'task_comments', seq FROM _task_comments_seq_backup WHERE seq > 0;
        DROP TABLE _task_comments_seq_backup;
        CREATE INDEX idx_task_comments_task ON task_comments(task_id, id);
        CREATE INDEX idx_task_comments_parent ON task_comments(parent_comment_id);
        CREATE TABLE task_comment_blocks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            comment_id INTEGER NOT NULL REFERENCES task_comments(id) ON DELETE CASCADE,
            position INTEGER NOT NULL CHECK (position >= 0),
            kind TEXT NOT NULL CHECK (kind IN ('text', 'attachment')),
            UNIQUE(comment_id, position)
        ) STRICT;
        CREATE TABLE task_comment_block_text (
            block_id INTEGER PRIMARY KEY REFERENCES task_comment_blocks(id) ON DELETE CASCADE,
            content TEXT NOT NULL CHECK (length(trim(content)) > 0)
        ) STRICT;
        CREATE TABLE task_comment_block_attachment (
            block_id INTEGER PRIMARY KEY REFERENCES task_comment_blocks(id) ON DELETE CASCADE,
            attachment_id TEXT NOT NULL UNIQUE CHECK (length(trim(attachment_id)) > 0),
            storage_name TEXT NOT NULL CHECK (storage_name <> '' AND instr(storage_name, '/') = 0 AND instr(storage_name, char(92)) = 0 AND storage_name NOT IN ('.', '..')),
            display_name TEXT NOT NULL CHECK (length(trim(display_name)) > 0),
            media_type TEXT NOT NULL CHECK (length(trim(media_type)) > 0),
            size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0)
        ) STRICT;
        INSERT INTO task_comment_blocks (comment_id, position, kind)
        SELECT comment_id, 0, 'text'
        FROM _task_comments_body_backup
        ORDER BY comment_id ASC;
        INSERT INTO task_comment_block_text (block_id, content)
        SELECT b.id, backup.body
        FROM task_comment_blocks b
        JOIN _task_comments_body_backup backup ON backup.comment_id = b.comment_id
        WHERE b.position = 0 AND b.kind = 'text';
        DROP TABLE _task_comments_body_backup;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(24),
        name: "open_harness_id_constraints",
        sql: "CREATE TABLE manager_catalog_models_next (
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            context TEXT CHECK (context IS NULL OR length(trim(context)) > 0),
            default_effort TEXT NOT NULL CHECK (default_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (harness, model_id)
        ) STRICT;
        INSERT INTO manager_catalog_models_next
            (harness, model_id, name, context, default_effort, sort_order, updated_at)
        SELECT harness, model_id, name, context, default_effort, sort_order, updated_at
        FROM manager_catalog_models;
        DROP TABLE manager_catalog_models;
        ALTER TABLE manager_catalog_models_next RENAME TO manager_catalog_models;
        CREATE INDEX idx_manager_catalog_models_order ON manager_catalog_models(harness, sort_order, model_id);
        CREATE TABLE manager_sessions_next (
            conversation_id INTEGER PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            harness_session_id TEXT CHECK (harness_session_id IS NULL OR length(trim(harness_session_id)) > 0),
            vm_id TEXT CHECK (vm_id IS NULL OR length(trim(vm_id)) > 0),
            updated_at INTEGER NOT NULL
        ) STRICT;
        INSERT INTO manager_sessions_next
            (conversation_id, harness, harness_session_id, vm_id, updated_at)
        SELECT conversation_id, harness, harness_session_id, vm_id, updated_at
        FROM manager_sessions;
        DROP TABLE manager_sessions;
        ALTER TABLE manager_sessions_next RENAME TO manager_sessions;
        CREATE TABLE harness_consent_next (
            harness TEXT PRIMARY KEY CHECK (length(trim(harness)) > 0),
            allowed INTEGER NOT NULL CHECK (allowed IN (0, 1)),
            updated_at INTEGER NOT NULL
        ) STRICT;
        INSERT INTO harness_consent_next (harness, allowed, updated_at)
        SELECT harness, allowed, updated_at
        FROM harness_consent;
        DROP TABLE harness_consent;
        ALTER TABLE harness_consent_next RENAME TO harness_consent;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(25),
        name: "create_schedules_table",
        sql: "CREATE TABLE schedules (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            owner_kind TEXT NOT NULL CHECK (owner_kind IN ('project', 'conversation')),
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            conversation_id INTEGER REFERENCES conversations(id) ON DELETE CASCADE,
            label TEXT CHECK (label IS NULL OR length(trim(label)) > 0),
            trigger_kind TEXT NOT NULL CHECK (trigger_kind IN ('once', 'interval', 'cron')),
            trigger_payload TEXT NOT NULL,
            action_kind TEXT NOT NULL CHECK (action_kind IN ('wake_manager_conversation', 'start_manager_conversation')),
            action_payload TEXT NOT NULL,
            misfire_policy TEXT NOT NULL CHECK (misfire_policy IN ('skip', 'fire_once')),
            overlap_policy TEXT NOT NULL CHECK (overlap_policy IN ('skip_if_busy', 'coalesce', 'queue')),
            status TEXT NOT NULL CHECK (status IN ('active', 'paused', 'completed', 'failed_paused')),
            max_fires INTEGER CHECK (max_fires IS NULL OR max_fires > 0),
            fire_count INTEGER NOT NULL DEFAULT 0 CHECK (fire_count >= 0),
            consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
            next_fire_at INTEGER,
            last_fired_at INTEGER,
            last_run_id TEXT CHECK (last_run_id IS NULL OR length(trim(last_run_id)) > 0),
            last_outcome_run_id TEXT CHECK (last_outcome_run_id IS NULL OR length(trim(last_outcome_run_id)) > 0),
            last_outcome_kind TEXT CHECK (last_outcome_kind IS NULL OR last_outcome_kind IN ('succeeded', 'skipped_stopped', 'skipped_busy', 'coalesced', 'failed', 'misfired_skipped')),
            last_outcome_detail TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            CHECK (
                (owner_kind = 'project' AND conversation_id IS NULL)
                OR (owner_kind = 'conversation' AND conversation_id IS NOT NULL)
            ),
            CHECK (
                (action_kind = 'wake_manager_conversation' AND owner_kind = 'conversation')
                OR (action_kind = 'start_manager_conversation' AND owner_kind = 'project')
            ),
            CHECK (
                (status = 'active' AND next_fire_at IS NOT NULL)
                OR (status IN ('paused', 'completed', 'failed_paused') AND next_fire_at IS NULL)
            )
        ) STRICT;
        CREATE INDEX idx_schedules_next_fire
            ON schedules(next_fire_at)
            WHERE status = 'active' AND next_fire_at IS NOT NULL;
        CREATE INDEX idx_schedules_project
            ON schedules(project_id);
        CREATE INDEX idx_schedules_conversation
            ON schedules(conversation_id)
            WHERE conversation_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(26),
        name: "create_block_scheduled_wake",
        sql: "CREATE TABLE block_scheduled_wake (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            schedule_id INTEGER REFERENCES schedules(id) ON DELETE SET NULL,
            label TEXT,
            prompt TEXT NOT NULL,
            fired_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_block_scheduled_wake_schedule
            ON block_scheduled_wake(schedule_id)
            WHERE schedule_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(27),
        name: "add_conversation_board_notifications",
        sql: "ALTER TABLE conversations ADD COLUMN board_notifications_enabled INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_enabled IN (0, 1));
        ALTER TABLE conversations ADD COLUMN board_notifications_cursor INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_cursor >= 0);
        CREATE UNIQUE INDEX idx_conversations_board_notifications_project
            ON conversations(project_id)
            WHERE board_notifications_enabled = 1;
        CREATE TABLE block_board_notification (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            from_cursor INTEGER NOT NULL,
            to_cursor INTEGER NOT NULL,
            event_count INTEGER NOT NULL CHECK (event_count >= 1),
            markdown TEXT NOT NULL,
            delivered_at INTEGER NOT NULL,
            CHECK (to_cursor > from_cursor)
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(28),
        name: "create_subagents_tables",
        sql: "ALTER TABLE conversations ADD COLUMN conversation_kind TEXT NOT NULL DEFAULT 'manager' CHECK (conversation_kind IN ('manager', 'subagent'));
        ALTER TABLE conversations ADD COLUMN owner_conversation_id INTEGER REFERENCES conversations(id) ON DELETE CASCADE;
        CREATE INDEX idx_conversations_owner
            ON conversations(owner_conversation_id)
            WHERE owner_conversation_id IS NOT NULL;
        CREATE TRIGGER conversations_kind_owner_insert
        BEFORE INSERT ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.owner_conversation_id IS NOT NULL)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind and owner_conversation_id combination');
        END;
        CREATE TRIGGER conversations_kind_owner_update
        BEFORE UPDATE ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.owner_conversation_id IS NOT NULL)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind and owner_conversation_id combination');
        END;
        CREATE TABLE subagents (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            parent_subagent_id INTEGER REFERENCES subagents(id) ON DELETE SET NULL,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            ledger_conversation_id INTEGER NOT NULL UNIQUE REFERENCES conversations(id) ON DELETE CASCADE,
            role TEXT NOT NULL CHECK (length(trim(role)) > 0),
            task_prompt TEXT NOT NULL CHECK (length(trim(task_prompt)) > 0),
            workspace_subdir TEXT NOT NULL,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            model TEXT NOT NULL CHECK (length(trim(model)) > 0),
            reasoning_effort TEXT NOT NULL CHECK (reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            status TEXT NOT NULL CHECK (status IN ('running', 'completed', 'failed', 'stopped')),
            depth INTEGER NOT NULL CHECK (depth >= 1),
            nudge_count INTEGER NOT NULL DEFAULT 0 CHECK (nudge_count >= 0),
            result_summary TEXT CHECK (result_summary IS NULL OR length(trim(result_summary)) > 0),
            result_content TEXT CHECK (result_content IS NULL OR length(trim(result_content)) > 0),
            result_submitted_at INTEGER,
            error_message TEXT CHECK (error_message IS NULL OR length(trim(error_message)) > 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            finished_at INTEGER,
            CHECK (parent_subagent_id IS NULL OR parent_subagent_id <> id),
            CHECK (parent_conversation_id <> ledger_conversation_id),
            CHECK (
                (status = 'running'
                    AND finished_at IS NULL
                    AND result_summary IS NULL
                    AND result_content IS NULL
                    AND result_submitted_at IS NULL
                    AND error_message IS NULL)
                OR (status = 'completed'
                    AND finished_at IS NOT NULL
                    AND result_summary IS NOT NULL
                    AND result_content IS NOT NULL
                    AND result_submitted_at IS NOT NULL
                    AND error_message IS NULL)
                OR (status = 'failed'
                    AND finished_at IS NOT NULL
                    AND result_summary IS NULL
                    AND result_content IS NULL
                    AND result_submitted_at IS NULL
                    AND error_message IS NOT NULL)
                OR (status = 'stopped'
                    AND finished_at IS NOT NULL
                    AND result_summary IS NULL
                    AND result_content IS NULL
                    AND result_submitted_at IS NULL
                    AND error_message IS NULL)
            )
        ) STRICT;
        CREATE INDEX idx_subagents_parent_conversation ON subagents(parent_conversation_id, id);
        CREATE INDEX idx_subagents_project ON subagents(project_id);
        CREATE INDEX idx_subagents_running ON subagents(status) WHERE status = 'running';",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(29),
        name: "create_block_subagent_notification",
        sql: "CREATE TABLE block_subagent_notification (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            subagent_id INTEGER REFERENCES subagents(id) ON DELETE SET NULL,
            role TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('completed', 'failed', 'stopped')),
            summary TEXT NOT NULL,
            notified_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_block_subagent_notification_subagent
            ON block_subagent_notification(subagent_id)
            WHERE subagent_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(30),
        name: "add_board_draft_rejection_notifications",
        sql: "ALTER TABLE board_drafts
            ADD COLUMN last_touched_conversation_id INTEGER REFERENCES conversations(id) ON DELETE SET NULL;
        ALTER TABLE board_drafts
            ADD COLUMN pending_rejection_event_seq INTEGER REFERENCES board_events(seq) ON DELETE SET NULL;
        CREATE INDEX idx_board_drafts_pending_rejection
            ON board_drafts(last_touched_conversation_id, pending_rejection_event_seq)
            WHERE pending_rejection_event_seq IS NOT NULL AND last_touched_conversation_id IS NOT NULL;
        CREATE INDEX idx_board_drafts_last_touched_conv
            ON board_drafts(last_touched_conversation_id)
            WHERE last_touched_conversation_id IS NOT NULL;
        CREATE INDEX idx_board_drafts_pending_rejection_seq
            ON board_drafts(pending_rejection_event_seq)
            WHERE pending_rejection_event_seq IS NOT NULL;
        CREATE TRIGGER trg_conversations_clear_draft_pending
        BEFORE DELETE ON conversations
        BEGIN
            UPDATE board_drafts
            SET pending_rejection_event_seq = NULL
            WHERE last_touched_conversation_id = OLD.id
              AND pending_rejection_event_seq IS NOT NULL;
        END;
        CREATE TRIGGER trg_board_drafts_clear_pending_on_conv_null
        AFTER UPDATE OF last_touched_conversation_id ON board_drafts
        WHEN NEW.last_touched_conversation_id IS NULL
          AND NEW.pending_rejection_event_seq IS NOT NULL
        BEGIN
            UPDATE board_drafts
            SET pending_rejection_event_seq = NULL
            WHERE id = NEW.id;
        END;
        UPDATE board_drafts
        SET last_touched_conversation_id = (
            SELECT c.id
            FROM board_events AS e
            JOIN conversations AS c
                ON e.actor_subject = 'manager:' || CAST(c.id AS TEXT)
            WHERE e.kind = 'draft_attached'
              AND e.project_id = board_drafts.project_id
              AND e.created_at = board_drafts.created_at
              AND (
                  (board_drafts.task_id IS NOT NULL AND e.task_id = board_drafts.task_id)
                  OR (board_drafts.milestone_id IS NOT NULL AND e.task_id IS NULL AND e.milestone_id = board_drafts.milestone_id)
              )
              AND e.summary = 'Attached ' || board_drafts.kind || ' draft \"'
                  || CASE
                      WHEN length(board_drafts.title) > 100
                          THEN substr(board_drafts.title, 1, 100) || '...'
                      ELSE board_drafts.title
                     END
                  || '\" to '
                  || CASE
                      WHEN board_drafts.task_id IS NOT NULL
                          THEN '#' || CAST(board_drafts.task_id AS TEXT)
                      ELSE 'M' || CAST(board_drafts.milestone_id AS TEXT)
                     END
              AND c.project_id = board_drafts.project_id
              AND c.conversation_kind = 'manager'
            ORDER BY e.seq DESC
            LIMIT 1
        )
        WHERE last_touched_conversation_id IS NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(31),
        name: "add_task_type",
        sql: "ALTER TABLE tasks
            ADD COLUMN task_type TEXT NOT NULL DEFAULT 'todo'
            CHECK (task_type IN ('bug', 'feature', 'todo', 'chore', 'research'));",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(32),
        name: "add_worktree_is_primary",
        sql: "ALTER TABLE project_worktrees
            ADD COLUMN is_primary INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0, 1));
        CREATE UNIQUE INDEX idx_project_worktrees_single_primary
            ON project_worktrees(project_id)
            WHERE is_primary = 1;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(33),
        name: "create_block_title",
        sql: "CREATE TABLE block_title (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            title TEXT NOT NULL CHECK (length(trim(title)) > 0),
            source TEXT NOT NULL CHECK (source IN ('auto', 'manual')),
            source_block_id INTEGER REFERENCES blocks(id) ON DELETE SET NULL
        ) STRICT;
        CREATE INDEX idx_block_title_source_block_id
            ON block_title(source_block_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(34),
        name: "add_coding_conversation_kind_and_worktree",
        sql: "CREATE TEMP TABLE _conversations_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _conversations_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'conversations'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM conversations), 0) AS seq
        );
        CREATE TABLE conversations_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            parent_id INTEGER REFERENCES conversations(id) ON DELETE SET NULL,
            inherited_block_count INTEGER NOT NULL DEFAULT 0,
            last_processed_block_id INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            board_notifications_enabled INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_enabled IN (0, 1)),
            board_notifications_cursor INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_cursor >= 0),
            conversation_kind TEXT NOT NULL DEFAULT 'manager' CHECK (conversation_kind IN ('manager', 'coding', 'subagent')),
            owner_conversation_id INTEGER REFERENCES conversations(id) ON DELETE CASCADE,
            worktree_id TEXT REFERENCES project_worktrees(id) ON DELETE SET NULL
        ) STRICT;
        INSERT INTO conversations_next (
            id, project_id, parent_id, inherited_block_count, last_processed_block_id,
            created_at, board_notifications_enabled, board_notifications_cursor,
            conversation_kind, owner_conversation_id, worktree_id
        )
        SELECT
            id, project_id, parent_id, inherited_block_count, last_processed_block_id,
            created_at, board_notifications_enabled, board_notifications_cursor,
            conversation_kind, owner_conversation_id, NULL
        FROM conversations;
        DROP TABLE conversations;
        ALTER TABLE conversations_next RENAME TO conversations;
        DELETE FROM sqlite_sequence WHERE name = 'conversations';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'conversations', seq FROM _conversations_seq_backup WHERE seq > 0;
        DROP TABLE _conversations_seq_backup;
        CREATE INDEX idx_conversations_project ON conversations(project_id);
        CREATE INDEX idx_conversations_parent ON conversations(parent_id);
        CREATE UNIQUE INDEX idx_conversations_board_notifications_project
            ON conversations(project_id)
            WHERE board_notifications_enabled = 1;
        CREATE INDEX idx_conversations_owner
            ON conversations(owner_conversation_id)
            WHERE owner_conversation_id IS NOT NULL;
        CREATE INDEX idx_conversations_project_kind
            ON conversations(project_id, conversation_kind, id);
        CREATE INDEX idx_conversations_worktree
            ON conversations(worktree_id)
            WHERE worktree_id IS NOT NULL;
        CREATE TRIGGER trg_conversations_kind_insert
        BEFORE INSERT ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'coding' AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.owner_conversation_id IS NOT NULL AND NEW.worktree_id IS NULL)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind, owner_conversation_id, and worktree_id combination');
        END;
        CREATE TRIGGER trg_conversations_kind_update
        BEFORE UPDATE ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'coding' AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.owner_conversation_id IS NOT NULL AND NEW.worktree_id IS NULL)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind, owner_conversation_id, and worktree_id combination');
        END;
        CREATE TRIGGER trg_conversations_clear_draft_pending
        BEFORE DELETE ON conversations
        BEGIN
            UPDATE board_drafts
            SET pending_rejection_event_seq = NULL
            WHERE last_touched_conversation_id = OLD.id
              AND pending_rejection_event_seq IS NOT NULL;
        END;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(35),
        name: "create_slash_command_tables",
        sql: "CREATE TABLE block_slash_command (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            args TEXT NOT NULL,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0)
        ) STRICT;
        CREATE TABLE block_command_output (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            content TEXT NOT NULL,
            is_error INTEGER NOT NULL DEFAULT 0 CHECK (is_error IN (0, 1))
        ) STRICT;
        CREATE TABLE manager_catalog_commands (
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            description TEXT NOT NULL,
            argument_hint TEXT,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (harness, name)
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(36),
        name: "add_turn_replay_cursors",
        sql: "ALTER TABLE manager_sessions ADD COLUMN last_turn_id TEXT;
        ALTER TABLE manager_sessions ADD COLUMN last_turn_event_seq INTEGER NOT NULL DEFAULT 0 CHECK (last_turn_event_seq >= 0);
        ALTER TABLE manager_sessions ADD COLUMN last_turn_completed INTEGER NOT NULL DEFAULT 0 CHECK (last_turn_completed IN (0, 1));
        ALTER TABLE subagents ADD COLUMN last_turn_id TEXT;
        ALTER TABLE subagents ADD COLUMN last_turn_event_seq INTEGER NOT NULL DEFAULT 0 CHECK (last_turn_event_seq >= 0);
        ALTER TABLE subagents ADD COLUMN last_turn_completed INTEGER NOT NULL DEFAULT 0 CHECK (last_turn_completed IN (0, 1));",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(37),
        name: "create_imported_terminal_sessions",
        sql: "CREATE TABLE imported_terminal_sessions (
            conversation_id INTEGER PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            source_session_id TEXT NOT NULL CHECK (length(trim(source_session_id)) > 0),
            import_mode TEXT NOT NULL CHECK (import_mode IN ('resume', 'fork')),
            source_root TEXT NOT NULL CHECK (length(trim(source_root)) > 0),
            pending_fork INTEGER NOT NULL DEFAULT 0 CHECK (pending_fork IN (0, 1)),
            history_truncated INTEGER NOT NULL DEFAULT 0 CHECK (history_truncated IN (0, 1)),
            imported_turn_count INTEGER NOT NULL DEFAULT 0 CHECK (imported_turn_count >= 0),
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_imported_terminal_sessions_lookup
            ON imported_terminal_sessions(project_id, harness, source_session_id, import_mode);
        CREATE UNIQUE INDEX idx_imported_terminal_sessions_resume_unique
            ON imported_terminal_sessions(project_id, harness, source_session_id)
            WHERE import_mode = 'resume';",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(38),
        name: "create_namespaces_table",
        sql: "CREATE TABLE namespaces (
            id INTEGER PRIMARY KEY CHECK (id > 0),
            parent_id INTEGER REFERENCES namespaces(id),
            name TEXT NOT NULL CHECK (name <> '' AND name NOT GLOB '*[^a-z0-9_-]*'),
            UNIQUE(parent_id, name),
            CHECK (parent_id IS NULL OR parent_id <> id)
        ) STRICT;
        CREATE UNIQUE INDEX idx_namespaces_root_name
            ON namespaces(name) WHERE parent_id IS NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(39),
        name: "create_access_control_tables",
        sql: "CREATE TABLE permissions (
            id INTEGER PRIMARY KEY CHECK (id > 0),
            namespace_id INTEGER NOT NULL REFERENCES namespaces(id),
            name TEXT NOT NULL CHECK (name <> '' AND name NOT GLOB '*[^a-z0-9_-]*'),
            target_kind TEXT CHECK (target_kind IS NULL OR target_kind IN ('project')),
            UNIQUE(namespace_id, name)
        ) STRICT;
        CREATE INDEX idx_permissions_namespace ON permissions(namespace_id);
        CREATE TABLE permission_implications (
            permission_id INTEGER NOT NULL REFERENCES permissions(id),
            implies_permission_id INTEGER NOT NULL REFERENCES permissions(id),
            PRIMARY KEY (permission_id, implies_permission_id),
            CHECK (permission_id <> implies_permission_id)
        ) STRICT;
        CREATE INDEX idx_permission_implications_implied
            ON permission_implications(implies_permission_id);
        CREATE TABLE roles (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE CHECK (length(trim(name)) > 0 AND name = trim(name)),
            immutable INTEGER NOT NULL DEFAULT 0 CHECK (immutable IN (0, 1)),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE TRIGGER trg_roles_prevent_immutable_update
        BEFORE UPDATE ON roles
        WHEN OLD.immutable = 1
        BEGIN
            SELECT RAISE(ABORT, 'immutable role cannot be modified');
        END;
        CREATE TRIGGER trg_roles_prevent_immutable_delete
        BEFORE DELETE ON roles
        WHEN OLD.immutable = 1
        BEGIN
            SELECT RAISE(ABORT, 'immutable role cannot be deleted');
        END;
        CREATE TABLE access_links (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            label TEXT CHECK (label IS NULL OR (length(trim(label)) > 0 AND label = trim(label))),
            token_hash TEXT UNIQUE,
            role_id INTEGER NOT NULL REFERENCES roles(id),
            single_use INTEGER NOT NULL CHECK (single_use IN (0, 1)),
            expires_at INTEGER,
            used_at INTEGER,
            revoked_at INTEGER,
            created_by_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_access_links_role ON access_links(role_id);
        CREATE INDEX idx_access_links_expires ON access_links(expires_at);
        CREATE INDEX idx_access_links_revoked ON access_links(revoked_at);
        CREATE TABLE role_permission_ledger (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
            permission_id INTEGER NOT NULL REFERENCES permissions(id),
            event_type TEXT NOT NULL CHECK (event_type IN ('granted', 'revoked')),
            actor_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_role_permission_ledger_role_id
            ON role_permission_ledger(role_id, id);
        CREATE TABLE project_permission_ledger (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            permission_id INTEGER NOT NULL REFERENCES permissions(id),
            event_type TEXT NOT NULL CHECK (event_type IN ('granted', 'revoked')),
            actor_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE TRIGGER trg_project_permission_ledger_target_kind
        BEFORE INSERT ON project_permission_ledger
        WHEN (SELECT target_kind FROM permissions WHERE id = NEW.permission_id) IS NOT 'project'
        BEGIN
            SELECT RAISE(ABORT, 'permission does not target project');
        END;
        CREATE INDEX idx_project_permission_ledger_role_project_id
            ON project_permission_ledger(role_id, project_id, id);
        CREATE INDEX idx_project_permission_ledger_project
            ON project_permission_ledger(project_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(40),
        name: "create_mcp_subject_bindings_table",
        sql: "CREATE TABLE mcp_subject_bindings (
            subject_kind TEXT NOT NULL CHECK (subject_kind IN ('tab', 'conversation', 'schedule')),
            subject_id TEXT NOT NULL CHECK (length(trim(subject_id)) > 0),
            role_id INTEGER NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
            link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (subject_kind, subject_id)
        ) STRICT;
        CREATE INDEX idx_mcp_subject_bindings_role
            ON mcp_subject_bindings(role_id);
        CREATE INDEX idx_mcp_subject_bindings_link
            ON mcp_subject_bindings(link_id)
            WHERE link_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(41),
        name: "add_board_actor_link_id",
        sql: "ALTER TABLE tasks
            ADD COLUMN actor_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL;
        ALTER TABLE task_comments
            ADD COLUMN actor_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL;
        ALTER TABLE board_events
            ADD COLUMN actor_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL;
        CREATE INDEX idx_tasks_actor_link
            ON tasks(actor_link_id)
            WHERE actor_link_id IS NOT NULL;
        CREATE INDEX idx_task_comments_actor_link
            ON task_comments(actor_link_id)
            WHERE actor_link_id IS NOT NULL;
        CREATE INDEX idx_board_events_actor_link
            ON board_events(actor_link_id)
            WHERE actor_link_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(42),
        name: "add_subagent_parent_notification_pending",
        sql: "ALTER TABLE subagents
            ADD COLUMN parent_notification_pending INTEGER NOT NULL DEFAULT 0
            CHECK (parent_notification_pending IN (0, 1));
        CREATE INDEX idx_subagents_parent_notification_pending
            ON subagents(parent_conversation_id, finished_at, id)
            WHERE parent_notification_pending = 1;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(43),
        name: "create_title_generation_settings",
        sql: "CREATE TABLE title_generation_settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            harness TEXT,
            model TEXT,
            updated_at INTEGER NOT NULL,
            CHECK (
                (harness IS NULL AND model IS NULL)
                OR (
                    harness IS NOT NULL
                    AND model IS NOT NULL
                    AND length(trim(harness)) > 0
                    AND length(trim(model)) > 0
                )
            )
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(44),
        name: "archive_deleted_roles_and_drop_auth_tokens",
        sql: "CREATE TABLE _roles_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _roles_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'roles'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM roles), 0) AS seq
        );
        CREATE TABLE roles_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL CHECK (length(trim(name)) > 0 AND name = trim(name)),
            immutable INTEGER NOT NULL DEFAULT 0 CHECK (immutable IN (0, 1)),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            deleted_at INTEGER
        ) STRICT;
        INSERT INTO roles_next (id, name, immutable, created_at, updated_at, deleted_at)
        SELECT id, name, immutable, created_at, updated_at, NULL
        FROM roles;
        DROP TABLE roles;
        ALTER TABLE roles_next RENAME TO roles;
        DELETE FROM sqlite_sequence WHERE name = 'roles';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'roles', seq FROM _roles_seq_backup WHERE seq > 0;
        DROP TABLE _roles_seq_backup;
        CREATE UNIQUE INDEX idx_roles_active_name
            ON roles(name) WHERE deleted_at IS NULL;
        CREATE TRIGGER trg_roles_prevent_immutable_update
        BEFORE UPDATE ON roles
        WHEN OLD.immutable = 1
        BEGIN
            SELECT RAISE(ABORT, 'immutable role cannot be modified');
        END;
        CREATE TRIGGER trg_roles_prevent_immutable_delete
        BEFORE DELETE ON roles
        WHEN OLD.immutable = 1
        BEGIN
            SELECT RAISE(ABORT, 'immutable role cannot be deleted');
        END;
        DROP TABLE IF EXISTS auth_tokens;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(45),
        name: "add_manager_catalog_model_provider",
        sql: "ALTER TABLE manager_catalog_models
            ADD COLUMN provider TEXT
            CHECK (provider IS NULL OR length(trim(provider)) > 0);
        UPDATE manager_catalog_models
        SET provider = trim(substr(model_id, 1, instr(model_id, '/') - 1))
        WHERE harness = 'pi'
          AND provider IS NULL
          AND instr(model_id, '/') > 1
          AND length(trim(substr(model_id, 1, instr(model_id, '/') - 1))) > 0;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(46),
        name: "create_board_ledger_tables",
        sql: "CREATE TABLE board_entries (
            row_id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            actor_kind TEXT NOT NULL CHECK (actor_kind IN ('user', 'agent')),
            actor_label TEXT NOT NULL,
            actor_subject TEXT,
            actor_link_id INTEGER CHECK (actor_link_id IS NULL OR actor_link_id > 0),
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_board_entries_project_row
            ON board_entries(project_id, row_id);
        CREATE TABLE board_entity_sequences (
            entity_kind TEXT PRIMARY KEY CHECK (entity_kind IN (
                'task',
                'milestone',
                'task_relation',
                'milestone_dependency',
                'task_snippet',
                'task_comment',
                'draft',
                'task_evidence',
                'task_request'
            )),
            last_id INTEGER NOT NULL DEFAULT 0 CHECK (last_id >= 0)
        ) STRICT;
        CREATE TABLE board_ledger_meta (
            key TEXT PRIMARY KEY CHECK (length(trim(key)) > 0),
            int_value INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE board_entry_facts (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            fact_kind TEXT NOT NULL CHECK (fact_kind IN (
                'task_title',
                'task_description',
                'task_stored_status',
                'task_parent',
                'task_milestone',
                'task_track',
                'task_type',
                'task_actor_link',
                'task_deleted',
                'milestone_title',
                'milestone_description',
                'milestone_deleted',
                'task_relation_from',
                'task_relation_to',
                'task_relation_kind',
                'task_relation_deleted',
                'milestone_dependency_milestone',
                'milestone_dependency_target',
                'milestone_dependency_deleted',
                'snippet_task',
                'snippet_content',
                'snippet_source',
                'snippet_deleted',
                'comment_task',
                'comment_parent',
                'comment_author',
                'comment_actor_link',
                'comment_block',
                'comment_deleted',
                'draft_target',
                'draft_kind',
                'draft_title',
                'draft_file_path',
                'draft_stored_file',
                'draft_author',
                'draft_status',
                'draft_feedback',
                'draft_decided_at',
                'draft_last_touched_conversation',
                'draft_pending_rejection',
                'draft_deleted',
                'evidence_task',
                'evidence_kind',
                'evidence_title',
                'evidence_summary',
                'evidence_reference',
                'evidence_author',
                'evidence_deleted',
                'request_task',
                'request_question',
                'request_status',
                'request_answer',
                'request_author',
                'request_resolved_at',
                'request_deleted'
            )),
            entity_kind TEXT NOT NULL CHECK (entity_kind IN (
                'task',
                'milestone',
                'task_relation',
                'milestone_dependency',
                'task_snippet',
                'task_comment',
                'draft',
                'task_evidence',
                'task_request'
            )),
            entity_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index)
        ) STRICT;
        CREATE INDEX idx_board_entry_facts_entity
            ON board_entry_facts(entity_kind, entity_id, entry_row_id);
        CREATE TABLE board_fact_task_title (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            title TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_description (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            description TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_stored_status (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            status TEXT CHECK (status IS NULL OR status IN ('recorded', 'ready', 'in_progress', 'in_review', 'done')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_parent (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            parent_task_id INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_milestone (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            milestone_id INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_track (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            track TEXT NOT NULL CHECK (track IN ('manual', 'orchestrated')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_type (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            task_type TEXT NOT NULL CHECK (task_type IN ('bug', 'feature', 'todo', 'chore', 'research')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_actor_link (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            actor_link_id INTEGER CHECK (actor_link_id IS NULL OR actor_link_id > 0),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_title (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            milestone_id INTEGER NOT NULL,
            title TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_description (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            milestone_id INTEGER NOT NULL,
            description TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            milestone_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_relation_from (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            relation_id INTEGER NOT NULL,
            from_task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_relation_to (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            relation_id INTEGER NOT NULL,
            to_task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_relation_kind (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            relation_id INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('depends_on', 'related_to', 'duplicates')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_task_relation_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            relation_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_dependency_milestone (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            dependency_id INTEGER NOT NULL,
            milestone_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_dependency_target (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            dependency_id INTEGER NOT NULL,
            depends_on_milestone_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_milestone_dependency_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            dependency_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_snippet_task (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            snippet_id INTEGER NOT NULL,
            task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_snippet_content (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            snippet_id INTEGER NOT NULL,
            content TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_snippet_source (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            snippet_id INTEGER NOT NULL,
            source TEXT,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_snippet_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            snippet_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_task (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_parent (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            parent_comment_id INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_author (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_actor_link (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            actor_link_id INTEGER CHECK (actor_link_id IS NULL OR actor_link_id > 0),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_block (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            position INTEGER NOT NULL CHECK (position >= 0 AND position <= 4294967295),
            kind TEXT CHECK (kind IS NULL OR kind IN ('text', 'attachment')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_block_text (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            content TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_fact_comment_block(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_block_attachment (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            attachment_id TEXT NOT NULL UNIQUE CHECK (length(trim(attachment_id)) > 0),
            storage_name TEXT NOT NULL CHECK (storage_name <> '' AND instr(storage_name, '/') = 0 AND instr(storage_name, char(92)) = 0 AND storage_name NOT IN ('.', '..')),
            display_name TEXT NOT NULL CHECK (length(trim(display_name)) > 0),
            media_type TEXT NOT NULL CHECK (length(trim(media_type)) > 0),
            size_bytes INTEGER NOT NULL CHECK (size_bytes >= 0),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_fact_comment_block(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_comment_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            comment_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_target (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            task_id INTEGER,
            milestone_id INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE,
            CHECK ((task_id IS NOT NULL) <> (milestone_id IS NOT NULL))
        ) STRICT;
        CREATE TABLE board_fact_draft_kind (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('design', 'technical')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_title (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            title TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_file_path (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            file_path TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_stored_file (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            stored_file TEXT CHECK (stored_file IS NULL OR (length(trim(stored_file)) > 0 AND length(stored_file) <= 128 AND instr(stored_file, '/') = 0 AND instr(stored_file, char(92)) = 0 AND instr(stored_file, '..') = 0)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_author (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            author TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_status (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('waiting', 'approved', 'rejected', 'dismissed')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_feedback (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            feedback TEXT,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_decided_at (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            decided_at INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_last_touched_conversation (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            conversation_id INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_pending_rejection (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            pending INTEGER NOT NULL CHECK (pending IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_draft_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_task (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_kind (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('command', 'file', 'link', 'note')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_title (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            title TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_summary (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            summary TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_reference (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            reference TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_author (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_evidence_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            evidence_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_task (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            task_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_question (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            question TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_status (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'dismissed')),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_answer (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            answer TEXT,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_author (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_resolved_at (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            resolved_at INTEGER,
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE board_fact_request_deleted (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            request_id INTEGER NOT NULL,
            deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(47),
        name: "migrate_board_to_ledger_and_drop_legacy_tables",
        sql: "DROP TRIGGER IF EXISTS trg_conversations_clear_draft_pending;
        DROP TRIGGER IF EXISTS trg_board_drafts_clear_pending_on_conv_null;
        DROP TABLE task_comment_block_attachment;
        DROP TABLE task_comment_block_text;
        DROP TABLE task_comment_blocks;
        DROP TABLE task_comments;
        DROP TABLE task_evidence;
        DROP TABLE task_requests;
        DROP TABLE task_snippets;
        DROP TABLE board_drafts;
        DROP TABLE task_relations;
        DROP TABLE milestone_dependencies;
        DROP TABLE tasks;
        DROP TABLE milestones;
        DROP TABLE board_events;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(48),
        name: "create_server_drafts",
        sql: "CREATE TABLE server_drafts (
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            scope_kind TEXT NOT NULL CHECK (scope_kind IN ('manager_chat', 'coding_chat', 'board_task', 'board_comment')),
            target_id TEXT NOT NULL CHECK (length(trim(target_id)) > 0 AND length(CAST(target_id AS BLOB)) <= 128),
            body TEXT NOT NULL DEFAULT '' CHECK (length(CAST(body AS BLOB)) <= 524288),
            title TEXT CHECK (title IS NULL OR (length(title) > 0 AND length(CAST(title AS BLOB)) <= 4096)),
            cleared INTEGER NOT NULL DEFAULT 0 CHECK (cleared IN (0, 1) AND (cleared = 0 OR (body = '' AND title IS NULL))),
            revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
            updated_at INTEGER NOT NULL,
            updated_by_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            PRIMARY KEY (project_id, scope_kind, target_id)
        ) STRICT;
        CREATE TABLE server_draft_attachments (
            project_id TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            position INTEGER NOT NULL CHECK (position >= 0),
            attachment_id TEXT NOT NULL CHECK (length(trim(attachment_id)) > 0 AND length(CAST(attachment_id AS BLOB)) <= 128),
            PRIMARY KEY (project_id, scope_kind, target_id, position),
            FOREIGN KEY (project_id, scope_kind, target_id) REFERENCES server_drafts(project_id, scope_kind, target_id) ON DELETE CASCADE
        ) STRICT;
        CREATE TABLE server_draft_quotes (
            project_id TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            position INTEGER NOT NULL CHECK (position >= 0),
            quote_id TEXT NOT NULL CHECK (length(trim(quote_id)) > 0 AND length(CAST(quote_id AS BLOB)) <= 128),
            label TEXT NOT NULL CHECK (length(CAST(label AS BLOB)) <= 512),
            text TEXT NOT NULL CHECK (length(text) > 0 AND length(CAST(text AS BLOB)) <= 16384),
            PRIMARY KEY (project_id, scope_kind, target_id, position),
            FOREIGN KEY (project_id, scope_kind, target_id) REFERENCES server_drafts(project_id, scope_kind, target_id) ON DELETE CASCADE
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(49),
        name: "create_model_curation_tables",
        sql: "CREATE TABLE model_curation_settings (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            enforce_allowlist INTEGER NOT NULL DEFAULT 0 CHECK (enforce_allowlist IN (0, 1)),
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE model_curation_entries (
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            model_id TEXT NOT NULL CHECK (length(trim(model_id)) > 0),
            source TEXT NOT NULL CHECK (source IN ('discovered_override', 'custom')),
            enabled INTEGER CHECK (enabled IS NULL OR enabled IN (0, 1)),
            display_name TEXT CHECK (display_name IS NULL OR length(trim(display_name)) > 0),
            provider TEXT CHECK (provider IS NULL OR length(trim(provider)) > 0),
            context TEXT CHECK (context IS NULL OR length(trim(context)) > 0),
            default_effort TEXT CHECK (default_effort IS NULL OR default_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (harness, model_id),
            CHECK (source != 'custom' OR enabled IS NOT NULL)
        ) STRICT;
        CREATE TABLE model_curation_efforts (
            harness TEXT NOT NULL,
            model_id TEXT NOT NULL,
            effort TEXT NOT NULL CHECK (effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            PRIMARY KEY (harness, model_id, effort),
            FOREIGN KEY (harness, model_id) REFERENCES model_curation_entries(harness, model_id) ON DELETE CASCADE
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(50),
        name: "add_scratch_headless_conversations_and_drafts",
        sql: "CREATE TEMP TABLE _conversations_seq_backup (
            seq INTEGER NOT NULL
        ) STRICT;
        INSERT INTO _conversations_seq_backup (seq)
        SELECT MAX(seq) FROM (
            SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'conversations'), 0) AS seq
            UNION ALL
            SELECT COALESCE((SELECT MAX(id) FROM conversations), 0) AS seq
        );
        CREATE TABLE conversations_next (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
            parent_id INTEGER REFERENCES conversations(id) ON DELETE SET NULL,
            inherited_block_count INTEGER NOT NULL DEFAULT 0,
            last_processed_block_id INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            board_notifications_enabled INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_enabled IN (0, 1)),
            board_notifications_cursor INTEGER NOT NULL DEFAULT 0 CHECK (board_notifications_cursor >= 0),
            conversation_kind TEXT NOT NULL DEFAULT 'manager' CHECK (conversation_kind IN ('manager', 'coding', 'subagent', 'scratch')),
            owner_conversation_id INTEGER REFERENCES conversations(id) ON DELETE CASCADE,
            worktree_id TEXT REFERENCES project_worktrees(id) ON DELETE SET NULL
        ) STRICT;
        INSERT INTO conversations_next (
            id, project_id, parent_id, inherited_block_count, last_processed_block_id,
            created_at, board_notifications_enabled, board_notifications_cursor,
            conversation_kind, owner_conversation_id, worktree_id
        )
        SELECT
            id, project_id, parent_id, inherited_block_count, last_processed_block_id,
            created_at, board_notifications_enabled, board_notifications_cursor,
            conversation_kind, owner_conversation_id, worktree_id
        FROM conversations;
        DROP TABLE conversations;
        ALTER TABLE conversations_next RENAME TO conversations;
        DELETE FROM sqlite_sequence WHERE name = 'conversations';
        INSERT INTO sqlite_sequence (name, seq)
        SELECT 'conversations', seq FROM _conversations_seq_backup WHERE seq > 0;
        DROP TABLE _conversations_seq_backup;
        CREATE INDEX idx_conversations_project ON conversations(project_id);
        CREATE INDEX idx_conversations_parent ON conversations(parent_id);
        CREATE UNIQUE INDEX idx_conversations_board_notifications_project
            ON conversations(project_id)
            WHERE board_notifications_enabled = 1;
        CREATE INDEX idx_conversations_owner
            ON conversations(owner_conversation_id)
            WHERE owner_conversation_id IS NOT NULL;
        CREATE INDEX idx_conversations_project_kind
            ON conversations(project_id, conversation_kind, id);
        CREATE INDEX idx_conversations_worktree
            ON conversations(worktree_id)
            WHERE worktree_id IS NOT NULL;
        CREATE TRIGGER trg_conversations_kind_insert
        BEFORE INSERT ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'coding' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NOT NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'scratch' AND NEW.project_id IS NULL AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL AND NEW.board_notifications_enabled = 0)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind, project_id, owner_conversation_id, and worktree_id combination');
        END;
        CREATE TRIGGER trg_conversations_kind_update
        BEFORE UPDATE ON conversations
        WHEN NOT (
            (NEW.conversation_kind = 'manager' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'coding' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NULL)
            OR (NEW.conversation_kind = 'subagent' AND NEW.project_id IS NOT NULL AND NEW.owner_conversation_id IS NOT NULL AND NEW.worktree_id IS NULL)
            OR (NEW.conversation_kind = 'scratch' AND NEW.project_id IS NULL AND NEW.owner_conversation_id IS NULL AND NEW.worktree_id IS NULL AND NEW.board_notifications_enabled = 0)
        )
        BEGIN
            SELECT RAISE(ABORT, 'invalid conversation_kind, project_id, owner_conversation_id, and worktree_id combination');
        END;
        CREATE TABLE scratch_conversations (
            conversation_id INTEGER PRIMARY KEY REFERENCES conversations(id) ON DELETE CASCADE,
            name TEXT NOT NULL CHECK (length(trim(name)) > 0),
            dir_path TEXT NOT NULL CHECK (length(trim(dir_path)) > 0)
        ) STRICT;
        CREATE UNIQUE INDEX idx_scratch_conversations_dir_path
            ON scratch_conversations(dir_path);
        CREATE TEMP TABLE _server_drafts_backup (
            project_id TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            body TEXT NOT NULL,
            title TEXT,
            cleared INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            updated_by_link_id INTEGER
        ) STRICT;
        INSERT INTO _server_drafts_backup (
            project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
        )
        SELECT project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
        FROM server_drafts;
        CREATE TEMP TABLE _server_draft_attachments_backup (
            project_id TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            attachment_id TEXT NOT NULL
        ) STRICT;
        INSERT INTO _server_draft_attachments_backup (
            project_id, scope_kind, target_id, position, attachment_id
        )
        SELECT project_id, scope_kind, target_id, position, attachment_id
        FROM server_draft_attachments;
        CREATE TEMP TABLE _server_draft_quotes_backup (
            project_id TEXT NOT NULL,
            scope_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            quote_id TEXT NOT NULL,
            label TEXT NOT NULL,
            text TEXT NOT NULL
        ) STRICT;
        INSERT INTO _server_draft_quotes_backup (
            project_id, scope_kind, target_id, position, quote_id, label, text
        )
        SELECT project_id, scope_kind, target_id, position, quote_id, label, text
        FROM server_draft_quotes;
        DROP TABLE server_draft_quotes;
        DROP TABLE server_draft_attachments;
        DROP TABLE server_drafts;
        CREATE TABLE server_drafts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
            scope_kind TEXT NOT NULL CHECK (scope_kind IN ('manager_chat', 'coding_chat', 'scratch_chat', 'board_task', 'board_comment')),
            target_id TEXT NOT NULL CHECK (length(trim(target_id)) > 0 AND length(CAST(target_id AS BLOB)) <= 128),
            body TEXT NOT NULL DEFAULT '' CHECK (length(CAST(body AS BLOB)) <= 524288),
            title TEXT CHECK (title IS NULL OR (length(title) > 0 AND length(CAST(title AS BLOB)) <= 4096)),
            cleared INTEGER NOT NULL DEFAULT 0 CHECK (cleared IN (0, 1) AND (cleared = 0 OR (body = '' AND title IS NULL))),
            revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
            updated_at INTEGER NOT NULL,
            updated_by_link_id INTEGER REFERENCES access_links(id) ON DELETE SET NULL,
            CHECK ((scope_kind = 'scratch_chat' AND project_id IS NULL) OR (scope_kind <> 'scratch_chat' AND project_id IS NOT NULL))
        ) STRICT;
        CREATE TABLE server_draft_attachments (
            draft_id INTEGER NOT NULL REFERENCES server_drafts(id) ON DELETE CASCADE,
            position INTEGER NOT NULL CHECK (position >= 0),
            attachment_id TEXT NOT NULL CHECK (length(trim(attachment_id)) > 0 AND length(CAST(attachment_id AS BLOB)) <= 128),
            PRIMARY KEY (draft_id, position)
        ) STRICT;
        CREATE TABLE server_draft_quotes (
            draft_id INTEGER NOT NULL REFERENCES server_drafts(id) ON DELETE CASCADE,
            position INTEGER NOT NULL CHECK (position >= 0),
            quote_id TEXT NOT NULL CHECK (length(trim(quote_id)) > 0 AND length(CAST(quote_id AS BLOB)) <= 128),
            label TEXT NOT NULL CHECK (length(CAST(label AS BLOB)) <= 512),
            text TEXT NOT NULL CHECK (length(text) > 0 AND length(CAST(text AS BLOB)) <= 16384),
            PRIMARY KEY (draft_id, position)
        ) STRICT;
        INSERT INTO server_drafts (
            project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
        )
        SELECT project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
        FROM _server_drafts_backup;
        INSERT INTO server_draft_attachments (draft_id, position, attachment_id)
        SELECT d.id, a.position, a.attachment_id
        FROM _server_draft_attachments_backup AS a
        JOIN server_drafts AS d
            ON d.project_id = a.project_id
           AND d.scope_kind = a.scope_kind
           AND d.target_id = a.target_id;
        INSERT INTO server_draft_quotes (draft_id, position, quote_id, label, text)
        SELECT d.id, q.position, q.quote_id, q.label, q.text
        FROM _server_draft_quotes_backup AS q
        JOIN server_drafts AS d
            ON d.project_id = q.project_id
           AND d.scope_kind = q.scope_kind
           AND d.target_id = q.target_id;
        DROP TABLE _server_draft_quotes_backup;
        DROP TABLE _server_draft_attachments_backup;
        DROP TABLE _server_drafts_backup;
        CREATE UNIQUE INDEX idx_server_drafts_project_key
            ON server_drafts(project_id, scope_kind, target_id)
            WHERE project_id IS NOT NULL;
        CREATE UNIQUE INDEX idx_server_drafts_scratch_key
            ON server_drafts(scope_kind, target_id)
            WHERE project_id IS NULL;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(51),
        name: "create_task_claims_and_revocations",
        sql: "CREATE TABLE task_claims (
            task_id INTEGER PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            isolation_mode TEXT NOT NULL CHECK (isolation_mode IN ('worktree', 'in_tree', 'read_only')),
            canonical_path TEXT,
            owner_subject TEXT NOT NULL CHECK (length(trim(owner_subject)) > 0),
            owner_label TEXT NOT NULL CHECK (length(trim(owner_label)) > 0),
            claimed_at INTEGER NOT NULL,
            CHECK (
                (isolation_mode = 'read_only' AND canonical_path IS NULL)
                OR (
                    isolation_mode IN ('worktree', 'in_tree')
                    AND canonical_path IS NOT NULL
                    AND length(trim(canonical_path)) > 0
                )
            )
        ) STRICT;
        CREATE UNIQUE INDEX idx_task_claims_project_path
            ON task_claims(project_id, canonical_path)
            WHERE canonical_path IS NOT NULL;
        CREATE INDEX idx_task_claims_project
            ON task_claims(project_id);
        CREATE TABLE task_claim_revocations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            task_id INTEGER NOT NULL,
            revoked_subject TEXT NOT NULL CHECK (length(trim(revoked_subject)) > 0),
            reason TEXT NOT NULL CHECK (reason IN ('taken_over', 'force_released', 'task_shelved', 'task_deleted', 'status_changed')),
            new_owner_label TEXT,
            revoked_at INTEGER NOT NULL,
            acknowledged_at INTEGER
        ) STRICT;
        CREATE INDEX idx_task_claim_revocations_lookup
            ON task_claim_revocations(project_id, revoked_subject, task_id);",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(52),
        name: "create_task_checkouts",
        sql: "CREATE TABLE task_checkouts (
            task_id INTEGER PRIMARY KEY,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            worktree_id TEXT NOT NULL UNIQUE REFERENCES project_worktrees(id) ON DELETE CASCADE,
            conversation_id INTEGER UNIQUE REFERENCES conversations(id) ON DELETE SET NULL,
            branch TEXT NOT NULL CHECK (length(trim(branch)) > 0),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_task_checkouts_project
            ON task_checkouts(project_id);
        CREATE INDEX idx_task_checkouts_conversation
            ON task_checkouts(conversation_id)
            WHERE conversation_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(53),
        name: "add_conversation_checkout_pruned_and_drop_duplicate_index",
        sql: "ALTER TABLE conversations
            ADD COLUMN checkout_pruned INTEGER NOT NULL DEFAULT 0 CHECK (checkout_pruned IN (0, 1));
        DROP INDEX IF EXISTS idx_task_checkouts_conversation;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(54),
        name: "create_model_role_defaults",
        sql: "CREATE TABLE model_role_defaults (
            role TEXT NOT NULL CHECK (role IN (
                'session_orchestrator',
                'implementer',
                'code_reviewer',
                'designer',
                'copywriter',
                'quick_mechanical',
                'title_generation'
            )),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            entry_kind TEXT NOT NULL CHECK (entry_kind IN ('same_as_conversation', 'specific')),
            harness TEXT CHECK (harness IS NULL OR length(trim(harness)) > 0),
            model_id TEXT CHECK (model_id IS NULL OR length(trim(model_id)) > 0),
            reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (role, sort_order),
            CHECK (
                (entry_kind = 'same_as_conversation'
                 AND role != 'session_orchestrator'
                 AND harness IS NULL
                 AND model_id IS NULL
                 AND reasoning_effort IS NULL)
                OR
                (entry_kind = 'specific'
                 AND harness IS NOT NULL
                 AND model_id IS NOT NULL
                 AND reasoning_effort IS NOT NULL)
            )
        ) STRICT;
        CREATE UNIQUE INDEX idx_model_role_defaults_same_once
            ON model_role_defaults(role)
            WHERE entry_kind = 'same_as_conversation';
        CREATE UNIQUE INDEX idx_model_role_defaults_specific_once
            ON model_role_defaults(role, harness, model_id)
            WHERE entry_kind = 'specific';
        INSERT INTO model_role_defaults (role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at)
        SELECT
            'title_generation',
            0,
            'specific',
            trim(t.harness),
            trim(t.model),
            COALESCE(
                (SELECT e.effort
                 FROM model_curation_efforts AS e
                 WHERE e.harness = trim(t.harness) AND e.model_id = trim(t.model)
                 ORDER BY CASE e.effort
                     WHEN 'none' THEN 0
                     WHEN 'minimal' THEN 1
                     WHEN 'low' THEN 2
                     WHEN 'medium' THEN 3
                     WHEN 'high' THEN 4
                     WHEN 'xhigh' THEN 5
                     WHEN 'maximum' THEN 6
                     ELSE 7
                 END ASC
                 LIMIT 1),
                (SELECT e.effort
                 FROM manager_catalog_model_efforts AS e
                 WHERE e.harness = trim(t.harness) AND e.model_id = trim(t.model)
                 ORDER BY CASE e.effort
                     WHEN 'none' THEN 0
                     WHEN 'minimal' THEN 1
                     WHEN 'low' THEN 2
                     WHEN 'medium' THEN 3
                     WHEN 'high' THEN 4
                     WHEN 'xhigh' THEN 5
                     WHEN 'maximum' THEN 6
                     ELSE 7
                 END ASC
                 LIMIT 1),
                'none'
            ),
            t.updated_at
        FROM title_generation_settings AS t
        WHERE t.id = 1
          AND t.harness IS NOT NULL
          AND length(trim(t.harness)) > 0
          AND t.model IS NOT NULL
          AND length(trim(t.model)) > 0;
        INSERT INTO model_role_defaults (role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at)
        SELECT
            'title_generation',
            1,
            'same_as_conversation',
            NULL,
            NULL,
            NULL,
            t.updated_at
        FROM title_generation_settings AS t
        WHERE t.id = 1
          AND t.harness IS NOT NULL
          AND length(trim(t.harness)) > 0
          AND t.model IS NOT NULL
          AND length(trim(t.model)) > 0;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(55),
        name: "create_harness_model_aliases",
        sql: "CREATE TABLE harness_model_aliases (
            harness TEXT NOT NULL CHECK (length(trim(harness)) > 0),
            wire_alias TEXT NOT NULL CHECK (length(trim(wire_alias)) > 0),
            resolved_model_id TEXT NOT NULL CHECK (length(trim(resolved_model_id)) > 0),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (harness, wire_alias)
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(56),
        name: "create_system_prompt_and_skill_injection_blocks",
        sql: "CREATE TABLE block_system_prompt (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            content TEXT NOT NULL
        ) STRICT;
        CREATE TABLE block_skill_injection (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            phase TEXT NOT NULL CHECK (phase IN ('session_start', 'turn_addendum', 'model_guidance', 'subagent_start'))
        ) STRICT;
        CREATE TABLE block_skill_injection_items (
            block_id INTEGER NOT NULL REFERENCES block_skill_injection(block_id) ON DELETE CASCADE,
            item_order INTEGER NOT NULL CHECK (item_order >= 0),
            item_id TEXT NOT NULL,
            title TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('skill', 'environment', 'model_guidance', 'review_protocol', 'review_lens')),
            content TEXT NOT NULL,
            PRIMARY KEY (block_id, item_order)
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(57),
        name: "add_conversation_in_tree",
        sql: "ALTER TABLE conversations
            ADD COLUMN in_tree INTEGER NOT NULL DEFAULT 0 CHECK (in_tree IN (0, 1));
        UPDATE conversations
            SET in_tree = 1
            WHERE conversation_kind = 'coding'
              AND worktree_id IS NULL
              AND project_id IN (SELECT id FROM projects WHERE source_kind = 'local');",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(58),
        name: "add_security_model_role",
        sql: "CREATE TABLE model_role_defaults_next (
            role TEXT NOT NULL CHECK (role IN (
                'session_orchestrator',
                'implementer',
                'code_reviewer',
                'security',
                'designer',
                'copywriter',
                'quick_mechanical',
                'title_generation'
            )),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            entry_kind TEXT NOT NULL CHECK (entry_kind IN ('same_as_conversation', 'specific')),
            harness TEXT CHECK (harness IS NULL OR length(trim(harness)) > 0),
            model_id TEXT CHECK (model_id IS NULL OR length(trim(model_id)) > 0),
            reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (role, sort_order),
            CHECK (
                (entry_kind = 'same_as_conversation'
                 AND role != 'session_orchestrator'
                 AND harness IS NULL
                 AND model_id IS NULL
                 AND reasoning_effort IS NULL)
                OR
                (entry_kind = 'specific'
                 AND harness IS NOT NULL
                 AND model_id IS NOT NULL
                 AND reasoning_effort IS NOT NULL)
            )
        ) STRICT;
        INSERT INTO model_role_defaults_next (
            role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at
        )
        SELECT role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at
        FROM model_role_defaults;
        DROP TABLE model_role_defaults;
        ALTER TABLE model_role_defaults_next RENAME TO model_role_defaults;
        CREATE UNIQUE INDEX idx_model_role_defaults_same_once
            ON model_role_defaults(role)
            WHERE entry_kind = 'same_as_conversation';
        CREATE UNIQUE INDEX idx_model_role_defaults_specific_once
            ON model_role_defaults(role, harness, model_id)
            WHERE entry_kind = 'specific';",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(59),
        name: "add_code_review_groups",
        sql: "CREATE TABLE code_review_groups (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            base_ref TEXT CHECK (base_ref IS NULL OR length(trim(base_ref)) > 0),
            workspace_subdir TEXT NOT NULL,
            board_task_key TEXT CHECK (board_task_key IS NULL OR length(trim(board_task_key)) > 0),
            touched_file_count INTEGER NOT NULL DEFAULT 0 CHECK (touched_file_count >= 0),
            is_rereview INTEGER NOT NULL DEFAULT 0 CHECK (is_rereview IN (0, 1)),
            created_at INTEGER NOT NULL
        ) STRICT;
        CREATE INDEX idx_code_review_groups_parent_conv
            ON code_review_groups(parent_conversation_id);
        CREATE TABLE code_review_group_skipped_lenses (
            review_group_id INTEGER NOT NULL REFERENCES code_review_groups(id) ON DELETE CASCADE,
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            lens_id TEXT NOT NULL CHECK (length(trim(lens_id)) > 0),
            lens_title TEXT NOT NULL CHECK (length(trim(lens_title)) > 0),
            reason TEXT NOT NULL,
            PRIMARY KEY (review_group_id, sort_order)
        ) STRICT;
        ALTER TABLE subagents
            ADD COLUMN review_group_id INTEGER REFERENCES code_review_groups(id) ON DELETE SET NULL;
        ALTER TABLE subagents
            ADD COLUMN review_lens_id TEXT CHECK (review_lens_id IS NULL OR length(trim(review_lens_id)) > 0);
        ALTER TABLE subagents
            ADD COLUMN review_lens_title TEXT CHECK (review_lens_title IS NULL OR length(trim(review_lens_title)) > 0);
        CREATE INDEX idx_subagents_review_group
            ON subagents(review_group_id)
            WHERE review_group_id IS NOT NULL;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(60),
        name: "add_subagent_invocation_metadata",
        sql: "CREATE TABLE subagent_invocations (
            subagent_id INTEGER PRIMARY KEY REFERENCES subagents(id) ON DELETE CASCADE,
            source_tool TEXT NOT NULL CHECK (source_tool IN ('subagent_spawn', 'code_review')),
            raw_arguments_json TEXT NOT NULL CHECK (length(trim(raw_arguments_json)) > 0),
            requested_model TEXT CHECK (requested_model IS NULL OR length(trim(requested_model)) > 0),
            initial_resolved_model TEXT NOT NULL CHECK (length(trim(initial_resolved_model)) > 0),
            model_source TEXT NOT NULL CHECK (model_source IN ('explicit_override', 'role_default', 'inherited_from_parent', 'catalog_default')),
            model_role TEXT CHECK (model_role IS NULL OR model_role IN (
                'session_orchestrator',
                'implementer',
                'code_reviewer',
                'security',
                'designer',
                'copywriter',
                'quick_mechanical',
                'title_generation'
            )),
            reasoning_effort_source TEXT NOT NULL CHECK (reasoning_effort_source IN (
                'explicit_override',
                'adjusted_for_model',
                'role_default',
                'inherited_from_parent',
                'model_default'
            )),
            requested_reasoning_effort TEXT CHECK (requested_reasoning_effort IS NULL OR requested_reasoning_effort IN (
                'none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum'
            )),
            skill_role TEXT NOT NULL CHECK (length(trim(skill_role)) > 0),
            skill_role_explicit INTEGER NOT NULL CHECK (skill_role_explicit IN (0, 1)),
            actions_json TEXT NOT NULL DEFAULT '[]',
            explicit_actions_json TEXT NOT NULL DEFAULT '[]',
            workspace_subdir_explicit INTEGER NOT NULL CHECK (workspace_subdir_explicit IN (0, 1)),
            read_only INTEGER NOT NULL CHECK (read_only IN (0, 1)),
            allow_nested_subagents INTEGER NOT NULL CHECK (allow_nested_subagents IN (0, 1)),
            allow_nested_subagents_provenance TEXT NOT NULL CHECK (allow_nested_subagents_provenance IN (
                'explicit',
                'defaulted',
                'enforced_read_only',
                'overridden_read_only'
            )),
            scoped_task_id INTEGER,
            scoped_task_id_explicit INTEGER NOT NULL DEFAULT 0 CHECK (scoped_task_id_explicit IN (0, 1)),
            allowed_permissions_json TEXT,
            allowed_permissions_provenance TEXT NOT NULL CHECK (allowed_permissions_provenance IN (
                'explicit',
                'defaulted',
                'enforced_read_only',
                'overridden_read_only'
            )),
            allowed_tracks_json TEXT,
            allowed_target_statuses_json TEXT,
            allowed_subtask_target_statuses_json TEXT,
            code_review_task_id INTEGER,
            code_review_task_source TEXT CHECK (code_review_task_source IS NULL OR code_review_task_source IN (
                'explicit',
                'active_claim',
                'parent_scoped_task'
            )),
            code_review_requested_lenses_json TEXT,
            code_review_author_model TEXT CHECK (code_review_author_model IS NULL OR length(trim(code_review_author_model)) > 0),
            code_review_author_model_explicit INTEGER NOT NULL DEFAULT 0 CHECK (code_review_author_model_explicit IN (0, 1)),
            code_review_focus TEXT CHECK (code_review_focus IS NULL OR length(trim(code_review_focus)) > 0),
            code_review_has_author_summary INTEGER NOT NULL DEFAULT 0 CHECK (code_review_has_author_summary IN (0, 1)),
            code_review_has_previous_findings INTEGER NOT NULL DEFAULT 0 CHECK (code_review_has_previous_findings IN (0, 1)),
            CHECK (
                (model_source = 'role_default' AND model_role IS NOT NULL)
                OR (model_source <> 'role_default' AND model_role IS NULL)
            ),
            CHECK (reasoning_effort_source <> 'adjusted_for_model' OR requested_reasoning_effort IS NOT NULL),
            CHECK (scoped_task_id IS NOT NULL OR scoped_task_id_explicit = 0),
            CHECK (
                (code_review_task_id IS NULL AND code_review_task_source IS NULL)
                OR (code_review_task_id IS NOT NULL AND code_review_task_source IS NOT NULL)
            ),
            CHECK (
                source_tool = 'code_review'
                OR (
                    code_review_task_id IS NULL
                    AND code_review_task_source IS NULL
                    AND code_review_requested_lenses_json IS NULL
                    AND code_review_author_model IS NULL
                    AND code_review_author_model_explicit = 0
                    AND code_review_focus IS NULL
                    AND code_review_has_author_summary = 0
                    AND code_review_has_previous_findings = 0
                )
            )
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(61),
        name: "create_system_notice_blocks",
        sql: "CREATE TABLE block_system_notice (
            block_id INTEGER PRIMARY KEY REFERENCES blocks(id) ON DELETE CASCADE,
            category TEXT NOT NULL CHECK (category IN (
                'vm_cpu',
                'vm_memory',
                'vm_storage',
                'vm_rescue',
                'vm_cleanup',
                'system'
            )),
            source TEXT NOT NULL,
            content TEXT NOT NULL
        ) STRICT;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(62),
        name: "add_implicit_projects",
        sql: "CREATE TABLE projects_v62 (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            root_path TEXT NOT NULL,
            source_kind TEXT NOT NULL DEFAULT 'local' CHECK (source_kind IN ('local', 'managed_git')),
            remote_url TEXT CHECK (remote_url IS NULL OR length(trim(remote_url)) > 0),
            is_implicit INTEGER NOT NULL DEFAULT 0 CHECK (is_implicit IN (0, 1)),
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        ) STRICT;
        INSERT INTO projects_v62 (
            id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
        )
        SELECT id, name, root_path, source_kind, remote_url, 0, created_at, updated_at
        FROM projects;
        DROP TABLE projects;
        ALTER TABLE projects_v62 RENAME TO projects;
        CREATE UNIQUE INDEX idx_projects_explicit_root_path
            ON projects(root_path)
            WHERE is_implicit = 0;
        CREATE UNIQUE INDEX idx_projects_single_implicit
            ON projects(is_implicit)
            WHERE is_implicit = 1;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(63),
        name: "add_low_level_engineering_model_role",
        sql: "CREATE TABLE model_role_defaults_next (
            role TEXT NOT NULL CHECK (role IN (
                'session_orchestrator',
                'implementer',
                'low_level_engineering',
                'code_reviewer',
                'security',
                'designer',
                'copywriter',
                'quick_mechanical',
                'title_generation'
            )),
            sort_order INTEGER NOT NULL CHECK (sort_order >= 0),
            entry_kind TEXT NOT NULL CHECK (entry_kind IN ('same_as_conversation', 'specific')),
            harness TEXT CHECK (harness IS NULL OR length(trim(harness)) > 0),
            model_id TEXT CHECK (model_id IS NULL OR length(trim(model_id)) > 0),
            reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum')),
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (role, sort_order),
            CHECK (
                (entry_kind = 'same_as_conversation'
                 AND role != 'session_orchestrator'
                 AND harness IS NULL
                 AND model_id IS NULL
                 AND reasoning_effort IS NULL)
                OR
                (entry_kind = 'specific'
                 AND harness IS NOT NULL
                 AND model_id IS NOT NULL
                 AND reasoning_effort IS NOT NULL)
            )
        ) STRICT;
        INSERT INTO model_role_defaults_next (
            role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at
        )
        SELECT role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at
        FROM model_role_defaults;
        DROP TABLE model_role_defaults;
        ALTER TABLE model_role_defaults_next RENAME TO model_role_defaults;
        CREATE UNIQUE INDEX idx_model_role_defaults_same_once
            ON model_role_defaults(role)
            WHERE entry_kind = 'same_as_conversation';
        CREATE UNIQUE INDEX idx_model_role_defaults_specific_once
            ON model_role_defaults(role, harness, model_id)
            WHERE entry_kind = 'specific';
        CREATE TABLE subagent_invocations_next (
            subagent_id INTEGER PRIMARY KEY REFERENCES subagents(id) ON DELETE CASCADE,
            source_tool TEXT NOT NULL CHECK (source_tool IN ('subagent_spawn', 'code_review')),
            raw_arguments_json TEXT NOT NULL CHECK (length(trim(raw_arguments_json)) > 0),
            requested_model TEXT CHECK (requested_model IS NULL OR length(trim(requested_model)) > 0),
            initial_resolved_model TEXT NOT NULL CHECK (length(trim(initial_resolved_model)) > 0),
            model_source TEXT NOT NULL CHECK (model_source IN ('explicit_override', 'role_default', 'inherited_from_parent', 'catalog_default')),
            model_role TEXT CHECK (model_role IS NULL OR model_role IN (
                'session_orchestrator',
                'implementer',
                'low_level_engineering',
                'code_reviewer',
                'security',
                'designer',
                'copywriter',
                'quick_mechanical',
                'title_generation'
            )),
            reasoning_effort_source TEXT NOT NULL CHECK (reasoning_effort_source IN (
                'explicit_override',
                'adjusted_for_model',
                'role_default',
                'inherited_from_parent',
                'model_default'
            )),
            requested_reasoning_effort TEXT CHECK (requested_reasoning_effort IS NULL OR requested_reasoning_effort IN (
                'none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'maximum'
            )),
            skill_role TEXT NOT NULL CHECK (length(trim(skill_role)) > 0),
            skill_role_explicit INTEGER NOT NULL CHECK (skill_role_explicit IN (0, 1)),
            actions_json TEXT NOT NULL DEFAULT '[]',
            explicit_actions_json TEXT NOT NULL DEFAULT '[]',
            workspace_subdir_explicit INTEGER NOT NULL CHECK (workspace_subdir_explicit IN (0, 1)),
            read_only INTEGER NOT NULL CHECK (read_only IN (0, 1)),
            allow_nested_subagents INTEGER NOT NULL CHECK (allow_nested_subagents IN (0, 1)),
            allow_nested_subagents_provenance TEXT NOT NULL CHECK (allow_nested_subagents_provenance IN (
                'explicit',
                'defaulted',
                'enforced_read_only',
                'overridden_read_only'
            )),
            scoped_task_id INTEGER,
            scoped_task_id_explicit INTEGER NOT NULL DEFAULT 0 CHECK (scoped_task_id_explicit IN (0, 1)),
            allowed_permissions_json TEXT,
            allowed_permissions_provenance TEXT NOT NULL CHECK (allowed_permissions_provenance IN (
                'explicit',
                'defaulted',
                'enforced_read_only',
                'overridden_read_only'
            )),
            allowed_tracks_json TEXT,
            allowed_target_statuses_json TEXT,
            allowed_subtask_target_statuses_json TEXT,
            code_review_task_id INTEGER,
            code_review_task_source TEXT CHECK (code_review_task_source IS NULL OR code_review_task_source IN (
                'explicit',
                'active_claim',
                'parent_scoped_task'
            )),
            code_review_requested_lenses_json TEXT,
            code_review_author_model TEXT CHECK (code_review_author_model IS NULL OR length(trim(code_review_author_model)) > 0),
            code_review_author_model_explicit INTEGER NOT NULL DEFAULT 0 CHECK (code_review_author_model_explicit IN (0, 1)),
            code_review_focus TEXT CHECK (code_review_focus IS NULL OR length(trim(code_review_focus)) > 0),
            code_review_has_author_summary INTEGER NOT NULL DEFAULT 0 CHECK (code_review_has_author_summary IN (0, 1)),
            code_review_has_previous_findings INTEGER NOT NULL DEFAULT 0 CHECK (code_review_has_previous_findings IN (0, 1)),
            CHECK (
                (model_source = 'role_default' AND model_role IS NOT NULL)
                OR (model_source <> 'role_default' AND model_role IS NULL)
            ),
            CHECK (reasoning_effort_source <> 'adjusted_for_model' OR requested_reasoning_effort IS NOT NULL),
            CHECK (scoped_task_id IS NOT NULL OR scoped_task_id_explicit = 0),
            CHECK (
                (code_review_task_id IS NULL AND code_review_task_source IS NULL)
                OR (code_review_task_id IS NOT NULL AND code_review_task_source IS NOT NULL)
            ),
            CHECK (
                source_tool = 'code_review'
                OR (
                    code_review_task_id IS NULL
                    AND code_review_task_source IS NULL
                    AND code_review_requested_lenses_json IS NULL
                    AND code_review_author_model IS NULL
                    AND code_review_author_model_explicit = 0
                    AND code_review_focus IS NULL
                    AND code_review_has_author_summary = 0
                    AND code_review_has_previous_findings = 0
                )
            )
        ) STRICT;
        INSERT INTO subagent_invocations_next (
            subagent_id,
            source_tool,
            raw_arguments_json,
            requested_model,
            initial_resolved_model,
            model_source,
            model_role,
            reasoning_effort_source,
            requested_reasoning_effort,
            skill_role,
            skill_role_explicit,
            actions_json,
            explicit_actions_json,
            workspace_subdir_explicit,
            read_only,
            allow_nested_subagents,
            allow_nested_subagents_provenance,
            scoped_task_id,
            scoped_task_id_explicit,
            allowed_permissions_json,
            allowed_permissions_provenance,
            allowed_tracks_json,
            allowed_target_statuses_json,
            allowed_subtask_target_statuses_json,
            code_review_task_id,
            code_review_task_source,
            code_review_requested_lenses_json,
            code_review_author_model,
            code_review_author_model_explicit,
            code_review_focus,
            code_review_has_author_summary,
            code_review_has_previous_findings
        )
        SELECT
            subagent_id,
            source_tool,
            raw_arguments_json,
            requested_model,
            initial_resolved_model,
            model_source,
            model_role,
            reasoning_effort_source,
            requested_reasoning_effort,
            skill_role,
            skill_role_explicit,
            actions_json,
            explicit_actions_json,
            workspace_subdir_explicit,
            read_only,
            allow_nested_subagents,
            allow_nested_subagents_provenance,
            scoped_task_id,
            scoped_task_id_explicit,
            allowed_permissions_json,
            allowed_permissions_provenance,
            allowed_tracks_json,
            allowed_target_statuses_json,
            allowed_subtask_target_statuses_json,
            code_review_task_id,
            code_review_task_source,
            code_review_requested_lenses_json,
            code_review_author_model,
            code_review_author_model_explicit,
            code_review_focus,
            code_review_has_author_summary,
            code_review_has_previous_findings
        FROM subagent_invocations;
        DROP TABLE subagent_invocations;
        ALTER TABLE subagent_invocations_next RENAME TO subagent_invocations;",
        disables_foreign_keys: false,
    },
    Migration {
        version: SchemaVersion::new(64),
        name: "add_board_draft_slugs",
        sql: "CREATE TABLE board_entry_facts_v64 (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            fact_kind TEXT NOT NULL CHECK (fact_kind IN (
                'task_title',
                'task_description',
                'task_stored_status',
                'task_parent',
                'task_milestone',
                'task_track',
                'task_type',
                'task_actor_link',
                'task_deleted',
                'milestone_title',
                'milestone_description',
                'milestone_deleted',
                'task_relation_from',
                'task_relation_to',
                'task_relation_kind',
                'task_relation_deleted',
                'milestone_dependency_milestone',
                'milestone_dependency_target',
                'milestone_dependency_deleted',
                'snippet_task',
                'snippet_content',
                'snippet_source',
                'snippet_deleted',
                'comment_task',
                'comment_parent',
                'comment_author',
                'comment_actor_link',
                'comment_block',
                'comment_deleted',
                'draft_target',
                'draft_kind',
                'draft_slug',
                'draft_title',
                'draft_file_path',
                'draft_stored_file',
                'draft_author',
                'draft_status',
                'draft_feedback',
                'draft_decided_at',
                'draft_last_touched_conversation',
                'draft_pending_rejection',
                'draft_deleted',
                'evidence_task',
                'evidence_kind',
                'evidence_title',
                'evidence_summary',
                'evidence_reference',
                'evidence_author',
                'evidence_deleted',
                'request_task',
                'request_question',
                'request_status',
                'request_answer',
                'request_author',
                'request_resolved_at',
                'request_deleted'
            )),
            entity_kind TEXT NOT NULL CHECK (entity_kind IN (
                'task',
                'milestone',
                'task_relation',
                'milestone_dependency',
                'task_snippet',
                'task_comment',
                'draft',
                'task_evidence',
                'task_request'
            )),
            entity_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index)
        ) STRICT;
        INSERT INTO board_entry_facts_v64 (
            entry_row_id, fact_index, fact_kind, entity_kind, entity_id
        )
        SELECT entry_row_id, fact_index, fact_kind, entity_kind, entity_id
        FROM board_entry_facts;
        DROP TABLE board_entry_facts;
        ALTER TABLE board_entry_facts_v64 RENAME TO board_entry_facts;
        CREATE INDEX idx_board_entry_facts_entity
            ON board_entry_facts(entity_kind, entity_id, entry_row_id);
        CREATE TABLE board_fact_draft_slug (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            draft_id INTEGER NOT NULL,
            slug TEXT CHECK (slug IS NULL OR (length(slug) > 0 AND length(slug) <= 80)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;",
        disables_foreign_keys: true,
    },
    Migration {
        version: SchemaVersion::new(65),
        name: "add_board_task_creator",
        sql: "CREATE TABLE board_entry_facts_v65 (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            fact_kind TEXT NOT NULL CHECK (fact_kind IN (
                'task_title',
                'task_description',
                'task_stored_status',
                'task_parent',
                'task_milestone',
                'task_track',
                'task_type',
                'task_actor_link',
                'task_creator',
                'task_deleted',
                'milestone_title',
                'milestone_description',
                'milestone_deleted',
                'task_relation_from',
                'task_relation_to',
                'task_relation_kind',
                'task_relation_deleted',
                'milestone_dependency_milestone',
                'milestone_dependency_target',
                'milestone_dependency_deleted',
                'snippet_task',
                'snippet_content',
                'snippet_source',
                'snippet_deleted',
                'comment_task',
                'comment_parent',
                'comment_author',
                'comment_actor_link',
                'comment_block',
                'comment_deleted',
                'draft_target',
                'draft_kind',
                'draft_slug',
                'draft_title',
                'draft_file_path',
                'draft_stored_file',
                'draft_author',
                'draft_status',
                'draft_feedback',
                'draft_decided_at',
                'draft_last_touched_conversation',
                'draft_pending_rejection',
                'draft_deleted',
                'evidence_task',
                'evidence_kind',
                'evidence_title',
                'evidence_summary',
                'evidence_reference',
                'evidence_author',
                'evidence_deleted',
                'request_task',
                'request_question',
                'request_status',
                'request_answer',
                'request_author',
                'request_resolved_at',
                'request_deleted'
            )),
            entity_kind TEXT NOT NULL CHECK (entity_kind IN (
                'task',
                'milestone',
                'task_relation',
                'milestone_dependency',
                'task_snippet',
                'task_comment',
                'draft',
                'task_evidence',
                'task_request'
            )),
            entity_id INTEGER NOT NULL,
            PRIMARY KEY (entry_row_id, fact_index)
        ) STRICT;
        INSERT INTO board_entry_facts_v65 (
            entry_row_id, fact_index, fact_kind, entity_kind, entity_id
        )
        SELECT entry_row_id, fact_index, fact_kind, entity_kind, entity_id
        FROM board_entry_facts;
        DROP TABLE board_entry_facts;
        ALTER TABLE board_entry_facts_v65 RENAME TO board_entry_facts;
        CREATE INDEX idx_board_entry_facts_entity
            ON board_entry_facts(entity_kind, entity_id, entry_row_id);
        CREATE TABLE board_fact_task_creator (
            entry_row_id INTEGER NOT NULL REFERENCES board_entries(row_id) ON DELETE CASCADE,
            fact_index INTEGER NOT NULL CHECK (fact_index >= 0),
            task_id INTEGER NOT NULL,
            author_kind TEXT NOT NULL CHECK (author_kind IN ('user', 'agent')),
            author_label TEXT NOT NULL,
            conversation_id INTEGER,
            conversation_kind TEXT CHECK (conversation_kind IS NULL OR conversation_kind IN ('manager', 'coding')),
            CHECK ((conversation_id IS NULL) = (conversation_kind IS NULL)),
            PRIMARY KEY (entry_row_id, fact_index),
            FOREIGN KEY (entry_row_id, fact_index) REFERENCES board_entry_facts(entry_row_id, fact_index) ON DELETE CASCADE
        ) STRICT;",
        disables_foreign_keys: true,
    },
];
