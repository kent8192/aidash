DROP POLICY IF EXISTS tenant_isolation ON public.execution_task_capacity_waits;
ALTER TABLE public.execution_task_capacity_waits NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_capacity_waits DISABLE ROW LEVEL SECURITY;
