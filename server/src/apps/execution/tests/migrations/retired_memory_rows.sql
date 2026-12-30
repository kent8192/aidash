-- Rows written before the legacy memory engine was retired (#1981).
SET session_replication_role = replica;
INSERT INTO memory_engine_jobs (id, tenant, bank_id, provider_id, provider_version, kind, input, authority, state, attempts, next_attempt, created_at, updated_at)
SELECT gen_random_uuid(), 'acme', gen_random_uuid(), 'provider', '1.0.0', 'learn', input, '{}', 'pending', 0, now(), now(), now()
FROM (VALUES
    ('{"kind":"learn"}'::jsonb),
    ('{"kind":"observation"}'),
    ('{"kind":"versioned_source","episode":null}'),
    ('{"kind":"closing_run"}'),
    ('{"kind":"closing_run","episode":{"kept":true}}'),
    ('{"kind":"versioned_source","episode":{"kept":true}}')
) AS rows (input);
INSERT INTO semantic_indexes (thread_id, tenant, revision, collection, spec)
VALUES ('00000000-0000-0000-0000-0000000000aa', 'acme', 1, 'fixture', '{
    "enabled": true, "auto_context": false, "max_sources": 64, "max_results": 4,
    "max_result_tokens": 4096, "max_input_bytes": 8192, "max_images": 256, "max_image_bytes": 8388608,
    "embedding": {"provider": "openai_compatible", "endpoint": "https://embedding.example/v1", "model": "fixture",
        "model_version": "v1", "dimensions": 3, "inputs": ["text"]},
    "vector": {"provider": "postgres", "endpoint": "local"}
}');
INSERT INTO semantic_entries (id, tenant, thread_id, key, source, metadata, revision, point_id, index_revision, deleted, state, attempts, created_by, authority)
SELECT id, 'acme', '00000000-0000-0000-0000-0000000000aa', key, source, '{}', 1, gen_random_uuid(), 1, false, 'READY', 0, 'alice',
    '{"credential":null,"tenant":"acme","subject":"alice","subjects":[]}'
FROM (VALUES
    ('00000000-0000-0000-0000-000000000001'::uuid, 'memory-unit:1', '{"kind":"unit","id":"00000000-0000-0000-0000-000000000009"}'::jsonb),
    ('00000000-0000-0000-0000-000000000002', 'note', '{"kind":"memory","text":"keep"}')
) AS rows (id, key, source);
INSERT INTO semantic_points (id, tenant, entry_id, collection)
SELECT gen_random_uuid(), 'acme', id, 'fixture' FROM semantic_entries;
-- Rows of the retired kind are older than `registry_active_kind`, which is NOT
-- VALID and so keeps them. Lift it only while this fixture writes them.
CREATE TEMP TABLE active_kind AS SELECT pg_get_constraintdef(oid) AS def
    FROM pg_constraint WHERE conname = 'registry_active_kind' AND conrelid = 'public.registry'::regclass;
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
INSERT INTO registry (tenant, id, version, kind, metadata)
VALUES
    ('acme', 'model', '1.0.0', 'model', '{"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Model"},"schema":{"type":"object"},"config":{"provider":"openrouter","model_id":"anthropic/model","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}}'),
    ('acme', 'custom-memory-provider', '1.0.0', 'memory', '{"id":"custom-memory-provider","version":"1.0.0","kind":"memory","name":{"en":"Legacy Memory"},"description":{"en":"Legacy"},"schema":{"type":"object"},"config":{"endpoint":"http://127.0.0.1:1/memory"}}'),
    ('acme', 'native-conv-source', '1.0.0', 'memory', '{"id":"native-conv-source","version":"1.0.0","kind":"memory","name":{"en":"Conversation"},"description":{"en":"Native"},"schema":{"type":"object"},"config":{"schema_version":1,"source":{"adapter":"conversation_memory"}}}'),
    ('acme', 'native-skill-source', '1.0.0', 'source', '{"id":"native-skill-source","version":"1.0.0","kind":"source","name":{"en":"Skills"},"description":{"en":"Skills"},"schema":{"type":"object"},"config":{"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}}'),
    ('acme', 'agent', '1.0.0', 'agent', '{
        "id": "agent", "version": "1.0.0", "kind": "agent",
        "name": {"en": "Agent"}, "description": {"en": "Agent"}, "schema": {"type": "object"},
        "binding_normalization": {"schema_version": 2, "registry_deployment": "aidash://fixture", "bindings": []},
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [
                {"kind": "tool", "target": {"registry_deployment": "aidash://fixture", "id": "aidash.memory_repl", "version": "1.0.0"}},
                {"kind": "memory", "target": {"registry_deployment": "aidash://fixture", "id": "custom-memory-provider", "version": "1.0.0"}},
                {"kind": "source", "target": {"registry_deployment": "aidash://fixture", "id": "native-skill-source", "version": "1.0.0"}}
            ],
            "remove_default": ["memory_reflect", "task_create", "memory_recall", "memory_mutate"]
        }
    }'),
    ('acme', 'agent-auto-ctx', '1.0.0', 'agent', '{
        "id": "agent-auto-ctx", "version": "1.0.0", "kind": "agent",
        "name": {"en": "Auto"}, "description": {"en": "Auto"}, "schema": {"type": "object"},
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [
                {"kind": "memory", "target": {"registry_deployment": "aidash://fixture", "id": "custom-memory-provider", "version": "1.0.0"}},
                {"kind": "memory", "target": {"registry_deployment": "aidash://fixture", "id": "native-conv-source", "version": "1.0.0"}}
            ],
            "remove_default": []
        }
    }'),
    ('acme', 'mkt-agent', '1.0.0', 'agent', '{
        "id": "mkt-agent", "version": "1.0.0", "kind": "agent",
        "name": {"en": "Marketplace Agent"}, "description": {"en": "Marketplace"}, "schema": {"type": "object"},
        "installation": {"contract": 1, "tenant": "acme", "installation": "mkt-1", "revision": 1},
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [
                {"kind": "memory", "target": {"registry_deployment": "aidash://fixture", "id": "custom-memory-provider", "version": "1.0.0"}}
            ],
            "remove_default": ["memory_mutate"]
        }
    }'),
    ('acme', 'aidash.conductor', '0.1.0', 'agent', '{
        "id": "aidash.conductor", "version": "0.1.0", "kind": "agent",
        "name": {"en": "Conductor"}, "description": {"en": "Conductor"}, "schema": {"type": "object"},
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [], "remove_default": ["memory_recall", "task_create", "memory_mutate"]
        }
    }');
INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, control, context, pending, causes, created_at, updated_at)
VALUES (
    '00000000-0000-0000-0000-000000000101'::uuid,
    'acme',
    '00000000-0000-0000-0000-000000000102'::uuid,
    '00000000-0000-0000-0000-000000000103'::uuid,
    'node-a',
    'aidash://fixture/node-a',
    'agent',
    '1.0.0',
    'COMPLETED',
    'ACTIVE',
    '[]'::jsonb,
    '{}'::jsonb,
    '{}'::jsonb,
    now(),
    now()
);
INSERT INTO authorization_run_reads (run_id, tenant, thread_id, resource_kind, resource_id)
VALUES (
    '00000000-0000-0000-0000-000000000101'::uuid,
    'acme',
    '00000000-0000-0000-0000-000000000104'::uuid,
    'workspace_events',
    '00000000-0000-0000-0000-000000000104'::uuid
);
INSERT INTO memory_sources (id, tenant, source_kind, source_key, source_revision, scope_kind, status, do_not_relearn, fence_epoch, metadata)
VALUES
    ('00000000-0000-0000-0000-000000000201'::uuid, 'acme', 'run', 'legacy-restricted-ep', 1, 'personal', 'complete', false, 0, '{
        "origin": {
            "origin_case_id": "00000000-0000-0000-0000-000000000109",
            "origin_run_id": "00000000-0000-0000-0000-000000000101",
            "third_party_restricted": true,
            "scope": {"personal": {"subject": "alice"}}
        },
        "third_party_restricted": true,
        "thread_id": "00000000-0000-0000-0000-000000000105"
    }'::jsonb),
    ('00000000-0000-0000-0000-000000000202'::uuid, 'acme', 'run', 'legacy-open-ep', 1, 'personal', 'complete', false, 0, '{
        "origin": {
            "origin_case_id": "00000000-0000-0000-0000-000000000109",
            "origin_run_id": null,
            "third_party_restricted": false,
            "scope": {"personal": {"subject": "alice"}}
        },
        "third_party_restricted": false,
        "thread_id": "00000000-0000-0000-0000-000000000105"
    }'::jsonb),
    ('00000000-0000-0000-0000-000000000203'::uuid, 'acme', 'memory_edit', 'legacy-edit', 1, 'personal', 'complete', false, 0, '{
        "run_id": "00000000-0000-0000-0000-000000000101",
        "thread_id": "00000000-0000-0000-0000-000000000105",
        "owner_subject": "alice",
        "publishable": false,
        "read_threads": ["00000000-0000-0000-0000-000000000106"]
    }'::jsonb),
    ('00000000-0000-0000-0000-000000000204'::uuid, 'acme', 'run', 'legacy-missing-run-ep', 1, 'personal', 'complete', false, 0, '{
        "origin": {
            "origin_case_id": "00000000-0000-0000-0000-000000000109",
            "origin_run_id": "00000000-0000-0000-0000-000000000999",
            "third_party_restricted": true,
            "scope": {"personal": {"subject": "alice"}}
        },
        "third_party_restricted": true,
        "thread_id": "00000000-0000-0000-0000-000000000105"
    }'::jsonb);
DO $$ BEGIN
    EXECUTE (SELECT 'ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind ' || def FROM active_kind);
END $$;
DROP TABLE active_kind;
SET session_replication_role = origin;
