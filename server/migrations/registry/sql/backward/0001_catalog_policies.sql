DROP POLICY tenant_isolation ON public.tenant_script_tools;
ALTER TABLE public.tenant_script_tools NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_script_tools DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.tenant_skills;
ALTER TABLE public.tenant_skills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_skills DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.tenant_models;
ALTER TABLE public.tenant_models NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.tenant_models DISABLE ROW LEVEL SECURITY;
