DROP POLICY workspace_isolation ON public.run_activities;
ALTER TABLE public.run_activities NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.run_activities DISABLE ROW LEVEL SECURITY;
