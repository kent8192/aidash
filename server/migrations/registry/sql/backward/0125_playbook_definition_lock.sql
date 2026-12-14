-- Restore the execution 0285 definition lock predicate while preserving owner and ACLs.
CREATE OR REPLACE FUNCTION public.aidash_lock_definition(p_id text, p_version text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.registry AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.version = p_version
       AND r.kind IN ('agent', 'external_agent', 'model', 'tool', 'skill', 'embedding', 'bundle', 'source', 'external_service', 'topology')
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
