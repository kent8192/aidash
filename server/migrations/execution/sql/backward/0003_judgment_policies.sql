DROP POLICY workspace_isolation ON public.judgment_attempts;
ALTER TABLE public.judgment_attempts NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.judgment_attempts DISABLE ROW LEVEL SECURITY;
DROP POLICY workspace_isolation ON public.completion_candidates;
ALTER TABLE public.completion_candidates NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.completion_candidates DISABLE ROW LEVEL SECURITY;
