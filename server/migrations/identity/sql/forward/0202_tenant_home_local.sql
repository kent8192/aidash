-- A Cell-bound worker receives only a boolean, never Directory access or
-- placement table grants. Return true only when this database is provably the
-- Tenant's single authoritative home Cell with every Node local and no replica
-- or move state (#2285, ADR 0198).
CREATE FUNCTION public.aidash_tenant_home_local(t text) RETURNS boolean
LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT (t = public.aidash_scope_tenant() OR public.aidash_deployment_scope())
       AND EXISTS (
           SELECT 1 FROM public.tenants
           WHERE name = t AND home_cell = 'default'
       )
       AND NOT EXISTS (
           SELECT 1 FROM public.cell_directory_cells
           WHERE name <> 'default'
       )
       AND NOT EXISTS (
           SELECT 1 FROM public.node_names
           WHERE tenant = t AND cell <> 'default'
       )
       AND NOT EXISTS (
           SELECT 1 FROM public.cell_node_copies
           WHERE tenant = t
             AND (
                 phase <> 'active'
                 OR shared_revision IS NOT NULL
                 OR home_seen_at IS DISTINCT FROM 'infinity'::timestamptz
             )
       )
       AND NOT EXISTS (
           SELECT 1 FROM public.cell_home_revisions
           WHERE tenant = t
       )
$$;

CREATE FUNCTION public.aidash_guard_worker_tenants_write() RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF current_user = 'aidash_worker'
       AND NOT public.aidash_tenant_home_local(OLD.name) THEN
        RAISE EXCEPTION 'Tenant home placement is not proven local for worker write'
            USING ERRCODE = '55000';
    END IF;
    RETURN NEW;
END
$$;

CREATE FUNCTION public.aidash_guard_worker_tenant_shared_write() RETURNS trigger
LANGUAGE plpgsql SECURITY INVOKER SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    target_tenant text := CASE WHEN TG_OP = 'DELETE' THEN OLD.tenant ELSE NEW.tenant END;
BEGIN
    IF current_user = 'aidash_worker'
       AND NOT public.aidash_tenant_home_local(target_tenant) THEN
        RAISE EXCEPTION 'Tenant home placement is not proven local for worker write'
            USING ERRCODE = '55000';
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER guard_worker_tenants_write
    BEFORE UPDATE ON public.tenants
    FOR EACH ROW EXECUTE FUNCTION public.aidash_guard_worker_tenants_write();

CREATE TRIGGER guard_worker_tenant_instructions_write
    BEFORE INSERT OR UPDATE OR DELETE ON public.tenant_instructions
    FOR EACH ROW EXECUTE FUNCTION public.aidash_guard_worker_tenant_shared_write();

CREATE TRIGGER guard_worker_tenant_execution_settings_write
    BEFORE INSERT OR UPDATE OR DELETE ON public.tenant_execution_settings
    FOR EACH ROW EXECUTE FUNCTION public.aidash_guard_worker_tenant_shared_write();

-- Advance `cell_home_revisions` when any replicated Tenant-wide setting column
-- changes at home; never fire for server-only placement (`home_cell`) updates.
CREATE FUNCTION public.aidash_tenant_settings_cell_notice() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    UPDATE public.cell_home_revisions
    SET revision = gen_random_uuid()
    WHERE tenant = NEW.name;
    RETURN NULL;
END
$$;

CREATE TRIGGER cell_notice_tenant_settings
    AFTER UPDATE OF label, credential_max_seconds, conductor_model, goal_judge_model, default_time_zone
    ON public.tenants
    FOR EACH ROW
    WHEN (
        OLD.label IS DISTINCT FROM NEW.label
        OR OLD.credential_max_seconds IS DISTINCT FROM NEW.credential_max_seconds
        OR OLD.conductor_model IS DISTINCT FROM NEW.conductor_model
        OR OLD.goal_judge_model IS DISTINCT FROM NEW.goal_judge_model
        OR OLD.default_time_zone IS DISTINCT FROM NEW.default_time_zone
    )
    EXECUTE FUNCTION public.aidash_tenant_settings_cell_notice();
