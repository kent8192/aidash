DROP POLICY workspace_isolation ON public.run_phase_transitions;
ALTER TABLE public.run_phase_transitions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.run_phase_transitions DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.run_activity_contents;
ALTER TABLE public.run_activity_contents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.run_activity_contents DISABLE ROW LEVEL SECURITY;
