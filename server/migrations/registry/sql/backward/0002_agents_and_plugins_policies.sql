DROP POLICY workspace_isolation ON public.plugin_data;
ALTER TABLE public.plugin_data NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.plugin_data DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.tenant_plugins;
ALTER TABLE public.tenant_plugins NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_plugins DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.tenant_agents;
ALTER TABLE public.tenant_agents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_agents DISABLE ROW LEVEL SECURITY;
