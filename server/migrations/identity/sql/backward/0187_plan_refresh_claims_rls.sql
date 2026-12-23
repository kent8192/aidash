DROP POLICY tenant_isolation ON public.plan_connection_refresh_claims;
ALTER TABLE public.plan_connection_refresh_claims NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.plan_connection_refresh_claims DISABLE ROW LEVEL SECURITY;
