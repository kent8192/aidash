ALTER TABLE public.configurator_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_sessions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.configurator_sessions AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.configurator_messages ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_messages FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.configurator_messages AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.configurator_models ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.configurator_models FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.configurator_models AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant()));
