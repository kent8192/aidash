ALTER TABLE public.execution_task_layer_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_task_layer_sources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
