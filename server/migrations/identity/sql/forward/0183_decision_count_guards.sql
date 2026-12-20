ALTER TABLE public.authorization_decision_counts ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_decision_counts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.authorization_decision_counts AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
