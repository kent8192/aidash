-- Restore legacy Hindsight Built-in Memory tables, indexes, triggers, RLS policies,
-- and gateway row-lock functions dropped by 0088_retire_legacy_hindsight. The rows are not restored.

CREATE TABLE public.memory_units (
    id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    revision bigint NOT NULL,
    text text NOT NULL,
    kind text NOT NULL,
    learning text NOT NULL,
    verification text NOT NULL,
    occurred_start timestamp with time zone,
    occurred_end timestamp with time zone,
    entities jsonb NOT NULL,
    evidence jsonb NOT NULL,
    links jsonb NOT NULL,
    learned_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    deleted boolean NOT NULL,
    stale boolean NOT NULL,
    mental_model jsonb,
    deletion_marks jsonb,
    removed_by text,
    deleted_quote text,
    request_scoped boolean NOT NULL DEFAULT false,
    deleted_text_digest text,
    CONSTRAINT memory_units_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_units_tenant_id_key UNIQUE (tenant, id),
    CONSTRAINT memory_unit_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id),
    CONSTRAINT memory_unit_revision CHECK (revision > 0 AND revision < 9223372036854775807),
    CONSTRAINT memory_unit_kind CHECK (kind IN ('world', 'experience', 'observation', 'mental_model')),
    CONSTRAINT memory_unit_learning CHECK (learning IN ('fact', 'preference', 'procedure', 'failure')),
    CONSTRAINT memory_unit_verification CHECK (verification IN ('unverified', 'recorded', 'supported', 'contradicted')),
    CONSTRAINT memory_unit_occurrence CHECK ((occurred_start IS NULL AND occurred_end IS NULL) OR (occurred_start IS NOT NULL AND occurred_end IS NOT NULL AND occurred_start <= occurred_end)),
    CONSTRAINT memory_unit_provenance CHECK (jsonb_typeof(entities) = 'array' AND jsonb_typeof(evidence) = 'array' AND jsonb_typeof(links) = 'array' AND (kind NOT IN ('observation', 'mental_model') OR (verification IN ('unverified', 'recorded') AND jsonb_array_length(evidence) > 0)))
);
CREATE INDEX memory_units_full_text ON public.memory_units USING gin (text public.gin_trgm_ops);
CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.memory_units FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_history (
    unit_id uuid NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    revision bigint NOT NULL,
    operation_id uuid NOT NULL,
    actor text NOT NULL,
    text text NOT NULL,
    kind text NOT NULL,
    learning text NOT NULL,
    verification text NOT NULL,
    occurred_start timestamp with time zone,
    occurred_end timestamp with time zone,
    entities jsonb NOT NULL,
    evidence jsonb NOT NULL,
    links jsonb NOT NULL,
    learned_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    deleted boolean NOT NULL,
    stale boolean NOT NULL,
    mental_model jsonb,
    CONSTRAINT memory_history_pk PRIMARY KEY (unit_id, revision),
    CONSTRAINT memory_history_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_history_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id)
);
CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.memory_history FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_receipts (
    operation_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    digest text NOT NULL,
    outcome jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_receipts_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_receipt_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id)
);
CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.memory_receipts FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_dependencies (
    unit_id uuid NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    source_kind text NOT NULL,
    source_id uuid NOT NULL,
    source_revision bigint NOT NULL,
    CONSTRAINT memory_dependencies_pk PRIMARY KEY (unit_id, source_kind, source_id, source_revision),
    CONSTRAINT memory_dependencies_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_dependency_unit FOREIGN KEY (tenant, unit_id) REFERENCES public.memory_units (tenant, id),
    CONSTRAINT memory_dependency_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id),
    CONSTRAINT memory_dependency_kind CHECK (source_kind IN ('unit', 'message', 'artifact', 'run') AND source_revision > 0)
);
CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.memory_dependencies FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_candidates (
    id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    revision bigint NOT NULL,
    run jsonb NOT NULL,
    text text NOT NULL,
    kind text NOT NULL,
    learning text NOT NULL,
    verification text NOT NULL,
    occurred_start timestamp with time zone,
    occurred_end timestamp with time zone,
    entities jsonb NOT NULL,
    evidence jsonb NOT NULL,
    links jsonb NOT NULL,
    state text NOT NULL,
    created_at timestamp with time zone NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    mental_model jsonb,
    CONSTRAINT memory_candidates_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_candidate_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id),
    CONSTRAINT memory_candidate_kind CHECK (kind IN ('world', 'experience') AND verification = 'unverified' AND revision > 0),
    CONSTRAINT memory_candidate_state CHECK (state IN ('pending', 'admitted', 'rejected', 'invalidated'))
);
CREATE TRIGGER atomic_write_guard BEFORE INSERT OR DELETE OR UPDATE OR TRUNCATE ON public.memory_candidates FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_candidate_reviews (
    operation_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    candidate_id uuid NOT NULL,
    bank_id uuid NOT NULL,
    observed_revision bigint NOT NULL,
    digest text NOT NULL,
    actor text NOT NULL,
    outcome jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_candidate_reviews_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_review_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_review_revision CHECK (observed_revision > 0)
);
CREATE TRIGGER memory_candidate_reviews_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_candidate_reviews FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_publications (
    id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    source_id uuid NOT NULL,
    source_revision bigint NOT NULL,
    revision bigint NOT NULL,
    authority jsonb NOT NULL,
    deleted boolean NOT NULL,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_publications_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_publication_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    CONSTRAINT memory_publication_source FOREIGN KEY (tenant, source_id) REFERENCES public.memory_units (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT
);
CREATE TRIGGER memory_publications_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_publications FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_purge_jobs (
    unit_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    revision bigint NOT NULL,
    purge_after timestamp with time zone NOT NULL,
    backup_until timestamp with time zone NOT NULL,
    state text NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    attempts integer NOT NULL DEFAULT 0,
    next_attempt timestamp with time zone NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_error text,
    CONSTRAINT memory_purge_jobs_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_purge_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_purge_state CHECK (state IN ('pending', 'purged', 'failed') AND attempts >= 0 AND revision > 0 AND purge_after <= backup_until)
);
CREATE TRIGGER memory_purge_jobs_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_purge_jobs FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_bank_settings (
    bank_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    provider_id text NOT NULL,
    provider_version text NOT NULL,
    revision bigint NOT NULL,
    next_maintenance timestamp with time zone NOT NULL,
    recovery_eligible_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_bank_settings_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_settings_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_settings_revision CHECK (revision > 0 AND revision < 9223372036854775807)
);
CREATE TRIGGER memory_bank_settings_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_bank_settings FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_bank_policy_changes (
    operation_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    digest text NOT NULL,
    applied_revision bigint NOT NULL,
    actor jsonb NOT NULL,
    created_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_bank_policy_changes_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_policy_change_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_policy_change_revision CHECK (applied_revision > 0 AND applied_revision < 9223372036854775807)
);
CREATE TRIGGER memory_bank_policy_changes_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_bank_policy_changes FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_bank_decay (
    bank_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    policy jsonb NOT NULL,
    activated_at timestamp with time zone,
    as_of timestamp with time zone,
    cursor uuid,
    next_job timestamp with time zone NOT NULL,
    CONSTRAINT memory_bank_decay_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT decay_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT
);
CREATE TRIGGER memory_bank_decay_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_bank_decay FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_unit_retention (
    unit_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    bank_id uuid NOT NULL,
    deliveries bigint NOT NULL,
    last_delivered_at timestamp with time zone,
    reactivated_at timestamp with time zone,
    pinned boolean NOT NULL,
    dormant_policy jsonb,
    changed_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_unit_retention_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT retention_unit FOREIGN KEY (tenant, unit_id) REFERENCES public.memory_units (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT,
    CONSTRAINT retention_bank FOREIGN KEY (tenant, bank_id) REFERENCES public.memory_banks (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT retention_deliveries CHECK (deliveries >= 0 AND deliveries < 9223372036854775807)
);
CREATE INDEX idx_memory_unit_retention_bank_id_dormant_policy_pinned ON public.memory_unit_retention USING btree (bank_id, dormant_policy, pinned);
CREATE TRIGGER memory_unit_retention_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_unit_retention FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_run_reads (
    run_id uuid NOT NULL,
    tenant text NOT NULL,
    unit_id uuid NOT NULL,
    revision bigint NOT NULL,
    source_references jsonb,
    deletion_causes jsonb,
    CONSTRAINT memory_run_reads_pkey PRIMARY KEY (run_id, unit_id, revision),
    CONSTRAINT memory_run_reads_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_read_revision CHECK (revision > 0),
    CONSTRAINT memory_read_run FOREIGN KEY (tenant, run_id) REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT
);
CREATE INDEX idx_memory_run_reads_unit_id_run_id_revision ON public.memory_run_reads USING btree (unit_id, run_id, revision);
CREATE TRIGGER memory_run_reads_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_run_reads FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_run_read_gates (
    run_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    deletion_notices jsonb,
    CONSTRAINT memory_run_read_gates_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_read_gate_run FOREIGN KEY (tenant, run_id) REFERENCES public.task_executions (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT
);
CREATE TRIGGER memory_run_read_gates_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_run_read_gates FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_remote_reads (
    grant_id uuid NOT NULL,
    tenant text NOT NULL,
    unit_id uuid NOT NULL,
    revision bigint NOT NULL,
    deletion_causes jsonb,
    CONSTRAINT memory_remote_reads_pkey PRIMARY KEY (grant_id, unit_id, revision),
    CONSTRAINT memory_remote_reads_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_remote_read_revision CHECK (revision > 0),
    CONSTRAINT memory_remote_read_grant FOREIGN KEY (tenant, grant_id) REFERENCES public.authorization_remote_grants (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT
);
CREATE TRIGGER memory_remote_reads_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_remote_reads FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_unit_origins (
    unit_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    revision bigint NOT NULL,
    authority jsonb NOT NULL,
    origin_run uuid,
    CONSTRAINT memory_unit_origins_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_origin_revision CHECK (revision > 0),
    CONSTRAINT memory_origin_unit FOREIGN KEY (tenant, unit_id) REFERENCES public.memory_units (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_origin_run FOREIGN KEY (tenant, origin_run) REFERENCES public.task_executions (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT
);
CREATE TRIGGER memory_unit_origins_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_unit_origins FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_unit_run_origins (
    unit_id uuid NOT NULL,
    tenant text NOT NULL,
    run_id uuid NOT NULL,
    CONSTRAINT memory_unit_run_origins_pkey PRIMARY KEY (unit_id, run_id),
    CONSTRAINT memory_unit_run_origins_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_unit_run_origin_unit FOREIGN KEY (tenant, unit_id) REFERENCES public.memory_units (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_unit_run_origin_run FOREIGN KEY (tenant, run_id) REFERENCES public.task_executions (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT
);
CREATE TRIGGER memory_unit_run_origins_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_unit_run_origins FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_receiver_caches (
    run_id uuid PRIMARY KEY NOT NULL,
    tenant text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    invalidated boolean NOT NULL,
    state text NOT NULL,
    attempts integer NOT NULL,
    max_attempts integer NOT NULL,
    next_attempt timestamp with time zone NOT NULL,
    last_error text,
    CONSTRAINT memory_receiver_caches_tenant_root_fkey FOREIGN KEY (tenant) REFERENCES public.tenants (name),
    CONSTRAINT memory_receiver_cache_run FOREIGN KEY (tenant, run_id) REFERENCES public.task_executions (tenant, id) ON DELETE RESTRICT ON UPDATE RESTRICT,
    CONSTRAINT memory_receiver_cache_state CHECK (state IN ('pending', 'purged', 'failed') AND attempts >= 0 AND max_attempts > 0 AND attempts <= max_attempts)
);
CREATE TRIGGER memory_receiver_caches_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_receiver_caches FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

CREATE TABLE public.memory_tenant_scope (
    tenant text NOT NULL PRIMARY KEY,
    scope text NOT NULL,
    revision bigint NOT NULL,
    updated_at timestamp with time zone NOT NULL,
    CONSTRAINT memory_scope_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name) ON DELETE CASCADE,
    CONSTRAINT memory_scope_valid CHECK (scope IN ('workspace', 'tenant_agent') AND revision > 0)
);
CREATE TRIGGER memory_tenant_scope_atomic BEFORE INSERT OR UPDATE OR DELETE ON public.memory_tenant_scope FOR EACH STATEMENT EXECUTE FUNCTION public.atomic_write_guard();

-- Restore forced tenant isolation RLS policies.
DO $$
DECLARE
    tbl text;
BEGIN
    FOREACH tbl IN ARRAY ARRAY[
        'memory_bank_decay',
        'memory_bank_policy_changes',
        'memory_bank_settings',
        'memory_candidate_reviews',
        'memory_candidates',
        'memory_dependencies',
        'memory_history',
        'memory_publications',
        'memory_purge_jobs',
        'memory_receipts',
        'memory_receiver_caches',
        'memory_remote_reads',
        'memory_run_read_gates',
        'memory_run_reads',
        'memory_unit_origins',
        'memory_unit_retention',
        'memory_unit_run_origins',
        'memory_units',
        'memory_tenant_scope'
    ]
    LOOP
        EXECUTE format('ALTER TABLE public.%I ENABLE ROW LEVEL SECURITY', tbl);
        EXECUTE format('ALTER TABLE public.%I FORCE ROW LEVEL SECURITY', tbl);
        EXECUTE format(
            'CREATE POLICY tenant_isolation ON public.%I AS PERMISSIVE FOR ALL TO PUBLIC USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant())) WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))',
            tbl
        );
    END LOOP;
END $$;

-- Restore gateway row-lock functions.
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
