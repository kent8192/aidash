-- Same tenant, kinds and grantees as aidash_lock_definition. A gateway has
-- SELECT on these columns but cannot use FOR SHARE itself. Return exactly
-- the versions locked, even if a concurrent writer has just replaced one.
CREATE FUNCTION public.aidash_lock_definitions(p_keys jsonb)
RETURNS TABLE(id text, version text, metadata jsonb)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    RETURN QUERY
    SELECT r.id, r.version, r.metadata
      FROM public.registry AS r
     WHERE r.tenant = owner_tenant
       AND r.kind IN ('agent', 'external_agent', 'model', 'tool', 'skill', 'embedding', 'bundle', 'source', 'external_service', 'playbook')
       AND (r.id, r.version) IN (
           SELECT k->>0, k->>1 FROM jsonb_array_elements(p_keys) AS keys(k)
       )
     -- Match the byte ordering of the existing Registry LockKey::Text.
     ORDER BY (r.id || '@' || r.version) COLLATE "C"
     FOR SHARE OF r;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_definitions(jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_definitions(jsonb) TO aidash_dml, aidash_preview, aidash_egress;
