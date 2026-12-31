DROP POLICY workspace_isolation ON public.task_state_events;
ALTER TABLE public.task_state_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.task_state_events DISABLE ROW LEVEL SECURITY;
