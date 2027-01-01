DROP POLICY workspace_isolation ON public.execution_pods;
ALTER TABLE public.execution_pods NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.execution_pods DISABLE ROW LEVEL SECURITY;
