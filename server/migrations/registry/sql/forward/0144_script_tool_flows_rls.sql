CREATE UNIQUE INDEX script_tool_flows_one_approval ON public.script_tool_flows
    (tenant, node, tool_id, tool_version, source, target) WHERE withdrawn_at IS NULL;
ALTER TABLE public.script_tool_flows ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_flows FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.script_tool_flows AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
