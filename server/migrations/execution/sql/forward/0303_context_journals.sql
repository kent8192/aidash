ALTER TABLE public.run_context_journals ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_context_journals FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.run_context_journals AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
