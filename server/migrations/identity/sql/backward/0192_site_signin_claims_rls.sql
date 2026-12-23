DROP POLICY tenant_isolation ON public.site_signin_claims;
ALTER TABLE public.site_signin_claims NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.site_signin_claims DISABLE ROW LEVEL SECURITY;
