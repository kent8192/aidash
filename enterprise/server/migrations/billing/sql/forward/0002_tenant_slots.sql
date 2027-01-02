-- The Slots of a plan are shared by every Workspace of the Tenant, but a Workspace may
-- not read the Runs of its siblings. This returns one count and nothing else, for the
-- Tenant of the caller's scope and without the Workspace that asks, which knows its own.
-- It locks the Tenant first, so two Workspaces can't both take the last Slot.
CREATE FUNCTION public.aidash_tenant_sibling_slots(p_now timestamptz)
RETURNS bigint
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $slots$
DECLARE
    caller text := coalesce(current_setting('aidash.scope_mode', true), '');
    tenant uuid := public.aidash_scope_tenant();
    own uuid := public.aidash_scope_workspace();
    taken bigint;
BEGIN
    IF tenant IS NULL OR own IS NULL THEN
        RAISE EXCEPTION USING
            ERRCODE = 'WS001',
            MESSAGE = 'the Slots of a Tenant are counted in the scope of a Workspace';
    END IF;
    PERFORM FROM public.tenants t WHERE t.id = tenant FOR UPDATE;
    PERFORM set_config('aidash.scope_mode', 'system', true);
    SELECT count(*) INTO taken
    FROM public.task_runs r
    JOIN public.workspaces w ON w.id = r.workspace_id
    WHERE w.tenant_id = tenant AND w.id <> own
      AND r.phase = 'running' AND r.lease_expires_at > p_now;
    PERFORM set_config('aidash.scope_mode', caller, true);
    RETURN taken;
END
$slots$;
REVOKE ALL ON FUNCTION public.aidash_tenant_sibling_slots(timestamptz) FROM PUBLIC;
-- `gateway-grants.sql` belongs to the shared build, which has no such function.
DO $grants$
DECLARE
    login text;
BEGIN
    FOR login IN SELECT rolname FROM pg_roles WHERE rolname IN ('aidash_server', 'aidash_worker')
    LOOP
        EXECUTE format('GRANT EXECUTE ON FUNCTION public.aidash_tenant_sibling_slots(timestamptz) TO %I', login);
    END LOOP;
END
$grants$;
