-- Registry 0119 retired the topology kind in favor of playbook (#1497, #1663).
-- CREATE OR REPLACE FUNCTION preserves the existing owner and execution ACLs.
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
       AND r.kind IN ('agent', 'external_agent', 'model', 'tool', 'skill', 'embedding', 'bundle', 'source', 'external_service', 'playbook')
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
