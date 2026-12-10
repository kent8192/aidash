ALTER TABLE public.memory_closing_prefixes ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_closing_prefixes FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_closing_prefixes AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
