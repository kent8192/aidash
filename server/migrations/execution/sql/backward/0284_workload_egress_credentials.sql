DROP POLICY tenant_isolation ON public.workload_egress_credentials;
ALTER TABLE public.workload_egress_credentials NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workload_egress_credentials DISABLE ROW LEVEL SECURITY;
