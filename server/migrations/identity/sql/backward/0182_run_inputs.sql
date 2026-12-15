DROP POLICY tenant_isolation ON public.authorization_run_inputs;
ALTER TABLE public.authorization_run_inputs NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_run_inputs DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.authorization_publications;
ALTER TABLE public.authorization_publications NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.authorization_publications DISABLE ROW LEVEL SECURITY;
