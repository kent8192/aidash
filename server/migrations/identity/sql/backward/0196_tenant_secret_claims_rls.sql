DROP POLICY tenant_isolation ON public.tenant_secret_claims;
ALTER TABLE public.tenant_secret_claims NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_secret_claims DISABLE ROW LEVEL SECURITY;
