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
INSERT INTO registry (tenant, id, version, kind, metadata)
VALUES
    ('acme', 'model', '1.0.0', 'model', '{"id":"model","version":"1.0.0","kind":"model","config":{"provider":"openrouter","model_id":"anthropic/model","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}}'),
    ('acme', 'agent', '1.0.0', 'agent', '{
        "id": "agent", "version": "1.0.0", "kind": "agent",
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [{"kind": "tool", "target": {"registry_deployment": "aidash://fixture", "id": "aidash.memory_repl", "version": "1.0.0"}}],
            "remove_default": ["memory_reflect", "task_create", "memory_recall", "memory_mutate"]
        }
    }'),
    ('acme', 'mkt-agent', '1.0.0', 'agent', '{
        "id": "mkt-agent", "version": "1.0.0", "kind": "agent", "installation": {"contract": "1"},
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [], "remove_default": ["memory_mutate"]
        }
    }'),
    ('acme', 'aidash.conductor', '0.1.0', 'agent', '{
        "id": "aidash.conductor", "version": "0.1.0", "kind": "agent",
        "config": {
            "model": {"id": "model", "version": "1.0.0"}, "instructions": "Work",
            "bindings": [], "remove_default": ["memory_recall", "task_create", "memory_mutate"]
        }
    }');
SET session_replication_role = origin;
