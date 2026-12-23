ALTER TABLE public.thread_queue_limits ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.thread_queue_limits FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.thread_queue_limits AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
