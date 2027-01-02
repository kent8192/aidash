DROP POLICY workspace_isolation ON public.script_calls;
ALTER TABLE public.script_calls NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_calls DISABLE ROW LEVEL SECURITY;
