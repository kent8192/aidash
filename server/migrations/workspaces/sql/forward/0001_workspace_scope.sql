-- The server checks its database before it starts this history (ADR 0284). This
-- is the same refusal for a migration engine that is run without the server.
DO $empty$
DECLARE
    found text;
BEGIN
    SELECT 'already holds tables: ' || string_agg(existing.name, ', ') INTO found
    FROM (
        SELECT CASE n.nspname WHEN 'public' THEN '' ELSE n.nspname::text || '.' END || c.relname::text AS name
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
          AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\_%'
          AND (n.nspname, c.relname) <> ('public', 'reinhardt_migrations')
          AND NOT EXISTS (
              SELECT FROM pg_catalog.pg_depend d
              WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e'
          )
        ORDER BY n.nspname, c.relname
        LIMIT 5
    ) AS existing;
    -- Every other migration of this history comes after this one.
    IF found IS NULL AND to_regclass('public.reinhardt_migrations') IS NOT NULL THEN
        SELECT 'has applied another migration history: ' || string_agg(ledger.name, ', ') INTO found
        FROM (SELECT app || '/' || name AS name FROM public.reinhardt_migrations ORDER BY id LIMIT 5) AS ledger;
    END IF;
    IF found IS NOT NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = '55000',
            MESSAGE = 'this database ' || found,
            HINT = 'Give the new installation its own empty database. No existing table was changed.';
    END IF;
END
$empty$;

-- `server::database::scope::enter` writes the three settings for one transaction. A
-- setting that was only ever set locally reads back as '' in the next transaction
-- of the connection, so an empty value is a missing scope too. Raising here
-- keeps a missing scope from looking like an empty Tenant or Workspace.
CREATE FUNCTION public.aidash_system_scope() RETURNS boolean
LANGUAGE plpgsql STABLE PARALLEL SAFE
SET search_path = pg_catalog
AS $scope$
BEGIN
    CASE current_setting('aidash.scope_mode', true)
        WHEN 'system' THEN RETURN true;
        WHEN 'tenant', 'workspace' THEN RETURN false;
        ELSE RAISE EXCEPTION USING
            ERRCODE = 'WS001',
            MESSAGE = 'this transaction has no Tenant or Workspace scope';
    END CASE;
END
$scope$;

-- A Workspace scope names the Tenant around it as well.
CREATE FUNCTION public.aidash_scope_tenant() RETURNS uuid
LANGUAGE plpgsql STABLE PARALLEL SAFE
SET search_path = pg_catalog
AS $scope$
DECLARE
    tenant text := current_setting('aidash.tenant_id', true);
BEGIN
    IF public.aidash_system_scope() THEN
        RETURN NULL;
    END IF;
    IF tenant ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' THEN
        RETURN tenant::uuid;
    END IF;
    RAISE EXCEPTION USING
        ERRCODE = 'WS001',
        MESSAGE = 'this transaction has no Tenant scope';
END
$scope$;

-- A Tenant scope reaches nothing that a Workspace owns, whatever the third setting
-- holds.
CREATE FUNCTION public.aidash_scope_workspace() RETURNS uuid
LANGUAGE plpgsql STABLE PARALLEL SAFE
SET search_path = pg_catalog
AS $scope$
DECLARE
    workspace text := current_setting('aidash.workspace_id', true);
BEGIN
    IF public.aidash_system_scope() THEN
        RETURN NULL;
    END IF;
    IF current_setting('aidash.scope_mode', true) = 'workspace'
       AND workspace ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' THEN
        RETURN workspace::uuid;
    END IF;
    RAISE EXCEPTION USING
        ERRCODE = 'WS001',
        MESSAGE = 'this transaction has no Workspace scope';
END
$scope$;

-- Guard triggers put the rule in their WHEN clause and say it in their argument.
-- They report as a violated check, named after the trigger.
CREATE FUNCTION public.aidash_refuse_change() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $refuse$
BEGIN
    RAISE EXCEPTION USING
        ERRCODE = 'check_violation',
        MESSAGE = TG_ARGV[0],
        SCHEMA = TG_TABLE_SCHEMA,
        TABLE = TG_TABLE_NAME,
        CONSTRAINT = TG_NAME;
END
$refuse$;
