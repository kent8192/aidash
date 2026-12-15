ALTER TABLE public.cache_diagnostics ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.cache_diagnostics FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.cache_diagnostics AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.cache_daily ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.cache_daily FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.cache_daily AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
