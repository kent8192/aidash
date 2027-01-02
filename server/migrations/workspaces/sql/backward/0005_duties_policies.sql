DROP POLICY workspace_isolation ON public.duty_events;
ALTER TABLE public.duty_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_events DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.duty_advance_consents;
ALTER TABLE public.duty_advance_consents NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_advance_consents DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.duties;
ALTER TABLE public.duties NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duties DISABLE ROW LEVEL SECURITY;
