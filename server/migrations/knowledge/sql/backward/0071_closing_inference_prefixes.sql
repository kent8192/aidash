DROP POLICY tenant_isolation ON public.memory_closing_prefixes;
ALTER TABLE public.memory_closing_prefixes NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_closing_prefixes DISABLE ROW LEVEL SECURITY;
