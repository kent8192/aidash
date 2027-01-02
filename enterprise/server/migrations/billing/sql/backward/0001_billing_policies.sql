DROP POLICY tenant_isolation ON public.tenant_billing;
ALTER TABLE public.tenant_billing NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_billing DISABLE ROW LEVEL SECURITY;
