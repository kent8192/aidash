DROP POLICY tenant_isolation ON public.execution_pod_heartbeats;
ALTER TABLE public.execution_pod_heartbeats NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pod_heartbeats DISABLE ROW LEVEL SECURITY;
