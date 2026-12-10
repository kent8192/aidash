-- PostgreSQL GRANT and conditional privileges on offering-specific relations
-- cannot be represented by Reinhardt migrations. Run as the owner after migration.
DO $grants$
DECLARE g record;
BEGIN
  FOR g IN SELECT * FROM (VALUES
    ('aidash_egress', 'SELECT', ARRAY['reinhardt_migrations','workload_egress_credentials','scratch_spaces','scratch_space_settings','scratch_space_members','tenant_deletions','node_deletions','egress_run_revocations','subnodes','authorization_remote_admissions','core_operations','registry','authorization_catalog','marketplace_plugin_recalls','agent_plugin_copies','authorization_execution','authorization_bundles','budgets','budget_lineage','threads']),
    ('aidash_egress', 'SELECT, INSERT', ARRAY['egress_requests','egress_scope_refusals','egress_scope_events','events']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE', ARRAY['egress_scope_state','egress_scope_daily','egress_usage_daily','budget_spend']),
    ('aidash_egress', 'SELECT, INSERT, UPDATE, DELETE', ARRAY['egress_scope_connections']),
    ('aidash_egress', 'SELECT, UPDATE', ARRAY['task_executions','dependency_outages']),
    ('aidash_preview', 'SELECT', ARRAY['reinhardt_migrations','core_previews','human_requests','authorization_execution','node_registrations','authorization_peer_mappings','authorization_remote_admissions','deployment_key_rollovers','dashboard_mappings']),
    ('aidash_preview', 'SELECT, UPDATE (used_at)', ARRAY['core_preview_tickets']),
    ('aidash_preview', 'SELECT, INSERT, UPDATE', ARRAY['core_preview_sessions']),
    ('aidash_preview', 'SELECT, UPDATE', ARRAY['core_live_previews','dashboard_identities','dashboard_sessions','task_executions']),
    ('aidash_preview', 'INSERT', ARRAY['authorization_decisions'])
  ) AS acl(role_name, privileges, relations)
  CROSS JOIN LATERAL unnest(relations) AS t(rel)
  WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    EXECUTE format('GRANT %s ON TABLE public.%I TO %I', g.privileges, g.rel, g.role_name);
  END LOOP;
END
$grants$;
