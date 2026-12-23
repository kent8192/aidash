-- #1847 (ADR 0222): a Tool records a Scratch Space's use here, not on the
-- Space row, so a long Tool transaction no longer holds the Space against
-- Pod cleanup. Readers take the later of this row and the Space's own
-- `last_used_at`, so no data moves.
--
-- Raw SQL (DDL the framework cannot express): the tenant-scoped foreign key
-- and row level security.
SET LOCAL aidash.scope = 'deployment';

ALTER TABLE public.scratch_space_heartbeats
    ADD CONSTRAINT scratch_space_heartbeats_space_fkey FOREIGN KEY (tenant, space_id)
        REFERENCES public.scratch_spaces (tenant, id) ON DELETE CASCADE ON UPDATE RESTRICT;
ALTER TABLE public.scratch_space_heartbeats ADD CONSTRAINT scratch_space_heartbeats_tenant_fkey FOREIGN KEY (tenant) REFERENCES public.tenants(name);
ALTER TABLE public.scratch_space_heartbeats ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.scratch_space_heartbeats FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.scratch_space_heartbeats AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
