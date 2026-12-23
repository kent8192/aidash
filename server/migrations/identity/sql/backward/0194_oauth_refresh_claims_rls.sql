DROP POLICY tenant_isolation ON public.oauth_connection_refresh_claims;
ALTER TABLE public.oauth_connection_refresh_claims NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.oauth_connection_refresh_claims DISABLE ROW LEVEL SECURITY;
