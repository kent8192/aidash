DROP POLICY workspace_isolation ON public.plugin_data;
ALTER TABLE public.plugin_data NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.plugin_data DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.plugins;
ALTER TABLE public.plugins NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.plugins DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.workspace_agents;
ALTER TABLE public.workspace_agents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_agents DISABLE ROW LEVEL SECURITY;
