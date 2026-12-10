ALTER TABLE public.external_agent_exchanges ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_exchanges FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.external_agent_exchanges AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
