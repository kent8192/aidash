ALTER TABLE public.script_tool_dependencies ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_dependencies FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_dependencies AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.script_tool_tests ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_tests FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_tests AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.script_tool_invocations ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_invocations FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_invocations AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.script_tool_agent_calls ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_agent_calls FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_agent_calls AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
