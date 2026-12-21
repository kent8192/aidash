DROP POLICY tenant_isolation ON public.script_tool_invocations;
ALTER TABLE public.script_tool_invocations NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_invocations DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.script_tool_tests;
ALTER TABLE public.script_tool_tests NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_tests DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.script_tool_dependencies;
ALTER TABLE public.script_tool_dependencies NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_tool_dependencies DISABLE ROW LEVEL SECURITY;
