ALTER TABLE public.app_serving_versions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_serving_versions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_serving_versions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.app_placements ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_placements FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_placements AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.app_placement_changes ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_placement_changes FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_placement_changes AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.app_pins ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_pins FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_pins AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.app_recent_opens ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_recent_opens FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.app_recent_opens AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
