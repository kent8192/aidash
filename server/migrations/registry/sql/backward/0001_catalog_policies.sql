DROP POLICY workspace_isolation ON public.script_tools;
ALTER TABLE public.script_tools NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.script_tools DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.workspace_skills;
ALTER TABLE public.workspace_skills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_skills DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.workspace_models;
ALTER TABLE public.workspace_models NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.workspace_models DISABLE ROW LEVEL SECURITY;
