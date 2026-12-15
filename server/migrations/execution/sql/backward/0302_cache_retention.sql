DROP POLICY tenant_isolation ON public.cache_diagnostics;
ALTER TABLE public.cache_diagnostics NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.cache_diagnostics DISABLE ROW LEVEL SECURITY;

DROP POLICY tenant_isolation ON public.cache_daily;
ALTER TABLE public.cache_daily NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.cache_daily DISABLE ROW LEVEL SECURITY;
