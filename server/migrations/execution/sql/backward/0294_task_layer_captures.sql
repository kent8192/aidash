DROP POLICY tenant_isolation ON public.execution_layer_captures;
ALTER TABLE public.execution_layer_captures NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_layer_captures DISABLE ROW LEVEL SECURITY;
