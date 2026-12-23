DROP POLICY tenant_isolation ON public.drive_job_staging;
ALTER TABLE public.drive_job_staging NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.drive_job_staging DISABLE ROW LEVEL SECURITY;
