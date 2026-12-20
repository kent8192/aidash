-- Forced Tenant RLS policies for External Agent profile holds and AIMD signals (ADR 0238).
ALTER TABLE public.external_agent_profiles ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_profiles FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.external_agent_profiles AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.external_agent_profile_waits ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_profile_waits FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.external_agent_profile_waits AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));

ALTER TABLE public.external_agent_aimd_signals ENABLE ROW LEVEL SECURITY;
ALTER TABLE public.external_agent_aimd_signals FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON public.external_agent_aimd_signals AS PERMISSIVE FOR ALL TO PUBLIC
    USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
    WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
