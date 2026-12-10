DROP POLICY tenant_isolation ON public.execution_task_layer_sources;
ALTER TABLE public.execution_task_layer_sources NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_task_layer_sources DISABLE ROW LEVEL SECURITY;
