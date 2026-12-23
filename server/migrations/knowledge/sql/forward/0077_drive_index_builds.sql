ALTER TABLE public.drive_index_builds ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.drive_index_builds FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.drive_index_builds AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
