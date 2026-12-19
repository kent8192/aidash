DROP POLICY tenant_isolation ON public.memory_dreaming_routes;
ALTER TABLE public.memory_dreaming_routes NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_dreaming_routes DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.memory_dreaming_usage;
ALTER TABLE public.memory_dreaming_usage NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_dreaming_usage DISABLE ROW LEVEL SECURITY;
