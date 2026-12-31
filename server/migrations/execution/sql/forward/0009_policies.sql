ALTER TABLE public.task_state_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.task_state_events FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.task_state_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
