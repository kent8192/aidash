ALTER TABLE public.memory_dreaming_routes ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_dreaming_routes FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_dreaming_routes AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_dreaming_usage ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_dreaming_usage FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_dreaming_usage AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
