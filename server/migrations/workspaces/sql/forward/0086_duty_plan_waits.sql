ALTER TABLE public.duty_plan_waits ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duty_plan_waits FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.duty_plan_waits AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
