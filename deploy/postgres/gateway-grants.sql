-- PostgreSQL GRANT and conditional privileges on runtime relations cannot be
-- represented by Reinhardt migrations. Run as the owner after migration.
DO $grants$
DECLARE
  g record;
  -- Tables that the shared DML roles do not reach: the global ones, which no row policy
  -- protects, those that decide who may read what (ADR 0285), and the Configurator's
  -- sessions and models, which no Agent of a Workspace may read (ADR 0292). A runtime role other
  -- than the server has only what is granted explicitly below.
  private CONSTANT text[] := ARRAY[
    'identities', 'oidc_exchanges', 'credential_store_keys',
    'mcp_client_sessions', 'mcp_protocol_sessions',
    'tenants', 'tenant_members', 'tenant_invitations', 'workspaces', 'workspace_members',
    'configurator_sessions', 'configurator_messages', 'configurator_models',
    'deployment_dependency_policy', 'image_withdrawals', 'public_image_inspections',
    'tenant_dependency_policies', 'tenant_dependency_exceptions', 'tenant_images',
    'workspace_image_approvals', 'dependency_evidence', 'tenant_image_inspections',
    'tenant_image_decisions', 'tenant_inspection_usage', 'tenant_audit_events'
  ];
BEGIN
  FOR g IN SELECT rel FROM unnest(private) AS t(rel)
    WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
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
  -- Worker reads dependency policy, image catalog/approvals/evidence and withdrawals,
  -- never writes them and never reads tenant_audit_events or tenant_inspection_usage.
  FOR g IN SELECT rel FROM unnest(ARRAY[
    'deployment_dependency_policy', 'image_withdrawals', 'public_image_inspections',
    'tenant_dependency_policies', 'tenant_dependency_exceptions', 'tenant_images',
    'workspace_image_approvals', 'dependency_evidence', 'tenant_image_inspections',
    'tenant_image_decisions'
  ]) AS t(rel)
    WHERE to_regclass(format('public.%I', rel)) IS NOT NULL
  LOOP
    EXECUTE format('GRANT SELECT ON TABLE public.%I TO aidash_worker', g.rel);
  END LOOP;

  -- A Worker locks the Tenant's row before it changes a Workspace. That takes the right
  -- to update one column, so a Worker can't change anything else of the Tenant.
  IF to_regclass('public.tenants') IS NOT NULL THEN
    GRANT SELECT ON TABLE public.tenants, public.tenant_members, public.workspace_members
      TO aidash_worker, aidash_preview;
    GRANT UPDATE (updated_at) ON TABLE public.tenants TO aidash_worker;
  END IF;

  IF to_regclass('public.workspaces') IS NOT NULL THEN
    -- Only the server changes a Workspace. A Worker locks the row, which takes the
    -- right to update one column. The list names the fields of the server's
    -- `Workspace` model, which `scripts/static_checks.py gateway-grants` compares; a
    -- name without a column is skipped.
    FOR g IN
      SELECT attname, writable FROM pg_attribute
      JOIN (VALUES
        ('id', false), ('workspace_id', false), ('tenant_id', false),
        ('slug', false), ('label', false), ('access_mode', false),
        ('created_by', false), ('dreaming_enabled', false), ('network', false),
        ('discovery_policy', false),
        ('created_at', false), ('updated_at', true)
      ) AS workspace_columns(col, writable) ON attname = col
      WHERE attrelid = 'public.workspaces'::regclass AND NOT attisdropped
    LOOP
      EXECUTE format('GRANT SELECT (%I) ON TABLE public.workspaces TO aidash_worker, aidash_preview, aidash_egress', g.attname);
      IF g.writable THEN
        EXECUTE format('GRANT UPDATE (%I) ON TABLE public.workspaces TO aidash_worker', g.attname);
      END IF;
    END LOOP;
    -- The same static check asks for this grant on the whole table, and refuses one to
    -- update more than the column above.
    GRANT SELECT ON TABLE public.workspaces TO aidash_worker, aidash_preview, aidash_egress;
  END IF;

  -- The questions that come before a scope (`workspaces/0003`, `execution/0004`). Each
  -- function reads across Tenants with the owner's rights, so nobody calls one unless
  -- it is granted here. Every login that opens a Workspace scope asks for its Tenant.
  FOR g IN SELECT * FROM (VALUES
    ('aidash_workspace_tenant(uuid)', 'aidash_server, aidash_worker, aidash_preview, aidash_egress'),
    ('aidash_identity_tenants(uuid)', 'aidash_server'),
    ('aidash_tenant_workspaces(uuid)', 'aidash_server'),
    ('aidash_invitation_tenant(bytea)', 'aidash_server'),
    ('aidash_tenant_month_spend(timestamptz, timestamptz)', 'aidash_server'),
    ('aidash_idle_package_tenants(timestamptz, integer)', 'aidash_server, aidash_worker')
  ) AS lookup(signature, roles) WHERE to_regprocedure('public.' || signature) IS NOT NULL
  LOOP
    EXECUTE format('GRANT EXECUTE ON FUNCTION public.%s TO %s', g.signature, g.roles);
  END LOOP;

  -- Share the other application relations with aidash_dml (inherited by
  -- aidash_worker and aidash_server). Their row policies bind both logins.
  FOR g IN
    SELECT c.oid::regclass AS relation, c.relkind,
           string_agg(a.privilege_type, ', ' ORDER BY a.privilege_type) AS privileges
    FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE c.relnamespace = 'public'::regnamespace
      AND (c.relowner = 'aidash_owner'::regrole OR pg_has_role(c.relowner, 'aidash_owner'::regrole, 'MEMBER'))
      AND c.relkind IN ('r','p','S') AND a.grantee = 'aidash_server'::regrole
      AND c.relname <> ALL (private)
      AND a.privilege_type IN ('SELECT', 'INSERT', 'UPDATE', 'DELETE', 'USAGE')
      AND (c.relname <> 'reinhardt_migrations' OR a.privilege_type = 'SELECT')
    GROUP BY c.oid, c.relkind
  LOOP
    EXECUTE format('GRANT %s ON %s %s TO aidash_dml', g.privileges,
                   CASE WHEN g.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, g.relation);
  END LOOP;

  -- Least-privilege grants for aidash_egress and aidash_preview (ADR 0284, ADR 0286,
  -- ADR 0289).
  FOR g IN SELECT * FROM (VALUES
    ('aidash_egress', 'SELECT', ARRAY[
      'reinhardt_migrations', 'tenants', 'tenant_models', 'tenant_skills', 'tenant_agents',
      'egress_grants', 'tenant_connections',
      'credential_store_resources', 'credential_store_versions', 'plan_connections',
      'tasks', 'task_runs', 'external_operations', 'tool_consents', 'tenant_plugins',
      'deployment_dependency_policy', 'image_withdrawals',
      'tenant_dependency_policies', 'tenant_dependency_exceptions',
      'tenant_images', 'workspace_image_approvals'
    ]),
    ('aidash_egress', 'SELECT, UPDATE', ARRAY['tenant_connections', 'egress_grants']),
    ('aidash_preview', 'SELECT', ARRAY[
      'reinhardt_migrations', 'workspace_files',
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
