DROP POLICY tenant_isolation ON public.app_read_audit;
ALTER TABLE public.app_read_audit NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.app_read_audit DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.app_run_reads;
ALTER TABLE public.app_run_reads NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.app_run_reads DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.app_notifications;
ALTER TABLE public.app_notifications NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.app_notifications DISABLE ROW LEVEL SECURITY;
