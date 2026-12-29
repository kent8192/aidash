ALTER TABLE public.completion_candidates ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.completion_candidates FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.completion_candidates AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.judgment_attempts ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.judgment_attempts FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.judgment_attempts AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
