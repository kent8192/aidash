DROP POLICY tenant_isolation ON public.provider_credential_claims;
ALTER TABLE public.provider_credential_claims NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.provider_credential_claims DISABLE ROW LEVEL SECURITY;
