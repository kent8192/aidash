ALTER TABLE public.duties ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duties FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.duties AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.duty_advance_consents ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duty_advance_consents FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.duty_advance_consents AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.duty_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.duty_events FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.duty_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
