ALTER TABLE public.execution_pods ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pods FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.execution_pods AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
ALTER TABLE public.package_cache_entries ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.package_cache_entries FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.package_cache_entries AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.run_package_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.run_package_events FORCE ROW LEVEL SECURITY;
CREATE POLICY workspace_isolation ON public.run_package_events AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace()));
