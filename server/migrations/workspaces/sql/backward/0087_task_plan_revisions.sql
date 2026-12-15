DROP POLICY tenant_isolation ON public.task_plan_revisions;
ALTER TABLE public.task_plan_revisions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.task_plan_revisions DISABLE ROW LEVEL SECURITY;
