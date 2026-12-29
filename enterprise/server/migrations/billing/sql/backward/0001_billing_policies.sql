DROP POLICY workspace_isolation ON public.workspace_billing;
ALTER TABLE public.workspace_billing NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_billing DISABLE ROW LEVEL SECURITY;
