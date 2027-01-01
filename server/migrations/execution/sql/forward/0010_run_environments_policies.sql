ALTER TABLE public.execution_pods ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pods FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.execution_pods AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
