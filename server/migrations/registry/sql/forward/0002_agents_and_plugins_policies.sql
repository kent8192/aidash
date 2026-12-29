ALTER TABLE public.workspace_agents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_agents FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.workspace_agents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.plugins ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.plugins FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.plugins AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.plugin_data ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.plugin_data FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.plugin_data AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
