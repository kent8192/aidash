ALTER TABLE public.tenant_agents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_agents FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_agents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.tenant_plugins ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_plugins FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.tenant_plugins AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.plugin_data ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.plugin_data FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.plugin_data AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
