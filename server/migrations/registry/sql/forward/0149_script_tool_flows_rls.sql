ALTER TABLE public.script_tool_flows ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_flows FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_flows AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
