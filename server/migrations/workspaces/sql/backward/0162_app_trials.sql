DROP POLICY tenant_isolation ON public.app_trials;
ALTER TABLE public.app_trials NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.app_trials DISABLE ROW LEVEL SECURITY;
ALTER TABLE public.app_trials DROP CONSTRAINT app_trials_person_version_key;
ALTER TABLE public.app_trials DROP CONSTRAINT app_trials_tenant_fkey;
