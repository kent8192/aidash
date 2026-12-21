ALTER TABLE public.authorization_publications ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_publications FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.authorization_publications AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.authorization_run_inputs ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_run_inputs FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.authorization_run_inputs AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
