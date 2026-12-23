CREATE FUNCTION public.aidash_lock_remote_admission(p_run uuid, p_source text, p_task uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_remote_admissions AS a
     WHERE a.tenant = owner_tenant AND a.id = p_run AND a.source_node = p_source AND a.task_id = p_task
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_remote_admission(uuid, text, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_remote_admission(uuid, text, uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_retired_foreign_definition(
    p_home text, p_task uuid, p_grant uuid, p_run uuid, p_agent text, p_version text,
    p_intent jsonb, p_credential uuid, p_statuses text[]
) RETURNS SETOF jsonb
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    -- Registration adds Node-owned normalization. Read the exact immutable
    -- Registry row that was admitted, with the existing retirement fence held.
    RETURN QUERY SELECT r.metadata
      FROM public.generation_requests AS g
      JOIN public.authorization_catalog AS c
        ON c.tenant = g.tenant AND c.node = g.node
       AND c.entry_id = g.agent_id AND c.entry_version = g.agent_version
      JOIN public.registry AS r
        ON r.tenant = g.tenant AND r.id = g.agent_id AND r.version = g.agent_version
     WHERE g.tenant = owner_tenant AND g.home_node = p_home AND g.task_id = p_task
       AND g.grant_id = p_grant AND g.admission_id = p_run
       AND g.agent_id = p_agent AND g.agent_version = p_version
       AND g.foreign_intent = p_intent AND g.credential_id = p_credential
       AND g.prepared AND g.status = ANY(p_statuses) AND g.quota_released
       AND NOT c.enabled AND g.retired_catalog_revision = c.revision
     FOR SHARE OF g, c, r;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_retired_foreign_definition(text, uuid, uuid, uuid, text, text, jsonb, uuid, text[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_retired_foreign_definition(text, uuid, uuid, uuid, text, text, jsonb, uuid, text[]) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_catalog_approval(p_node text, p_entry text, p_version text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_catalog AS c
     WHERE c.tenant = owner_tenant AND c.node = p_node
       AND c.entry_id = p_entry AND c.entry_version = p_version AND c.enabled
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_catalog_approval(text, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_catalog_approval(text, text, text) TO aidash_dml, aidash_preview;
