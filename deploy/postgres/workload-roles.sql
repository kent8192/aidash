-- PostgreSQL role provisioning uses DDL outside Reinhardt's schema operations.
DO $roles$
DECLARE r text;
BEGIN
  FOREACH r IN ARRAY ARRAY['aidash_owner', 'aidash_server', 'aidash_worker', 'aidash_egress', 'aidash_preview', 'aidash_dml'] LOOP
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = r) THEN
      EXECUTE format('CREATE ROLE %I', r);
    END IF;
    EXECUTE format('ALTER ROLE %I %s NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS INHERIT PASSWORD NULL',
                   r, CASE WHEN r = 'aidash_dml' THEN 'NOLOGIN' ELSE 'LOGIN' END);
  END LOOP;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner REVOKE SELECT, INSERT, UPDATE, DELETE ON TABLES FROM aidash_server;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner REVOKE USAGE, SELECT ON SEQUENCES FROM aidash_server;
  GRANT aidash_dml TO aidash_worker, aidash_server;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_dml;
  ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml;
  -- Retained installations carry their original server ACLs. Copy only those DML
  -- privileges onto the shared role, including the ledger's SELECT-only ACL.
  FOR r IN
    SELECT format('GRANT %s ON %s %s TO aidash_dml', a.privilege_type,
                  CASE WHEN c.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, c.oid::regclass)
    FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a
    WHERE c.relnamespace = 'public'::regnamespace AND a.grantee = 'aidash_server'::regrole
      AND c.relname NOT IN ('tenants', 'node_names', 'cell_directory_cells', 'cell_node_copies', 'cell_home_revisions', 'deployment_administrator_tokens')
      AND a.privilege_type IN ('SELECT', 'INSERT', 'UPDATE', 'DELETE', 'USAGE')
  LOOP EXECUTE r; END LOOP;
  EXECUTE format('ALTER DATABASE %I OWNER TO aidash_owner', current_database());
END
$roles$;
