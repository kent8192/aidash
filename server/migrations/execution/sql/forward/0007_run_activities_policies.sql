ALTER TABLE public.run_activities ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_activities FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.run_activities AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
