ALTER TABLE public.script_calls ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_calls FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.script_calls AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
