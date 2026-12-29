ALTER TABLE public.credential_store_resources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.credential_store_resources FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.credential_store_resources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.credential_store_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.credential_store_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.credential_store_versions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.plan_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.plan_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.plan_connections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.workspace_connections ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_connections FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.workspace_connections AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
