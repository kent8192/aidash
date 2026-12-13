DROP POLICY tenant_isolation ON public.duty_delayed_events;
ALTER TABLE public.duty_delayed_events NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_delayed_events DISABLE ROW LEVEL SECURITY;
