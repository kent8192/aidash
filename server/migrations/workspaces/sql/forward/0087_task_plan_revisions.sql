ALTER TABLE public.task_plan_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.task_plan_revisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.task_plan_revisions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
