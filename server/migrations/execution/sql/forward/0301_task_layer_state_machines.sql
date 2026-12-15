ALTER TABLE public.execution_task_layer_commands ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_commands FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_task_layer_commands AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.execution_layer_stint_ends ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_layer_stint_ends FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.execution_layer_stint_ends AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
