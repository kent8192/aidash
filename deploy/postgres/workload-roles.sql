-- PostgreSQL role provisioning uses DDL outside Reinhardt's schema operations.
DO $roles$
DECLARE r text;
BEGIN
  FOREACH r IN ARRAY ARRAY['aidash_owner', 'aidash_server', 'aidash_worker', 'aidash_egress', 'aidash_preview', 'aidash_runner', 'aidash_memory_recovery', 'aidash_dml'] LOOP
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = r) THEN
      EXECUTE format('CREATE ROLE %I', r);
    END IF;
    EXECUTE format('ALTER ROLE %I %s NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS INHERIT PASSWORD NULL',
                   r, CASE WHEN r = 'aidash_dml' THEN 'NOLOGIN' ELSE 'LOGIN' END);
  END LOOP;
  -- Each migration commits separately. Worker access begins only after the
  -- post-migration inventory has excluded Directory and credential tables.
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner REVOKE SELECT, INSERT, UPDATE, DELETE ON TABLES FROM aidash_dml;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner REVOKE USAGE, SELECT ON SEQUENCES FROM aidash_server;
  GRANT aidash_dml TO aidash_worker, aidash_server;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml;
  -- Remove retained table-wide privileges before any new placement column
  -- can be added. A later migration failure must leave the boundary closed.
  FOR r IN
    SELECT format('REVOKE ALL ON TABLE %s FROM %s', c.oid::regclass,
                  CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE a.grantee::regrole::text END)
    FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE c.relnamespace = 'public'::regnamespace
      AND a.grantee IN (0, 'aidash_dml'::regrole, 'aidash_worker'::regrole, 'aidash_preview'::regrole, 'aidash_egress'::regrole, 'aidash_runner'::regrole, 'aidash_memory_recovery'::regrole)
      AND c.relname IN ('tenants', 'node_names', 'cell_directory_cells', 'cell_node_copies', 'cell_home_revisions', 'deployment_administrator_tokens')
    GROUP BY c.oid, a.grantee
  LOOP EXECUTE r; END LOOP;
  EXECUTE format('ALTER DATABASE %I OWNER TO aidash_owner', current_database());
END
$roles$;
