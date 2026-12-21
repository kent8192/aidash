DROP POLICY tenant_isolation ON public.run_context_journals;
ALTER TABLE public.run_context_journals NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.run_context_journals DISABLE ROW LEVEL SECURITY;
