-- PostgreSQL GRANT and conditional privileges on runtime relations cannot be
-- represented by Reinhardt migrations. Run as the owner after migration.
DO $grants$
DECLARE g record;
BEGIN
  -- Keep global non-RLS tables (`identities`, `oidc_exchanges`,
  -- `credential_store_keys`) closed to shared DML roles; grant read-only access
  -- explicitly below only where a runtime role requires it.
  FOR g IN SELECT * FROM (VALUES
    ('identities'), ('oidc_exchanges'), ('credential_store_keys'), ('workspaces')
  ) AS private(rel) WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    EXECUTE format('REVOKE ALL ON TABLE public.%I FROM aidash_dml, aidash_worker, aidash_preview, aidash_egress, PUBLIC', g.rel);
    EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE public.%I TO aidash_server', g.rel);
  END LOOP;

  IF to_regclass('public.identities') IS NOT NULL THEN
    GRANT SELECT ON TABLE public.identities TO aidash_worker, aidash_preview;
  END IF;
  IF to_regclass('public.credential_store_keys') IS NOT NULL THEN
    GRANT SELECT ON TABLE public.credential_store_keys TO aidash_worker, aidash_egress;
  END IF;

  IF to_regclass('public.workspaces') IS NOT NULL THEN
    -- Classify the Workspace projection once so Workers and Previews cannot
    -- mutate immutable Workspace identity or ownership columns directly.
    FOR g IN
      SELECT attname, writable FROM pg_attribute
      JOIN (VALUES
        ('id', false), ('slug', false), ('kind', false),
        ('owner_identity_id', false), ('created_at', false),
        ('label', true), ('dreaming_enabled', true),
        ('monthly_budget_nanocredits', true), ('updated_at', true)
      ) AS workspace_columns(col, writable) ON attname = col
      WHERE attrelid = 'public.workspaces'::regclass AND NOT attisdropped
    LOOP
      EXECUTE format('GRANT SELECT (%I) ON TABLE public.workspaces TO aidash_worker, aidash_preview, aidash_egress', g.attname);
      IF g.writable THEN
        EXECUTE format('GRANT UPDATE (%I) ON TABLE public.workspaces TO aidash_worker', g.attname);
      END IF;
    END LOOP;
    -- RLS references generated column `workspace_id`, and `lock_workspace`
    -- runs `SELECT ... FOR UPDATE`, which PostgreSQL checks against table-level
    -- ACL_SELECT and ACL_UPDATE. Immutable identity columns are guarded by the
    -- `workspaces` BEFORE UPDATE trigger, and INSERT/DELETE stay revoked.
    GRANT SELECT ON TABLE public.workspaces TO aidash_worker, aidash_preview, aidash_egress;
    GRANT UPDATE ON TABLE public.workspaces TO aidash_worker;
  END IF;

  -- Share Workspace-owned application relations with aidash_dml (inherited by
  -- aidash_worker and aidash_server), excluding global non-RLS tables and
  -- `workspaces` (granted column-by-column above).
  FOR g IN
    SELECT c.oid::regclass AS relation, c.relkind,
           string_agg(a.privilege_type, ', ' ORDER BY a.privilege_type) AS privileges
    FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE c.relnamespace = 'public'::regnamespace
      AND (c.relowner = 'aidash_owner'::regrole OR pg_has_role(c.relowner, 'aidash_owner'::regrole, 'MEMBER'))
      AND c.relkind IN ('r','p','S') AND a.grantee = 'aidash_server'::regrole
      AND c.relname NOT IN ('identities', 'oidc_exchanges', 'credential_store_keys', 'workspaces')
      AND a.privilege_type IN ('SELECT', 'INSERT', 'UPDATE', 'DELETE', 'USAGE')
      AND (c.relname <> 'reinhardt_migrations' OR a.privilege_type = 'SELECT')
    GROUP BY c.oid, c.relkind
  LOOP
    EXECUTE format('GRANT %s ON %s %s TO aidash_dml', g.privileges,
                   CASE WHEN g.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, g.relation);
  END LOOP;

  -- Least-privilege grants for aidash_egress and aidash_preview on the
  -- Workspace schema (ADR 0281, ADR 0283, ADR 0286).
  FOR g IN SELECT * FROM (VALUES
    ('aidash_egress', 'SELECT', ARRAY[
      'reinhardt_migrations', 'egress_grants', 'workspace_connections',
      'credential_store_resources', 'credential_store_versions', 'plan_connections',
      'tasks', 'task_runs', 'external_operations', 'tool_consents', 'plugins'
    ]),
    ('aidash_egress', 'SELECT, UPDATE', ARRAY['workspace_connections', 'egress_grants']),
    ('aidash_preview', 'SELECT', ARRAY[
      'reinhardt_migrations', 'workspace_members', 'workspace_files',
      'tasks', 'task_goal_revisions', 'task_runs', 'messages', 'artifacts',
      'completion_candidates', 'judgment_attempts', 'collections',
      'collection_rules', 'collection_records', 'collection_record_versions'
    ])
  ) AS acl(role_name, privileges, relations)
  CROSS JOIN LATERAL unnest(relations) AS t(rel)
  WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    EXECUTE format('GRANT %s ON TABLE public.%I TO %I', g.privileges, g.rel, g.role_name);
  END LOOP;

  -- Least-privilege access for aidash-runner restricted strictly to schema runner
  -- (ADR 0278): zero grants on public or Workspace tables.
  IF to_regnamespace('runner') IS NOT NULL
     AND EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aidash_runner') THEN
    REVOKE ALL ON SCHEMA runner FROM PUBLIC;
    GRANT USAGE ON SCHEMA runner TO aidash_runner;
    GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA runner TO aidash_runner;
  END IF;

  -- Allow memory-recovery maintenance Jobs to run require_migrated() before
  -- verifying the Object Storage revocation ledger (ADR 0276).
  IF to_regclass('public.reinhardt_migrations') IS NOT NULL
     AND EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'aidash_memory_recovery') THEN
    GRANT SELECT ON TABLE public.reinhardt_migrations TO aidash_memory_recovery;
  END IF;
END
$grants$;
