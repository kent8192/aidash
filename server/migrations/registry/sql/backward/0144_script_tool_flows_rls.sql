DROP POLICY tenant_isolation ON public.script_tool_flows;
ALTER TABLE public.script_tool_flows NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_flows DISABLE ROW LEVEL SECURITY;
DROP INDEX public.script_tool_flows_one_approval;
