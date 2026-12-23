ALTER TABLE public.memory_distilled_candidates ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_distilled_candidates FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_distilled_candidates AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
ALTER TABLE public.memory_distilled_candidate_sources ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.memory_distilled_candidate_sources FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.memory_distilled_candidate_sources AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
