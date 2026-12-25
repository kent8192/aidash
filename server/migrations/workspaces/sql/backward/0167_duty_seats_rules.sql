DROP POLICY tenant_isolation ON public.duty_seats;
ALTER TABLE public.duty_seats NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_seats DISABLE ROW LEVEL SECURITY;
