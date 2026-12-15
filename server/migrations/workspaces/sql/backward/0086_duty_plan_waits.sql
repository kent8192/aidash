DROP POLICY tenant_isolation ON public.duty_plan_waits;
ALTER TABLE public.duty_plan_waits NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_plan_waits DISABLE ROW LEVEL SECURITY;
