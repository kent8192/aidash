-- Rows present on a database that already applied registry/0136 and
-- knowledge/0088 (#2003) before upgrading with registry/0137 and knowledge/0090.
SET session_replication_role = replica;
-- Rows of the retired kind are older than `registry_active_kind`, which is NOT
-- VALID and so keeps them. Lift it only while this fixture writes them.
CREATE TEMP TABLE active_kind AS SELECT pg_get_constraintdef(oid) AS def
    FROM pg_constraint WHERE conname = 'registry_active_kind' AND conrelid = 'public.registry'::regclass;
ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind;
INSERT INTO registry (tenant, id, version, kind, metadata) VALUES
    ('acme', 'model', '1.0.0', 'model', '{"id":"model","version":"1.0.0","kind":"model","name":{"en":"Model"},"description":{"en":"Model"},"schema":{"type":"object"},"config":{"provider":"openrouter","model_id":"anthropic/model","endpoint":"http://127.0.0.1:1/v1","context_window":32768,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}}'),
    ('acme', 'custom-memory-provider', '1.0.0', 'memory', '{"id":"custom-memory-provider","version":"1.0.0","kind":"memory","name":{"en":"Legacy"},"description":{"en":"Legacy"},"schema":{"type":"object"},"config":{"endpoint":"http://127.0.0.1:1/memory"}}'),
    ('acme', 'upgraded-agent', '1.0.0', 'agent', '{"id":"upgraded-agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"schema":{"type":"object"},"binding_normalization":{"schema_version":2,"registry_deployment":"aidash://fixture","bindings":[]},"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"Work","bindings":[{"kind":"memory","target":{"registry_deployment":"aidash://fixture","id":"custom-memory-provider","version":"1.0.0"}}],"remove_default":["memory_lookup"]}}');
INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, control, context, pending, causes, created_at, updated_at) VALUES
    ('00000000-0000-0000-0000-000000000303'::uuid, 'acme', gen_random_uuid(), '00000000-0000-0000-0000-000000000301'::uuid, 'node-a', 'aidash://fixture/node-a', 'upgraded-agent', '1.0.0', 'COMPLETED', 'ACTIVE', '[]'::jsonb, '{}'::jsonb, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000304'::uuid, 'acme', gen_random_uuid(), '00000000-0000-0000-0000-000000000301'::uuid, 'node-a', 'aidash://fixture/node-a', 'upgraded-agent', '1.0.0', 'COMPLETED', 'ACTIVE', '[]'::jsonb, '{}'::jsonb, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000307'::uuid, 'acme', gen_random_uuid(), '00000000-0000-0000-0000-000000000301'::uuid, 'node-a', 'aidash://fixture/node-a', 'upgraded-agent', '1.0.0', 'COMPLETED', 'ACTIVE', '[]'::jsonb, '{}'::jsonb, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000308'::uuid, 'acme', gen_random_uuid(), '00000000-0000-0000-0000-000000000301'::uuid, 'node-a', 'aidash://fixture/node-a', 'upgraded-agent', '1.0.0', 'COMPLETED', 'ACTIVE', '[]'::jsonb, '{}'::jsonb, '{}'::jsonb, now(), now());
INSERT INTO authorization_run_reads (run_id, tenant, thread_id, resource_kind, resource_id) VALUES
    ('00000000-0000-0000-0000-000000000303'::uuid, 'acme', '00000000-0000-0000-0000-000000000302'::uuid, 'workspace_events', '00000000-0000-0000-0000-000000000302'::uuid);
INSERT INTO drive_read_dependencies (id, tenant, run_id, drive_id, version, path, prefix, observation_hash, members) VALUES
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000304'::uuid, '00000000-0000-0000-0000-000000000305'::uuid, 1, 'docs/', true, 'hash', '[]'::jsonb);
INSERT INTO drive_versions (id, tenant, drive_id, version, author, created_at, change_count, run_id) VALUES
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000305'::uuid, 2, 'alice', now(), 1, '00000000-0000-0000-0000-000000000304'::uuid);
INSERT INTO drive_entries (id, tenant, drive_id, path, digest, size, media_type, added_in_version, indexed) VALUES
    ('00000000-0000-0000-0000-000000000306'::uuid, 'acme', '00000000-0000-0000-0000-000000000305'::uuid, 'docs/derived.md', 'sha256:00', 10, 'text/markdown', 2, false);
INSERT INTO drive_run_reads (id, tenant, thread_id, run_id, entry_id) VALUES
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000309'::uuid, '00000000-0000-0000-0000-000000000304'::uuid, '00000000-0000-0000-0000-000000000306'::uuid),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000301'::uuid, '00000000-0000-0000-0000-000000000307'::uuid, '00000000-0000-0000-0000-000000000306'::uuid);
INSERT INTO memory_sources (id, tenant, source_kind, source_key, source_revision, scope_kind, status, do_not_relearn, fence_epoch, metadata) VALUES
    ('00000000-0000-0000-0000-000000000311'::uuid, 'acme', 'run', 'upg-valid', 1, 'personal', 'complete', false, 0, '{"origin":{"origin_case_id":"00000000-0000-0000-0000-000000000399","origin_run_id":"00000000-0000-0000-0000-000000000303","third_party_restricted":true,"scope":{"personal":{"subject":"alice"}}},"third_party_restricted":true,"thread_id":"00000000-0000-0000-0000-000000000301"}'::jsonb),
    ('00000000-0000-0000-0000-000000000312'::uuid, 'acme', 'memory_edit', 'upg-malformed-edit', 1, 'personal', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000303","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","publishable":false,"read_threads":["unrecoverable-private-thread"]}'::jsonb),
    ('00000000-0000-0000-0000-000000000313'::uuid, 'acme', 'run', 'upg-malformed-scope', 1, 'personal', 'complete', false, 0, '{"origin":{"origin_case_id":"00000000-0000-0000-0000-000000000399","origin_run_id":"00000000-0000-0000-0000-000000000303","third_party_restricted":true,"scope":{"personal":{}}},"third_party_restricted":true,"thread_id":"00000000-0000-0000-0000-000000000301"}'::jsonb),
    ('00000000-0000-0000-0000-000000000314'::uuid, 'acme', 'memory_edit', 'upg-prefix-personal', 1, 'personal', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000304","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb),
    ('00000000-0000-0000-0000-000000000315'::uuid, 'acme', 'memory_edit', 'upg-prefix-shared', 1, 'node', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000304","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","node":"node-a","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb),
    ('00000000-0000-0000-0000-000000000316'::uuid, 'acme', 'memory_edit', '00000000-0000-0000-0000-000000000307:00000000-0000-0000-0000-000000000323:1', 1, 'node', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000307","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","node":"node-a","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb),
    ('00000000-0000-0000-0000-000000000317'::uuid, 'acme', 'memory_edit', '00000000-0000-0000-0000-000000000303:00000000-0000-0000-0000-000000000324:1', 1, 'node', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000303","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","node":"node-a","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb),
    ('00000000-0000-0000-0000-000000000318'::uuid, 'acme', 'memory_edit', '00000000-0000-0000-0000-000000000304:00000000-0000-0000-0000-000000000324:2', 2, 'node', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000304","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","node":"node-a","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb),
    ('00000000-0000-0000-0000-000000000319'::uuid, 'acme', 'memory_edit', '00000000-0000-0000-0000-000000000308:00000000-0000-0000-0000-000000000324:3', 3, 'node', 'complete', false, 0, '{"run_id":"00000000-0000-0000-0000-000000000308","thread_id":"00000000-0000-0000-0000-000000000301","owner_subject":"alice","node":"node-a","publishable":true,"read_threads":[],"restricted_threads":null}'::jsonb);
INSERT INTO memory_documents (id, tenant, node, scope_kind, owner_kind, owner_id, virtual_path, doc_kind, title, body, categories, maturity, verification, revision, revoked, metadata, created_at, updated_at) VALUES
    ('00000000-0000-0000-0000-000000000321'::uuid, 'acme', NULL, 'personal', 'subject', 'alice', 'topics/from-read-thread.md', 'topic', 'From read', 'body', '[]'::jsonb, 'pattern', 'unverified', 1, false, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000322'::uuid, 'acme', 'node-a', 'node', NULL, NULL, 'topics/shared-prefix.md', 'topic', 'Shared', 'body', '[]'::jsonb, 'pattern', 'unverified', 1, false, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000323'::uuid, 'acme', 'node-a', 'node', NULL, NULL, 'topics/shared-drive-read.md', 'topic', 'Drive read', 'body', '[]'::jsonb, 'pattern', 'unverified', 1, false, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000324'::uuid, 'acme', 'node-a', 'node', NULL, NULL, 'topics/shared-lineage.md', 'topic', 'Lineage', 'body', '[]'::jsonb, 'pattern', 'unverified', 3, false, '{}'::jsonb, now(), now()),
    ('00000000-0000-0000-0000-000000000325'::uuid, 'acme', 'node-a', 'node', NULL, NULL, 'topics/shared-clean-consumer.md', 'topic', 'Clean consumer', 'body', '[]'::jsonb, 'pattern', 'unverified', 1, false, '{}'::jsonb, now(), now());
INSERT INTO memory_document_sources (id, tenant, document_id, document_revision, source_id, source_revision) VALUES
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000321'::uuid, 1, '00000000-0000-0000-0000-000000000311'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000322'::uuid, 1, '00000000-0000-0000-0000-000000000315'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000323'::uuid, 1, '00000000-0000-0000-0000-000000000316'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 1, '00000000-0000-0000-0000-000000000317'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 2, '00000000-0000-0000-0000-000000000317'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 2, '00000000-0000-0000-0000-000000000318'::uuid, 2),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 3, '00000000-0000-0000-0000-000000000317'::uuid, 1),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 3, '00000000-0000-0000-0000-000000000318'::uuid, 2),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000324'::uuid, 3, '00000000-0000-0000-0000-000000000319'::uuid, 3),
    (gen_random_uuid(), 'acme', '00000000-0000-0000-0000-000000000325'::uuid, 1, '00000000-0000-0000-0000-000000000317'::uuid, 1);
DO $$ BEGIN
    EXECUTE (SELECT 'ALTER TABLE public.registry ADD CONSTRAINT registry_active_kind ' || def FROM active_kind);
END $$;
DROP TABLE active_kind;
SET session_replication_role = origin;
