ALTER TABLE public.workload_egress_credentials ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workload_egress_credentials FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.workload_egress_credentials AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
