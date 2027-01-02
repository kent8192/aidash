DROP POLICY workspace_isolation ON public.run_package_events;
ALTER TABLE public.run_package_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.run_package_events DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.package_cache_entries;
ALTER TABLE public.package_cache_entries NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.package_cache_entries DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.execution_pods;
ALTER TABLE public.execution_pods NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pods DISABLE ROW LEVEL SECURITY;
