ALTER TABLE public.credential_store_resources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.credential_store_resources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.credential_store_resources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.credential_store_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.credential_store_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.credential_store_versions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.plan_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.plan_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.plan_connections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.external_agent_profiles ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_profiles FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.external_agent_profiles AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_connections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
