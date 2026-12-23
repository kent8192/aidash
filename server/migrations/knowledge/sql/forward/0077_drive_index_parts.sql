ALTER TABLE public.drive_index_parts ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.drive_index_parts FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.drive_index_parts AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
