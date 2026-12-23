-- Each function runs a fixed statement with the original row-lock strength.

CREATE FUNCTION public.aidash_lock_credential(p_id uuid, p_subject text, p_parent boolean) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_credentials AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.subject = p_subject
       AND (NOT p_parent OR r.parent_id IS NULL)
       AND r.revoked_at IS NULL AND r.expires_at > clock_timestamp()
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_credential(uuid, text, boolean) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_credential(uuid, text, boolean) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_registration(p_node text, p_source text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.node_registrations AS r
     WHERE r.tenant = owner_tenant AND r.node = p_node AND r.source_node = p_source
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_registration(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_registration(text, text) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_policy() RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_bundles AS r
     WHERE r.tenant = owner_tenant
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_policy() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_policy() TO aidash_dml, aidash_preview, aidash_egress;

CREATE FUNCTION public.aidash_lock_mapping(p_id uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.dashboard_mappings AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_mapping(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_mapping(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_credential_mapping(p_credential uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.dashboard_mappings AS r
     WHERE r.tenant = owner_tenant AND r.credential_id = p_credential
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_credential_mapping(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_credential_mapping(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_peer_mapping(p_node text, p_source text, p_subject text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_peer_mappings AS r
     WHERE r.tenant = owner_tenant AND r.node = p_node AND r.source_node = p_source
       AND r.source_subject = p_subject AND r.enabled
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_peer_mapping(text, text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_peer_mapping(text, text, text) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_definition(p_id text, p_version text) RETURNS boolean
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
REVOKE ALL ON FUNCTION public.aidash_lock_definition(text, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_definition(text, text) TO aidash_dml, aidash_preview, aidash_egress;

CREATE FUNCTION public.aidash_lock_bank_settings(p_bank uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_bank_settings AS r
     WHERE r.tenant = owner_tenant AND r.bank_id = p_bank
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_bank_settings(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_bank_settings(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_unit(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_units AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_unit(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_unit(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_bank(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_banks AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_bank(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_bank(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_participant(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_participants AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_participant(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_participant(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_run_binding(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_run_bindings AS r
     WHERE r.tenant = owner_tenant AND r.run_id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_run_binding(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_run_binding(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_publication(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_publications AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_publication(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_publication(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_journal_proof(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_journal_proofs AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_journal_proof(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_journal_proof(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_remote_grant(p_key uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_remote_grants AS r
     WHERE r.tenant = owner_tenant AND r.id = p_key
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_remote_grant(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_remote_grant(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_message(p_id uuid, p_thread uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.messages AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.thread_id = p_thread
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_message(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_message(uuid, uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_human_response(p_id uuid, p_thread uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.human_requests AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.thread_id = p_thread
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_human_response(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_human_response(uuid, uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_oauth_connection(p_id uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.oauth_connections AS r
     WHERE r.tenant = owner_tenant AND r.id = p_id AND r.state = 'active'
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_oauth_connection(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_oauth_connection(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_external_invocation(p_key text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.invocations AS r
     WHERE r.tenant = owner_tenant AND r.idempotency_key = p_key AND r.status = 'COMPLETED' AND r.connection_id IS NOT NULL
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_external_invocation(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_external_invocation(text) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_tenant() RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.tenants AS r
     WHERE r.name = owner_tenant
     FOR KEY SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_tenant() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_tenant() TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_sharing() RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.memory_tenant_scope AS r
     WHERE r.tenant = owner_tenant
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_sharing() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_sharing() TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_source_thread(p_thread uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.threads AS r
     WHERE r.tenant = owner_tenant AND r.id = p_thread AND r.deleted_at IS NULL
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_source_thread(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_source_thread(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_drive_version(p_drive uuid, p_version bigint) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.drive_versions AS r
     WHERE r.tenant = owner_tenant AND r.drive_id = p_drive AND r.version = p_version
     FOR KEY SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_drive_version(uuid, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_drive_version(uuid, bigint) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_drive_entry(p_drive uuid, p_version bigint, p_id uuid, p_digest text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.drive_entries AS r
     WHERE r.tenant = owner_tenant AND r.drive_id = p_drive AND r.added_in_version <= p_version AND (r.removed_in_version IS NULL OR r.removed_in_version > p_version) AND r.id = p_id AND r.digest = p_digest
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_drive_entry(uuid, bigint, uuid, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_drive_entry(uuid, bigint, uuid, text) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_thread_owner(p_thread uuid, p_subject text) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_threads AS r
     WHERE r.tenant = owner_tenant AND r.thread_id = p_thread AND EXISTS (
         SELECT FROM public.threads t JOIN public.nodes n ON n.tenant = t.tenant AND n.name = t.node
          WHERE t.id = r.thread_id AND t.tenant = owner_tenant AND t.deleted_at IS NULL
            AND (NOT t.conducted AND t.card_thread_id IS NULL OR t.created_by = p_subject OR t.node_readable)
            AND NOT EXISTS (SELECT FROM public.node_deletions d WHERE d.tenant = n.tenant AND d.node = n.name AND d.restored_at IS NULL))
     FOR SHARE;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_thread_owner(uuid, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_thread_owner(uuid, text) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_requester(p_thread uuid) RETURNS boolean
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    PERFORM 1 FROM public.authorization_threads a JOIN public.threads t ON t.id = a.thread_id
     WHERE t.id = p_thread AND a.tenant = owner_tenant AND t.tenant = owner_tenant AND t.deleted_at IS NULL
     FOR SHARE OF a, t;
    RETURN FOUND;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_requester(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_requester(uuid) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_journal_range(p_run uuid, p_from bigint, p_through bigint) RETURNS TABLE(seq bigint, event jsonb, digest text)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    IF p_through::numeric - p_from::numeric NOT BETWEEN 0 AND 9999 THEN
        RAISE EXCEPTION 'Journal range exceeds evidence limit';
    END IF;
    RETURN QUERY SELECT r.seq, r.event, r.digest
      FROM public.run_context_events AS r
     WHERE r.tenant = owner_tenant AND r.run_id = p_run AND r.seq BETWEEN p_from AND p_through
     ORDER BY r.seq FOR SHARE;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_journal_range(uuid, bigint, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_journal_range(uuid, bigint, bigint) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_run_reads(p_run uuid, p_limit bigint) RETURNS TABLE(unit_id uuid, revision bigint, source_references jsonb)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    IF p_limit IS NULL OR p_limit < 1 THEN
        RAISE EXCEPTION 'positive traversal bound required';
    END IF;
    RETURN QUERY SELECT r.unit_id, r.revision, r.source_references
      FROM public.memory_run_reads AS r
     WHERE r.tenant = owner_tenant AND r.run_id = p_run
     LIMIT p_limit FOR SHARE;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_run_reads(uuid, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_run_reads(uuid, bigint) TO aidash_dml, aidash_preview;

CREATE FUNCTION public.aidash_lock_invocation_statuses(p_run uuid, p_limit bigint) RETURNS TABLE(status text)
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $lock$
DECLARE
    owner_tenant text := public.aidash_scope_tenant();
BEGIN
    IF owner_tenant IS NULL THEN
        RAISE EXCEPTION 'Tenant scope required' USING ERRCODE = 'TS001';
    END IF;
    IF p_limit IS NULL OR p_limit < 1 THEN
        RAISE EXCEPTION 'positive traversal bound required';
    END IF;
    RETURN QUERY SELECT r.status
      FROM public.invocations AS r
     WHERE r.tenant = owner_tenant AND r.run_id = p_run
     LIMIT p_limit FOR SHARE;
END
$lock$;
REVOKE ALL ON FUNCTION public.aidash_lock_invocation_statuses(uuid, bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.aidash_lock_invocation_statuses(uuid, bigint) TO aidash_dml, aidash_preview;
