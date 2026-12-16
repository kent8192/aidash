DROP POLICY tenant_isolation ON public.task_plan_node_stops;
ALTER TABLE public.task_plan_node_stops NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.task_plan_node_stops DISABLE ROW LEVEL SECURITY;
