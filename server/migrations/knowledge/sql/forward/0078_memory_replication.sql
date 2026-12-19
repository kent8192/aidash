ALTER TABLE public.memory_cell_watermarks ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_cell_watermarks FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_cell_watermarks AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_replica_states ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_replica_states FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_replica_states AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
