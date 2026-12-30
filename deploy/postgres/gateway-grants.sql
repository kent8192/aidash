-- PostgreSQL GRANT and conditional privileges on offering-specific relations
-- cannot be represented by Reinhardt migrations. Run as the owner after migration.
DO $grants$
DECLARE g record;
BEGIN
  -- The Directory can share the default Cell. Replace inherited and retained
  -- table grants before admitting any Cell-bound connection.
  FOR g IN SELECT * FROM (VALUES
    ('cell_directory_cells'), ('cell_node_copies'), ('cell_home_revisions'), ('deployment_administrator_tokens'),
    ('tenants'), ('node_names')
  ) AS private(rel) WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    EXECUTE format('REVOKE ALL ON TABLE public.%I FROM aidash_dml, aidash_worker, aidash_preview, aidash_egress, PUBLIC', g.rel);
    EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE public.%I TO aidash_server', g.rel);
  END LOOP;
  IF to_regclass('public.tenants') IS NOT NULL THEN
    -- Classify the Tenant projection once. Historical schemas can lack newer
    -- settings. Placement (home_cell) is never part of this allowlist.
    FOR g IN
      SELECT attname, writable FROM pg_attribute
      JOIN (VALUES
        ('name', false), ('personal', false), ('created_at', false),
        ('created_by_kind', false), ('created_by_identity', false),
        ('label', true), ('credential_max_seconds', true), ('conductor_model', true),
        ('goal_judge_model', true), ('judgment_settings', true), ('default_time_zone', true)
      ) AS tenant_columns(col, writable) ON attname = col
      WHERE attrelid = 'public.tenants'::regclass AND NOT attisdropped
    LOOP
      EXECUTE format('GRANT SELECT (%I) ON TABLE public.tenants TO aidash_worker, aidash_preview', g.attname);
      IF g.writable THEN
        EXECUTE format('GRANT UPDATE (%I) ON TABLE public.tenants TO aidash_worker', g.attname);
      END IF;
    END LOOP;
  END IF;
  IF to_regclass('public.node_names') IS NOT NULL THEN
    GRANT SELECT (name, tenant, created_at) ON public.node_names TO aidash_worker;
  END IF;
  -- The table grants below exclude views. Worker session lookups use
  -- this invoker-rights view over the Run and its execution scope.
  IF to_regclass('public.core_run_scopes') IS NOT NULL THEN
    GRANT SELECT (run_id, tenant, area_id) ON public.core_run_scopes TO aidash_worker;
  END IF;
  -- Share only the owner's application relations and only the DML actually
  -- held by the server. This also upgrades retained server-only ACLs.
  FOR g IN
    SELECT c.oid::regclass AS relation, c.relkind,
           string_agg(a.privilege_type, ', ' ORDER BY a.privilege_type) AS privileges
    FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE c.relnamespace = 'public'::regnamespace
      AND (c.relowner = 'aidash_owner'::regrole OR pg_has_role(c.relowner, 'aidash_owner'::regrole, 'MEMBER'))
      AND c.relkind IN ('r','p','S') AND a.grantee = 'aidash_server'::regrole
      AND c.relname NOT IN ('tenants', 'node_names', 'cell_directory_cells', 'cell_node_copies', 'cell_home_revisions', 'deployment_administrator_tokens')
      AND a.privilege_type IN ('SELECT', 'INSERT', 'UPDATE', 'DELETE', 'USAGE')
      AND (c.relname <> 'reinhardt_migrations' OR a.privilege_type = 'SELECT')
    GROUP BY c.oid, c.relkind
  LOOP
    EXECUTE format('GRANT %s ON %s %s TO aidash_dml', g.privileges,
                   CASE WHEN g.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, g.relation);
  END LOOP;
  -- Historical replay can stop before the gateway schema was introduced.
  IF to_regprocedure('public.aidash_lock_credential(uuid,text,boolean)') IS NULL THEN
    RETURN;
  END IF;
  FOR g IN SELECT * FROM (VALUES
    ('aidash_egress', 'SELECT', ARRAY['reinhardt_migrations','workload_egress_credentials','tenant_secrets','scratch_spaces','scratch_space_heartbeats','scratch_space_settings','scratch_space_members','tenant_deletions','node_deletions','egress_run_revocations','subnodes','authorization_remote_admissions','core_operations','registry','authorization_catalog','marketplace_plugin_recalls','agent_plugin_copies','authorization_execution','authorization_bundles','budgets','budget_lineage','threads']),
    ('aidash_egress', 'SELECT (id, tenant, duty_id, parent_id, thread_id, node_handoff_card_id)', ARRAY['tasks']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE', ARRAY['run_interventions']),
    ('aidash_egress', 'INSERT', ARRAY['card_intervention_requests']),
    ('aidash_egress', 'SELECT, UPDATE (pinned_version, scopes, access_expires_at, state, updated_at, revision)', ARRAY['oauth_connections']),
    ('aidash_egress', 'SELECT, INSERT', ARRAY['egress_scope_refusals','egress_scope_events','events']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE', ARRAY['egress_requests','egress_scope_state','egress_scope_daily']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE, DELETE', ARRAY['egress_scope_connections']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE (sent_bytes, received_bytes, cost_nanocredits)', ARRAY['egress_usage_daily']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE (spent_nanocredits, unpriced_calls)', ARRAY['budget_spend']),
    ('aidash_egress', 'SELECT, UPDATE (pending, control, causes, revision, control_revision, control_source, updated_at)', ARRAY['task_executions']),
    ('aidash_egress', 'SELECT, UPDATE (state)', ARRAY['dependency_outages']),
    ('aidash_preview', 'SELECT', ARRAY['reinhardt_migrations','core_previews','human_requests','authorization_execution','node_registrations','authorization_peer_mappings','authorization_remote_admissions','deployment_key_rollovers','dashboard_mappings']),
    ('aidash_preview', 'SELECT (name, tenant)', ARRAY['node_names']),
    ('aidash_preview', 'SELECT (run_id, area_id)', ARRAY['core_run_scopes']),
    ('aidash_preview', 'SELECT (run_id, tenant, initialized, scope_subject)', ARRAY['core_runs']),
    ('aidash_preview', 'SELECT', ARRAY['core_execution_scopes','semantic_run_reads']),
    ('aidash_preview', 'SELECT (run_id, thread_id, resource_kind, resource_id)', ARRAY['authorization_run_reads','authorization_run_outputs']),
    ('aidash_preview', 'SELECT (grant_id, thread_id, resource_kind, resource_id)', ARRAY['authorization_remote_outputs']),
    ('aidash_preview', 'SELECT (id, tenant, subject, parent_id, revoked_at, expires_at, end_reason, mapping_id)', ARRAY['authorization_credentials']),
    ('aidash_preview', 'SELECT', ARRAY['authorization_bundles','registry','authorization_threads','nodes','threads','node_deletions','tenant_deletions','authorization_catalog','tasks','duties','duty_triggers','messages','conversations','generation_requests','channel_attachments','authorization_run_registry_reads','authorization_run_remote_reads','authorization_remote_execution','authorization_remote_grants','drive_versions','drive_entries','drives','drive_run_reads','memory_participants','memory_banks','memory_run_bindings','memory_journal_proofs','run_context_events','invocations','app_placements']),
    ('aidash_preview', 'SELECT, UPDATE (pod_status)', ARRAY['app_serving_versions']),
    ('aidash_preview', 'SELECT (tenant, node, sequence, created_at)', ARRAY['events']),
    ('aidash_preview', 'SELECT (tenant, revision)', ARRAY['authorization_revisions']),
    ('aidash_preview', 'SELECT (id, tenant, node, name)', ARRAY['collections']),
    ('aidash_preview', 'SELECT (id, tenant, node, collection_id, record_id, version, change_kind, changed_at, xmin)', ARRAY['collection_record_versions']),
    ('aidash_preview', 'SELECT (id, tenant, subject, resource, scopes, refresh_expires_at, access_expires_at, state)', ARRAY['oauth_connections']),
    ('aidash_preview', 'SELECT', ARRAY['app_trials']),
    ('aidash_preview', 'SELECT, UPDATE (used_at)', ARRAY['core_preview_tickets']),
    ('aidash_preview', 'SELECT, INSERT, UPDATE (served_bytes, last_seen_at)', ARRAY['core_preview_sessions']),
    ('aidash_preview', 'SELECT, UPDATE', ARRAY['core_live_previews']),
    ('aidash_preview', 'SELECT, UPDATE (disabled_at)', ARRAY['dashboard_identities']),
    ('aidash_preview', 'SELECT, UPDATE (revoked_at)', ARRAY['dashboard_sessions']),
    ('aidash_preview', 'SELECT, UPDATE (causes)', ARRAY['task_executions']),
    -- What the read check of a Run asks for every Run (#2748). static_checks.py
    -- `gateway-grants` compares these relations with the queries of the check.
    ('aidash_preview', 'SELECT', ARRAY['tenant_execution_settings','authorization_run_inputs','authorization_publications','authorization_remote_grant_reads','authorization_task_origins','app_run_reads','memory_document_reads']),
    ('aidash_preview', 'SELECT (tenant, run_id, message_id, idempotency_key)', ARRAY['run_inputs']),
    ('aidash_preview', 'SELECT (id, tenant, node, thread_id, creator_run_id, state)', ARRAY['subnodes']),
    ('aidash_preview', 'SELECT', ARRAY['semantic_entries','semantic_points']),
    ('aidash_preview', 'SELECT (tenant, coalesced, run_id, remote_grant_id, subject, action, resource_kind, resource_id, revision)', ARRAY['authorization_decisions']),
    ('aidash_preview', 'INSERT', ARRAY['authorization_decisions'])
  ) AS acl(role_name, privileges, relations)
  CROSS JOIN LATERAL unnest(relations) AS t(rel)
  WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    -- A migration test may stop the history before a granted column exists
    -- (`causes` arrives in execution 0310). Skip that grant loudly; a
    -- migration that reaches head grants it.
    IF EXISTS (
      SELECT 1
      FROM regexp_matches(g.privileges, '\(([^)]*)\)', 'g') AS list(cols)
      CROSS JOIN LATERAL unnest(string_to_array(list.cols[1], ',')) AS col(name)
      WHERE NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = format('public.%I', g.rel)::regclass
          AND attname = btrim(col.name) AND NOT attisdropped
      )
    ) THEN
      RAISE WARNING 'gateway grant to % on % skipped: a column in (%) does not exist', g.role_name, g.rel, g.privileges;
      CONTINUE;
    END IF;
    IF g.privileges LIKE '%UPDATE (%' THEN
      EXECUTE format('REVOKE UPDATE ON TABLE public.%I FROM %I', g.rel, g.role_name);
    END IF;
    EXECUTE format('GRANT %s ON TABLE public.%I TO %I', g.privileges, g.rel, g.role_name);
  END LOOP;
  -- Least-privilege access for aidash-runner restricted strictly to schema runner
  -- (ADR 0278): zero grants on public or tenant tables.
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
