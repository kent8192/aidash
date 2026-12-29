ALTER TABLE public.workspace_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_models FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.workspace_models AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.workspace_skills ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_skills FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.workspace_skills AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.script_tools ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tools FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.script_tools AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
