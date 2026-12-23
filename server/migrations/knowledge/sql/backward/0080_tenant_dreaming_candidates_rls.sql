DROP POLICY tenant_isolation ON public.memory_distilled_candidate_sources;
ALTER TABLE public.memory_distilled_candidate_sources NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_distilled_candidate_sources DISABLE ROW LEVEL SECURITY;
DROP POLICY tenant_isolation ON public.memory_distilled_candidates;
ALTER TABLE public.memory_distilled_candidates NO FORCE ROW LEVEL SECURITY;
ALTER TABLE public.memory_distilled_candidates DISABLE ROW LEVEL SECURITY;
