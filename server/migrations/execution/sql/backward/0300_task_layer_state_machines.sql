DROP POLICY tenant_isolation ON public.execution_layer_stint_ends;
ALTER TABLE public.execution_layer_stint_ends NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_layer_stint_ends DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.execution_task_layer_commands;
ALTER TABLE public.execution_task_layer_commands NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_commands DISABLE ROW LEVEL SECURITY;
