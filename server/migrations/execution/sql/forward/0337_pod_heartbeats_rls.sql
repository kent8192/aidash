ALTER TABLE public.execution_pod_heartbeats ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pod_heartbeats FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_pod_heartbeats AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
