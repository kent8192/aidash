ALTER TABLE public.run_activity_contents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_activity_contents FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.run_activity_contents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.run_phase_transitions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_phase_transitions FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.run_phase_transitions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
