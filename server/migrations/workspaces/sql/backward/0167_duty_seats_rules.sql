DROP POLICY tenant_isolation ON public.duty_seats;
ALTER TABLE public.duty_seats NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.duty_seats DISABLE ROW LEVEL SECURITY;
DROP INDEX public.duty_seats_duty;
DROP INDEX public.duty_seats_unsettled;
DROP INDEX public.duty_seats_open_name;
