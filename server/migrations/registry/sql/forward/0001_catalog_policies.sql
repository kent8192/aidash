ALTER TABLE public.tenant_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_models FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_models AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_skills ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_skills FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_skills AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_script_tools ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_script_tools FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_script_tools AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
