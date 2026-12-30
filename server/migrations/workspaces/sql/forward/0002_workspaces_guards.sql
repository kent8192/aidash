-- A Personal Tenant can never be opened to someone else (ADR 0285).
CREATE TRIGGER tenants_stay_what_they_are BEFORE UPDATE ON public.tenants
    FOR EACH ROW WHEN (
        NEW.kind <> OLD.kind
        OR (OLD.kind = 'personal' AND NEW.owner_identity_id <> OLD.owner_identity_id)
    )
    EXECUTE FUNCTION public.aidash_refuse_change(
        'a Tenant keeps its kind, and a Personal Tenant its person');

CREATE FUNCTION public.aidash_admit_tenant_member() RETURNS trigger
LANGUAGE plpgsql
SET search_path = pg_catalog
AS $admit$
BEGIN
    IF EXISTS (
        SELECT FROM public.tenants t
        WHERE t.id = NEW.tenant_id AND t.kind = 'personal'
          AND (t.owner_identity_id <> NEW.identity_id OR NEW.role <> 'owner')
    ) THEN
        RAISE EXCEPTION USING
            ERRCODE = 'check_violation',
            MESSAGE = 'a Personal Tenant has one member, its Owner',
            SCHEMA = TG_TABLE_SCHEMA,
            TABLE = TG_TABLE_NAME,
            CONSTRAINT = TG_NAME;
    END IF;
    RETURN NEW;
END
$admit$;

CREATE TRIGGER tenant_members_personal_is_one_person BEFORE INSERT OR UPDATE ON public.tenant_members
    FOR EACH ROW EXECUTE FUNCTION public.aidash_admit_tenant_member();

-- The row policy looks at `workspace_id` alone. This is what ties a new Workspace to
-- the Tenant of the transaction that creates it.
CREATE TRIGGER workspaces_start_in_their_tenant BEFORE INSERT ON public.workspaces
    FOR EACH ROW WHEN (
        NOT public.aidash_system_scope() AND NEW.tenant_id IS DISTINCT FROM public.aidash_scope_tenant()
    )
    EXECUTE FUNCTION public.aidash_refuse_change('a Workspace is created in the Tenant of its scope');

CREATE TRIGGER workspaces_keep_their_tenant BEFORE UPDATE ON public.workspaces
    FOR EACH ROW WHEN (NEW.tenant_id <> OLD.tenant_id)
    EXECUTE FUNCTION public.aidash_refuse_change('a Workspace keeps its Tenant');

-- PostgreSQL asks whoever locks a row for the right to update it, and a Worker locks
-- the row of its Workspace. What that row says, such as who may read the Workspace and
-- what it may spend, is for a login that may also create one (ADR 0285).
CREATE TRIGGER workspaces_are_changed_by_the_server BEFORE UPDATE ON public.workspaces
    FOR EACH ROW WHEN (
        NEW.* IS DISTINCT FROM OLD.* AND NOT has_table_privilege('public.workspaces', 'INSERT')
    )
    EXECUTE FUNCTION public.aidash_refuse_change('only the server changes a Workspace');
